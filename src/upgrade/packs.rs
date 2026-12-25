//! Packs: which episodes one serves, splitting one into singles, and replacing one whole.

use super::candidates::{
    corrected_away_from, is_pack_stream, is_single_episode_stream, ordering_prefs,
    rank_cached_pack_candidates, rank_changes, refuses_season, split_by_the_search,
};
use super::checks::{
    check_staged_pack, pack_files_to_read, readings_of_found, staged_show_files,
    staging_corrections, StagedCandidate, StagedReject, LESS_THAN_ITS_NAME,
};
use super::copies::{
    being_read, copies_serving, due_a_search, episode_quality, keeps_a_file_of,
    left_to_the_repoint, note_searched, or_unread, serving_file, standing_in, ReadFiles,
    ServedFile,
};
use super::episodes::ShowEpisodePass;
use super::library::{foresee, prunable_after_swap, Asked, Foreseen, Replacing, Taking};
use super::memory::{
    known_unreadable_pack, note_a_refusal, pack_found_before, passed_over_for_now, read_of_pack,
    remember_pack_found, PackFound,
};
use super::pass::{
    may_serve_the_slot, may_stage, move_waits, MayAdd, UpgradePass, ENOUGH_REPLACED, NUMBERS_MOVED,
};
use super::picks::{decided, give_to_a_better_copy, live_pick, PickedSlot};
use super::staging::{
    discard_staged, record_staged, stage_for_the_pass, FileSelection, StagedTorrent,
};
use super::swap::{apply_upgrade, PrunePlan, ReplacedPrune, StagedUpgrade, SwapSkip};
use super::UpgradeSkip;
use crate::acquire::FoundFor;
use crate::app_state::AppState;
use crate::languages::Standing;
use crate::now_unix_secs as now_secs;
use crate::points;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::OwnedStatus;
use crate::torrents::{Origin, TitleCopy, TorrentRecord};
use crate::vfs::MediaType;
use std::time::Duration;
use tracing::{debug, info};

/// What a pack of a show serves, as phase (a2) of the pass sorts its episodes
/// ([`pack_episodes`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PackEpisodes {
    /// The episodes it serves other than with a file with the wrong sound.
    pub(super) served: Vec<(u32, u32)>,
    /// Its files with the wrong sound that a search is made for, each with the episodes it serves.
    pub(super) wrong_files: Vec<(String, Vec<(u32, u32)>)>,
}

/// Sort the episodes `copy`, the copy of the show `tmdb_id` in the pack `pack_hash`, provides into
/// those it serves and the files with the wrong sound it serves them with, read NOW (not at the
/// visit's start): a swap may already have moved a slot. `owned` are the show's copies and
/// `records` their records by lowercased hash ([`show_copies`]), and `present` every torrent still
/// in the account, those adopted during the visit too.
///
/// An episode whose slot names the pack is served by it. One with no slot, or whose slot names a
/// copy that is not in the account, is served by whichever torrent holds it. It counts as served by
/// the pack when its file has the wrong sound, or when no other copy holds it and DMM fetched the
/// pack (ruling 77 of the points plan): dedup can delete the copy that had the slot, and the slot
/// goes with it. In a pack added by hand such a file has to be read and to lack the wanted subtitles
/// or pass only by an assumed language (rule 27 of the unread-files design), or to be of a ruled-out
/// kind (rule 25 of the points design). The pack's other files without
/// a slot stay out. An episode whose file an admin keeps is left out (rule 34). A file with the
/// wrong sound is searched for, unless the pack is turned away for the episode or the scan's repoint
/// gives the episode a file without it ([`left_to_the_repoint`], ruling X).
pub(super) async fn pack_episodes(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    tmdb_id: u64,
    (pack_hash, copy): (&str, &TitleCopy),
    owned: &[(String, TitleCopy)],
    records: &std::collections::HashMap<String, TorrentRecord>,
    present: &[String],
) -> PackEpisodes {
    use crate::languages::Why::{AssumedSound, Subtitles};
    let prefs = &app.config.acquisition.prefs;
    let pack_record = records.get(&pack_hash.to_ascii_lowercase());
    let fetched = pack_record.is_some_and(|rec| rec.origin == Origin::Fetched);
    let mut sorted = PackEpisodes::default();
    // Planned on the first file with the wrong sound that asks.
    let mut left: Option<std::collections::HashSet<(u32, u32)>> = None;
    for &(s, e) in &copy.provides {
        let slot = crate::store::episode_slot(tmdb_id, s, e);
        let selected = app.store.get_selection(slot.clone()).await;
        let names_the_pack = selected
            .as_ref()
            .is_some_and(|sel| sel.hash.eq_ignore_ascii_case(pack_hash));
        let names = selected.as_ref().map(|sel| sel.hash.as_str());
        let may_serve = may_serve_the_slot(pack_hash, names, |other| {
            present.iter().any(|h| h.eq_ignore_ascii_case(other))
        });
        let file = pack_record.and_then(|rec| {
            let selected = selected.as_ref();
            serving_file(decided, pack_hash, rec, tmdb_id, (s, e), selected, prefs)
        });
        let served = names_the_pack
            || may_serve
                && match &file {
                    Some((_, Standing::WrongSound)) => true,
                    Some((_, standing)) => {
                        let only_here = !owned.iter().any(|(h, other)| {
                            !h.eq_ignore_ascii_case(pack_hash) && other.provides.contains(&(s, e))
                        });
                        let quality = episode_quality(
                            &decided.judged,
                            (pack_hash, copy),
                            pack_record,
                            tmdb_id,
                            (s, e),
                            prefs,
                        );
                        let fails =
                            matches!(standing, Standing::Unchecked(Subtitles | AssumedSound));
                        only_here
                            && (fetched
                                || quality.is_some_and(|q| {
                                    (fails && q.unverified) || points::is_ruled_out(&q, prefs)
                                }))
                    }
                    None => false,
                };
        if !served {
            continue;
        }
        if keeps_a_file_of(decided, records, tmdb_id, (s, e)) {
            debug!("upgrade: tmdb {tmdb_id} s{s}e{e}: an admin keeps a file of it; not replacing");
            continue;
        }
        let refused = decided
            .turned_away
            .refuses(pack_hash, MediaKind::Series, tmdb_id, &[(s, e)]);
        match file {
            Some((path, Standing::WrongSound)) if !refused => {
                if left.is_none() {
                    left = Some(left_to_the_repoint(app, decided, tmdb_id).await);
                }
                if left.as_ref().is_some_and(|left| left.contains(&(s, e))) {
                    debug!("upgrade: tmdb {tmdb_id} s{s}e{e} has the wrong sound; the selection repoint gives it another copy");
                    continue;
                }
                match sorted.wrong_files.iter_mut().find(|(p, _)| *p == path) {
                    Some((_, episodes)) => episodes.push((s, e)),
                    None => sorted.wrong_files.push((path, vec![(s, e)])),
                }
            }
            _ => sorted.served.push((s, e)),
        }
    }
    sorted
}

/// The singles of `raws` that phase (a2) may move an episode to from the file `served` of a pack,
/// best first: the cached improvements [`rank_changes`] ranks against that file, but not one found
/// this tick to be no single (`not_singles`, see [`EpisodeTick`]), which this phase can never adopt.
///
/// Why no show pass undoes another for one pack and one single ([`points::may_gather`] says what
/// happens with a third copy): each single (a2) adopts has the whole step more than the pack's
/// file for its episode, and consolidation takes a pack only for a loss of less than the step
/// ([`points::may_gather`]), judging each staged episode at the file (a2) will read
/// ([`staged_episode_quality`]). It therefore never takes the split pack back. A single of less than
/// the step more comes only from the rules for a file that is unchecked, of unknown quality or of a
/// ruled-out kind. Consolidation takes back no pack for the last, and takes a pack only on a probe
/// `Pass` and with known kinds, so a pack split for the other two is folded back at most once.
async fn pack_split_candidates(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    raws: &[release::RawCandidate],
    served: &ServedFile,
    owned_hashes: &[String],
    req: &crate::store::AcquireRequest,
    not_singles: &std::collections::HashSet<String>,
) -> Result<Vec<release::ReleaseInfo>, UpgradeSkip> {
    let mut ranked = rank_changes(
        app,
        MediaKind::Series,
        tmdb_id,
        raws,
        served,
        owned_hashes,
        req,
    )
    .await?;
    ranked.retain(|cand| !not_singles.contains(&cand.info_hash.to_ascii_lowercase()));
    Ok(ranked)
}

/// What every search of phase (a2) for a single to move an episode of a pack to has in common.
pub(super) struct SingleSearch<'a> {
    pub(super) imdb_id: &'a str,
    /// The pack's request, whose season and episode each search sets.
    pub(super) request: &'a crate::store::AcquireRequest,
    pub(super) group_hashes: &'a [String],
    pub(super) not_singles: &'a std::collections::HashSet<String>,
}

/// What one search of phase (a2) found ([`SingleSearch::run`]).
pub(super) struct SinglesFound {
    pub(super) req: crate::store::AcquireRequest,
    pub(super) raws: Vec<release::RawCandidate>,
    /// The results that may be packs, which `raws` leaves out where their names say so.
    pub(super) packs: Vec<release::RawCandidate>,
    /// The candidates of `raws`, best first ([`pack_split_candidates`]).
    pub(super) ranked: Vec<release::ReleaseInfo>,
    /// Whether the search was answered. One that failed gives no candidate and says nothing about
    /// what there is.
    pub(super) answered: bool,
}

impl SingleSearch<'_> {
    /// Search for singles of one episode that improve on `bar`, or say how the show's visit stops:
    /// a move to another account waits, the show's numbers moved, or the candidates could not be
    /// ranked.
    pub(super) async fn run(
        &self,
        app: &UpgradePass<'_>,
        tmdb_id: u64,
        (season, episode): (u32, u32),
        bar: &ServedFile,
    ) -> Result<SinglesFound, ShowEpisodePass> {
        if move_waits(app) {
            return Err(ShowEpisodePass {
                busy: true,
                ..Default::default()
            });
        }
        let deferred = || ShowEpisodePass {
            deferred: true,
            ..Default::default()
        };
        let req = crate::store::AcquireRequest {
            imdb_id: self.imdb_id.to_string(),
            season: Some(season),
            episode: Some(episode),
            ..self.request.clone()
        };
        let found = app
            .scraper
            .find(self.imdb_id, MediaKind::Series, Some(season), Some(episode))
            .await;
        let answered = found.is_ok();
        if answered {
            app.was_answered();
        } else {
            app.cuts_short();
        }
        let mut raws = found.unwrap_or_default();
        let packs = raws.iter().filter(|c| !is_single_episode_stream(c));
        let packs = packs.cloned().collect();
        // Nor here can a stream named as a season pack be adopted (`is_pack_stream`).
        raws.retain(|c| !is_pack_stream(c));
        if app.numbers_moved(tmdb_id, self.imdb_id) {
            debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {NUMBERS_MOVED}; deferring");
            return Err(deferred());
        }
        let ranked = pack_split_candidates(
            app,
            tmdb_id,
            &raws,
            bar,
            self.group_hashes,
            &req,
            self.not_singles,
        )
        .await
        .map_err(|_| deferred())?;
        Ok(SinglesFound {
            req,
            raws,
            packs,
            ranked,
            answered,
        })
    }
}

impl SingleSearch<'_> {
    /// The episodes of `others`, those a pack serves beside its sample, that are still worth a
    /// search of their own once the sample's found nothing for it: those whose file one of its
    /// results `raws` would improve, and those of a ruled-out kind (`ruled_out`), whatever the
    /// results promise. Each result is judged as a release of the other file's episode, so one a
    /// person corrected away from that episode promises nothing there.
    pub(super) async fn promised(
        &self,
        app: &UpgradePass<'_>,
        tmdb_id: u64,
        raws: &[release::RawCandidate],
        others: &[((u32, u32), ServedFile)],
        ruled_out: &std::collections::HashSet<(u32, u32)>,
    ) -> Result<std::collections::HashSet<(u32, u32)>, UpgradeSkip> {
        let mut worth = std::collections::HashSet::new();
        for (episode, file) in others {
            let promises = async || {
                let req = crate::store::AcquireRequest {
                    imdb_id: self.imdb_id.to_string(),
                    season: Some(episode.0),
                    episode: Some(episode.1),
                    ..self.request.clone()
                };
                let (owned, singles) = (self.group_hashes, self.not_singles);
                pack_split_candidates(app, tmdb_id, raws, file, owned, &req, singles).await
            };
            if ruled_out.contains(episode) || !promises().await?.is_empty() {
                worth.insert(*episode);
            }
        }
        Ok(worth)
    }
}

/// How the searches for the files of one pack went in a visit of phase (a2). A file has had its
/// search, and waits its week ([`note_searched`]), once each episode it serves has had one and one
/// of them found nothing: while one gave no answer, the wait would hold that episode too.
pub(super) struct PackSearches<'a> {
    pub(super) tmdb_id: u64,
    pub(super) pack_hash: &'a str,
    /// The pack's file of each episode that waits a week then: one that is unchecked, or of a
    /// ruled-out kind.
    pub(super) waits_for: std::collections::BTreeMap<(u32, u32), String>,
    /// The episodes whose file is of a ruled-out kind.
    pub(super) ruled_out: std::collections::HashSet<(u32, u32)>,
    /// The episodes that have had their search in this visit, and those it found nothing for.
    pub(super) searched: std::collections::HashSet<(u32, u32)>,
    pub(super) found_nothing: std::collections::HashSet<(u32, u32)>,
    /// A pack that may replace this one gave no answer when its files were read
    /// ([`PackReplaced::Waits`]). A later visit reads it again, so no search of this one counts as
    /// finding nothing.
    pub(super) a_pack_waits: bool,
}

impl PackSearches<'_> {
    /// Note that `episode` has had its search, or that the sample's promised nothing for it, and
    /// whether that `found_nothing`. It found something when the pick of the episode gave way to a
    /// better copy for it ([`give_to_a_better_copy`]).
    pub(super) async fn had(
        &mut self,
        app: &UpgradePass<'_>,
        episode: (u32, u32),
        found_nothing: bool,
    ) {
        self.searched.insert(episode);
        let slot = crate::store::episode_slot(self.tmdb_id, episode.0, episode.1);
        if found_nothing && !self.a_pack_waits && !app.was_given(&slot) {
            self.found_nothing.insert(episode);
        }
        let Some(path) = self.waits_for.get(&episode) else {
            return;
        };
        let of_the_file: Vec<&(u32, u32)> = (self.waits_for.iter())
            .filter(|(_, other)| *other == path)
            .map(|(episode, _)| episode)
            .collect();
        let all_searched = of_the_file.iter().all(|ep| self.searched.contains(*ep));
        if all_searched
            && of_the_file
                .iter()
                .any(|ep| self.found_nothing.contains(*ep))
        {
            note_searched(app, self.pack_hash, path).await;
            if self.ruled_out.contains(&episode) {
                app.note_nothing_replaces(self.pack_hash, path);
            }
        }
    }

    /// The same for each file the visit does not search for, all but the `sample` and those `worth`
    /// a search, once the sample's results promised nothing for it: the pack would else be searched
    /// for on every pass, each time with another of its files as the sample (ruling 2 of the points
    /// plan).
    pub(super) async fn the_rest_had_theirs(
        &mut self,
        app: &UpgradePass<'_>,
        sample: (u32, u32),
        worth: &std::collections::HashSet<(u32, u32)>,
    ) {
        let rest: Vec<(u32, u32)> = (self.waits_for.keys().copied())
            .filter(|episode| *episode != sample && !worth.contains(episode))
            .collect();
        for episode in rest {
            self.had(app, episode, true).await;
        }
    }
}

/// Whether a pack may be replaced whole as far as the episodes it does not serve go (ruling 53 of
/// the points plan): each episode the pack `pack_hash`, the copy `rec` of the show `tmdb_id`, holds
/// is among those `served` to be judged, or has a slot that names another copy in the account
/// (`present`). An episode left out for any other reason keeps the pack.
pub(super) async fn serves_the_rest_elsewhere(
    app: &AppState,
    tmdb_id: u64,
    (pack_hash, rec): (&str, &TitleCopy),
    served: &[((u32, u32), ServedFile)],
    present: &[String],
) -> bool {
    for &(season, episode) in &rec.provides {
        if served.iter().any(|(ep, _)| *ep == (season, episode)) {
            continue;
        }
        let slot = crate::store::episode_slot(tmdb_id, season, episode);
        let names = app.store.get_selection(slot).await;
        let another = names.is_some_and(|sel| {
            !sel.hash.eq_ignore_ascii_case(pack_hash)
                && present.iter().any(|h| h.eq_ignore_ascii_case(&sel.hash))
        });
        if !another {
            return false;
        }
    }
    true
}

/// Rule 26 of the unread-files design, before phase (a) of a show visit: replace each pack of the
/// show `tmdb_id` whose every copy has the wrong sound, or is of a ruled-out kind beside one that
/// has, by one pack ([`replace_pack`]), against a bar of unknown quality for the wrong sound. Taken
/// are only the packs that are `Verified` and of one season, that a swap could delete
/// ([`may_replace_whole`]), whose every episode they serve, by its slot or with no slot as in rule
/// 27 ([`pack_episodes`]), with such a file, one of them due a search ([`due_a_search`]). A pack
/// whose files are still being read ([`crate::languages::Judged::still_being_read`]) waits. So does
/// one a player is reading, or whose replacement gave no answer to a read of one of its files, and
/// the visit goes on (ruling AC of the unread-files plan). A pack with no wrong sound is phase
/// (a2)'s, which asks for a pack with the search for its worst file (rule 24 of the points design).
///
/// `owned` and `records` are the show's copies and their records ([`show_copies`]), and
/// `exclude_hashes`, every hash the show owns, are never staged as a replacement: on TorBox a re-add
/// of an owned infohash returns the SAME torrent id, so the clean-up of a candidate that falls short
/// would delete that torrent. Each replacement adopted is appended to `adopted` as `(hash, torrent
/// id)` ([`ShowEpisodePass::adopted`]), and the torrents in the account are those in either. A pack
/// it searched for and did not replace is left to phase (a2), which searches for its files one at a
/// time and notes those searches.
pub(super) async fn replace_wrong_sound_packs(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    (owned, records): (
        &[(String, TitleCopy)],
        &std::collections::HashMap<String, TorrentRecord>,
    ),
    exclude_hashes: &[String],
    imdb_id: &str,
    idle_window: Duration,
    adopted: &mut Vec<(String, String)>,
) -> WrongSoundPacks {
    let mut out = WrongSoundPacks::default();
    let Some(search) = PackSearch::read(app, tmdb_id, imdb_id, exclude_hashes, idle_window).await
    else {
        out.ended = PackPhase::Deferred;
        return out;
    };
    let decided = search.decided;
    for (pack_hash, rec) in owned
        .iter()
        .filter(|(_, r)| r.provides.len() > 1 && r.status == OwnedStatus::Verified)
    {
        if move_waits(app) {
            out.ended = PackPhase::Busy;
            return out;
        }
        let present: Vec<String> = exclude_hashes
            .iter()
            .chain(adopted.iter().map(|(h, _)| h))
            .cloned()
            .collect();
        let PackEpisodes {
            served,
            wrong_files,
        } = pack_episodes(
            app,
            decided,
            tmdb_id,
            (pack_hash, rec),
            owned,
            records,
            &present,
        )
        .await;
        let wrong: std::collections::HashSet<(u32, u32)> = wrong_files
            .iter()
            .flat_map(|(_, episodes)| episodes.iter().copied())
            .collect();
        let record = records.get(&pack_hash.to_ascii_lowercase());
        let prefs = &app.config.acquisition.prefs;
        let ruled_out = |ep: &(u32, u32)| {
            let refuses = &decided.turned_away;
            let of_it = (pack_hash.as_str(), rec);
            let quality = episode_quality(&decided.judged, of_it, record, tmdb_id, *ep, prefs);
            !refuses.refuses(pack_hash, MediaKind::Series, tmdb_id, &[*ep])
                && quality.is_some_and(|q| points::is_ruled_out(&q, prefs))
        };
        let every_one_goes = (rec.provides.iter())
            .all(|ep| wrong.contains(ep) || (served.contains(ep) && ruled_out(ep)));
        if wrong.is_empty() || !every_one_goes {
            continue;
        }
        let ruled_out_due = served.iter().any(|&ep| {
            let file =
                record.and_then(|r| standing_in(decided, pack_hash, r, tmdb_id, Some(ep), prefs));
            file.is_some_and(|(path, _)| due_a_search(app, decided, pack_hash, &path, true))
        });
        let wrong_due = (wrong_files.iter())
            .any(|(path, _)| due_a_search(app, decided, pack_hash, path, false));
        if !wrong_due && !ruled_out_due {
            continue;
        }
        let Some(season) = may_replace_whole(app, decided, tmdb_id, pack_hash, rec).await else {
            continue;
        };
        if !app.swaps_left() {
            debug!(
                "upgrade: tmdb {tmdb_id} s{season} pack {}: {ENOUGH_REPLACED}",
                short_hash(pack_hash)
            );
            out.ended = PackPhase::Deferred;
            return out;
        }
        let target = PackTarget {
            hash: pack_hash,
            rec,
            season,
            bars: pack_bars(app, decided, tmdb_id, (pack_hash, rec), record).await,
            found: None,
        };
        let replaced = replace_pack(app, &search, target, adopted).await;
        match replaced {
            PackReplaced::Deferred => {
                out.ended = PackPhase::Deferred;
                return out;
            }
            PackReplaced::Busy => {
                out.ended = PackPhase::Busy;
                return out;
            }
            PackReplaced::Waits => out.waiting.push(pack_hash.clone()),
            PackReplaced::Replaced | PackReplaced::Searched => {}
        }
    }
    out
}

/// How [`replace_wrong_sound_packs`] ended.
#[derive(Debug)]
pub(super) struct WrongSoundPacks {
    pub(super) ended: PackPhase,
    /// The packs that wait for a later pass: a copy of it is being read, or a read of a file of its
    /// replacement gave no answer.
    pub(super) waiting: Vec<String>,
}

impl Default for WrongSoundPacks {
    fn default() -> Self {
        WrongSoundPacks {
            ended: PackPhase::Done,
            waiting: Vec::new(),
        }
    }
}

/// Whether the pack `pack_hash`, the copy `rec` of the show `tmdb_id`, may be replaced by one pack,
/// and the season it holds when it may: it is of one season, the search has that season as one
/// ([`split_by_the_search`]), and a swap could delete it ([`prunable_after_swap`]). Its files are
/// not being read ([`crate::languages::Judged::still_being_read`]).
pub(super) async fn may_replace_whole(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    tmdb_id: u64,
    pack_hash: &str,
    rec: &TitleCopy,
) -> Option<u32> {
    let season = rec.provides[0].0;
    if rec.provides.iter().any(|(s, _)| *s != season) {
        return None; // single-season packs only
    }
    if split_by_the_search(app, tmdb_id, season) {
        debug!(
            "upgrade: tmdb {} pack {} kept as it is: the search has season {} as several, and no pack of it is searched for",
            tmdb_id, short_hash(pack_hash), season
        );
        return None;
    }
    // Planning decision 3 of the unread-files plan: a pack the reading job is still going through
    // waits until it is read, or a day.
    if decided.judged.still_being_read(pack_hash, now_secs()) {
        debug!(
            "upgrade: tmdb {} pack {} kept as it is for now: its files are still being read",
            tmdb_id,
            short_hash(pack_hash)
        );
        return None;
    }
    // Nor one the swap could not prune (rule 40 and ruling 26): added directly with a file DMM
    // could not place, needed by another kept title, or added directly with its files still
    // unread. Its slots would move and it would stay beside its replacement, which would stage
    // another replacement on every visit. Asked before anything is staged, with an empty listing so
    // that no torrent serves (`tasks::serving_torrents`): a pack that holds a copy of another kept
    // title is left as it is. The carve-out for unread files reads the cached file lists whatever
    // the listing, so it keeps here what the prune would keep.
    let prunable = prunable_after_swap(
        app,
        &app.config,
        &(MediaType::Show, tmdb_id),
        &[pack_hash.to_string()],
        &[],
        Asked::BeforeStaging,
    )
    .await;
    if prunable.is_empty() {
        debug!(
            "upgrade: tmdb {} pack {} kept as it is: a swap could not prune it",
            tmdb_id,
            short_hash(pack_hash)
        );
        return None;
    }
    Some(season)
}

/// What [`replace_pack`] searches with for every pack of a show, the show's tables read once: its
/// blacklist, the releases corrected away from it and the admins' decisions.
pub(super) struct PackSearch<'p> {
    tmdb_id: u64,
    /// The id the show is searched for by.
    imdb_id: &'p str,
    /// Never staged as a replacement: every hash the show owns now.
    exclude_hashes: &'p [String],
    idle_window: Duration,
    blacklist: std::collections::HashSet<String>,
    corrected_away: std::collections::HashMap<String, crate::corrections::Away>,
    decided: &'p crate::selection::DecidedTables,
}

impl<'p> PackSearch<'p> {
    /// `None` when a table cannot be read.
    pub(super) async fn read(
        app: &'p UpgradePass<'_>,
        tmdb_id: u64,
        imdb_id: &'p str,
        exclude_hashes: &'p [String],
        idle_window: Duration,
    ) -> Option<PackSearch<'p>> {
        // Fetch the per-title blacklist ONCE and test membership in memory (mirrors
        // `rank_changes`), rather than one awaited redb read per ranked candidate.
        let blacklist = app
            .store
            .blacklisted_hashes_for(MediaKind::Series, tmdb_id)
            .await;
        let corrected_away = corrected_away_from(app, MediaKind::Series, tmdb_id)
            .await
            .ok()?;
        let decided = decided(app).await.ok()?;
        Some(PackSearch {
            tmdb_id,
            imdb_id,
            exclude_hashes,
            idle_window,
            blacklist,
            corrected_away,
            decided,
        })
    }
}

/// A pack [`replace_pack`] searches a replacement for.
pub(super) struct PackTarget<'a> {
    pub(super) hash: &'a str,
    /// The copy of the show it holds.
    pub(super) rec: &'a TitleCopy,
    /// The one season it holds.
    pub(super) season: u32,
    /// What a replacement must improve on: the file of each episode the pack serves
    /// ([`pack_bars`]).
    pub(super) bars: Vec<((u32, u32), ServedFile)>,
    /// The episode of the season that was searched for and what was found, when phase (a2) made the
    /// search. `None` has the season's first episode searched for.
    pub(super) found: Option<(u32, Vec<release::RawCandidate>)>,
}

/// The file of each episode the pack `pack_hash`, the copy `rec` of the show `tmdb_id` in the record
/// `record`, serves: those whose slot names no other torrent, or every episode it holds when each
/// slot does. A pack swap judges each episode at its own file (rule 24 of the points design). One
/// with the wrong sound, or that an admin turned the pack away for, sets no bar.
async fn pack_bars(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    tmdb_id: u64,
    (pack_hash, rec): (&str, &TitleCopy),
    record: Option<&TorrentRecord>,
) -> Vec<((u32, u32), ServedFile)> {
    let prefs = &app.config.acquisition.prefs;
    let (mut serves, mut others) = (Vec::new(), Vec::new());
    for &(season, episode) in &rec.provides {
        let slot = crate::store::episode_slot(tmdb_id, season, episode);
        let selected = app.store.get_selection(slot.clone()).await;
        let ep = (season, episode);
        let standing = record
            .and_then(|record| {
                let selected = selected.as_ref();
                serving_file(decided, pack_hash, record, tmdb_id, ep, selected, prefs)
            })
            .map_or(Standing::Unjudged, |(_, standing)| standing);
        let refused = decided
            .turned_away
            .refuses(pack_hash, MediaKind::Series, tmdb_id, &[ep]);
        let file = if refused || standing == Standing::WrongSound {
            ServedFile::with_no_bar()
        } else {
            let of_it = (pack_hash, rec);
            let quality = episode_quality(&decided.judged, of_it, record, tmdb_id, ep, prefs);
            ServedFile {
                quality: or_unread(quality),
                standing,
            }
        };
        if selected.is_none_or(|sel| sel.hash.eq_ignore_ascii_case(pack_hash)) {
            serves.push((ep, file));
        } else {
            others.push((ep, file));
        }
    }
    if serves.is_empty() {
        others
    } else {
        serves
    }
}

/// Rule 24 of the points design: whether a pack that serves its episodes at `pack` may be replaced
/// by one that serves each at `candidate`: every one of them gains the step, or is of a ruled-out
/// kind. The other rules for a replacement hold too ([`points::improvement`]), so none still has to
/// be read.
pub(super) fn a_better_pack(
    pack: &[QualitySummary],
    candidate: &QualitySummary,
    prefs: &crate::config::QualityPrefs,
) -> bool {
    !pack.is_empty()
        && pack.iter().all(|owned| {
            points::improvement(owned, candidate, prefs) == points::Improvement::Upgrade
                && (points::is_ruled_out(owned, prefs)
                    || points::gains_the_step(owned, candidate, prefs))
        })
}

/// How [`replace_pack`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PackReplaced {
    /// A replacement was adopted.
    Replaced,
    /// None was, or the pack left the account.
    Searched,
    /// This pack waits for a later visit, and the visit goes on (ruling AC of the unread-files
    /// plan): a copy of it is being read, or a read of a file of a replacement gave no answer.
    /// The caller leaves the round-robin cursor unstamped.
    Waits,
    /// Deferred mid-tick: the caller leaves the round-robin cursor unstamped.
    Deferred,
    /// The provider is busy ([`UpgradeSkip::Busy`]): end the pass.
    Busy,
}

/// Search for a pack that replaces `target`, a pack of the show searched for, or look for it among
/// what a search found already, and swap the first that improves on each file `target` serves
/// ([`ServedFile::goes_for_a_pack`]), covers every episode it provides and whose files the swap puts
/// in a slot all pass their check ([`check_staged_pack`], rule 28 of the unread-files design). The
/// slots the pack serves (or that have none) move to the replacement, and the pack is pruned. A
/// pack that turns out to fall short is dropped and remembered ([`PACKS_FOUND`]).
pub(super) async fn replace_pack(
    app: &UpgradePass<'_>,
    search: &PackSearch<'_>,
    target: PackTarget<'_>,
    adopted: &mut Vec<(String, String)>,
) -> PackReplaced {
    let PackSearch {
        tmdb_id,
        imdb_id,
        exclude_hashes,
        idle_window,
        ..
    } = *search;
    let PackTarget {
        hash: pack_hash,
        rec,
        season,
        mut bars,
        found,
    } = target;
    let prefs = &app.config.acquisition.prefs;
    let decided = search.decided;
    let in_its_place = FoundFor::PackInPlaceOf(pack_hash.to_ascii_lowercase());
    let turned_away = &decided.turned_away;
    // The exact episode set the OLD pack supplied: the replacement must cover all of these, and
    // only their slots are candidates for a repoint (see `slot_files` below).
    let need: Vec<u32> = rec.provides.iter().map(|(_, e)| *e).collect();
    let need_set: std::collections::HashSet<u32> = need.iter().copied().collect();
    let copies = copies_serving(app, MediaKind::Series, tmdb_id, Some(&rec.provides)).await;
    // The releases passed over for an episode whose slot holds this pack as its pick (rule
    // 17): the swap would move that slot, so it never moves it to one of them.
    let passed_over: std::collections::HashSet<String> = rec
        .provides
        .iter()
        .filter_map(|&(s, e)| {
            live_pick(decided, &crate::store::episode_slot(tmdb_id, s, e))
                .filter(|mark| mark.hash.eq_ignore_ascii_case(pack_hash))
        })
        .flat_map(|mark| mark.passed_over.iter().map(|h| h.to_ascii_lowercase()))
        .collect();

    let (first_searched, raws) = match found {
        Some(found) => found,
        None => {
            let found = app
                .scraper
                .find(imdb_id, MediaKind::Series, Some(season), Some(1))
                .await;
            let Ok(raws) = found else {
                app.cuts_short();
                return PackReplaced::Searched;
            };
            app.was_answered();
            if app.numbers_moved(tmdb_id, imdb_id) {
                debug!("upgrade: tmdb {tmdb_id} s{season}: {NUMBERS_MOVED}; deferring");
                return PackReplaced::Deferred;
            }
            (1, raws)
        }
    };
    // The episode searched for, which the names of what the search found are read against.
    let searched = Some((season, first_searched));
    let order = ordering_prefs(app, &rec.request);
    let Ok(readings) = readings_of_found(app, &raws).await else {
        debug!("upgrade: tmdb {tmdb_id} s{season}: the readings could not be read; deferring");
        return PackReplaced::Deferred;
    };
    // Read before the first candidate that could be staged.
    let mut foreseen: Option<Foreseen<'_>> = None;
    let wanted = crate::languages::Wanted::of(prefs, &rec.request);
    for cand in rank_cached_pack_candidates(&raws, &order, exclude_hashes, &readings) {
        let hash = cand.info_hash.to_ascii_lowercase();
        if search.blacklist.contains(&hash) {
            continue;
        }
        // Nor a pack a person corrected away from an episode of this season, or an admin
        // turned away for one (decision 12 of the releases plan).
        if search
            .corrected_away
            .get(&hash)
            .is_some_and(|away| refuses_season(away, season))
            || turned_away.refuses_season(&hash, tmdb_id, season)
            || passed_over.contains(&hash)
        {
            continue;
        }
        // Nor one dropped before because dedup would have deleted it again (ruling V), or one
        // with a file the swap would put in a slot whose tracks cannot be parsed (ruling AA).
        if app
            .engine
            .upgrade_was_undone(&(MediaType::Show, tmdb_id), &in_its_place, &hash)
            || known_unreadable_pack(app, tmdb_id, season, &hash)
            || passed_over_for_now(app, MediaKind::Series, tmdb_id, &hash)
        {
            continue;
        }
        // What the pack was found to hold when it was staged before, else what it promises.
        let known = pack_found_before(app, (tmdb_id, season, &hash));
        if known
            .as_ref()
            .is_some_and(|known| !need_set.is_subset(&known.episodes))
        {
            continue;
        }
        let cand_q = QualitySummary::of(&cand);
        let as_found = QualitySummary::of_candidate(&cand);
        let improves_on_every_file = bars.iter().all(|((_, episode), served)| {
            let known = known.as_ref().and_then(|known| known.files.get(episode));
            let known = known.map(|file| file.quality(&wanted));
            served.goes_for_a_pack(known.as_ref().unwrap_or(&as_found), prefs)
        });
        if !improves_on_every_file {
            continue;
        }
        // Nor any other hash that has a record, of this show, another title or only shown:
        // staging would overwrite its record (as in `rank_changes`).
        if app
            .store
            .get_torrent(cand.info_hash.clone())
            .await
            .is_some()
        {
            continue;
        }
        // Rule 12 of the points design: a better copy that is there already takes the slot of a pick,
        // and the pack goes on being replaced for the episodes left to it. Asked once in a visit.
        if foreseen.is_none() {
            let title = (MediaType::Show, tmdb_id);
            let slots = bars.iter();
            let slots = slots.map(|((s, e), _)| crate::store::episode_slot(tmdb_id, *s, *e));
            let of_it = |slot: &String| {
                live_pick(decided, slot)
                    .is_some_and(|mark| mark.hash.eq_ignore_ascii_case(pack_hash))
            };
            let slots: Vec<String> = slots.filter(of_it).collect();
            let found = std::slice::from_ref(&cand);
            let given = give_to_a_better_copy(app, &title, &slots, found, idle_window).await;
            if given == PickedSlot::BeingRead {
                return PackReplaced::Waits;
            }
        }
        bars.retain(|((s, e), _)| !app.was_given(&crate::store::episode_slot(tmdb_id, *s, *e)));
        if bars.is_empty() {
            return PackReplaced::Searched;
        }
        // Ruling 29: nor one that dedup would remove again. The swap replaces this pack alone.
        if foreseen.is_none() {
            let title = (MediaType::Show, tmdb_id);
            let episodes = Replacing::Episodes(&rec.provides);
            foreseen = Some(foresee(app, &title, episodes, Taking::Of(pack_hash)).await);
        }
        let replaced = [pack_hash.to_string()];
        if let Some(foreseen) = &foreseen {
            if !foreseen.lasts(&cand, &replaced).await {
                continue;
            }
        }
        if being_read(app, &copies, idle_window).await {
            return PackReplaced::Waits; // the pack is being read; retry it next tick
        }
        match may_stage(app).await {
            Ok(()) => {}
            Err(UpgradeSkip::Busy(_)) => return PackReplaced::Busy,
            Err(_) => return PackReplaced::Deferred,
        }
        match app.may_add(MediaKind::Series, tmdb_id, &cand.info_hash) {
            MayAdd::Yes => {}
            MayAdd::NotThisOne => {
                app.waits_for_a_pack(&replaced);
                continue;
            }
            MayAdd::NoMore => {
                debug!(
                    "upgrade: tmdb {tmdb_id} pack {}: {ENOUGH_REPLACED}",
                    short_hash(pack_hash)
                );
                return PackReplaced::Deferred;
            }
        }
        let Ok(corrections) = staging_corrections(app, tmdb_id, &cand.info_hash).await else {
            return PackReplaced::Deferred;
        };

        let all = FileSelection::AllVideos;
        let show = (MediaKind::Series, tmdb_id);
        let StagedTorrent {
            torrent_id, fresh, ..
        } = match stage_for_the_pass(app, show, &cand.info_hash, all).await {
            Ok(v) => v,
            // The provider queued the add: every other pack's would be queued too.
            Err(UpgradeSkip::Busy(_)) => return PackReplaced::Busy,
            Err(_) => {
                // The weeks of the old pack's files can start on different days, and the search for
                // each would ask for the release again.
                let title = (MediaType::Show, tmdb_id);
                let mut old = bars.iter().map(|(_, file)| &file.quality);
                if old.any(|quality| points::is_ruled_out(quality, prefs)) {
                    note_a_refusal(app, &title, &in_its_place, &hash);
                }
                continue;
            }
        };
        // Episodes as `observe` records them for the same torrent: the release's corrections
        // first, then the names, code-less pack files under an explicit season included
        // ([`crate::acquire::episode_files_as_corrected`]), in the numbering of the search that
        // found the pack, as the visit read it.
        let numberings = app.numberings_of(tmdb_id);
        let numbering = numberings.of(tmdb_id);
        let eps = crate::acquire::episode_files_as_corrected(
            &fresh,
            &corrections,
            tmdb_id,
            numbering,
            searched,
        );
        // Every episode of the season it holds; none of a multi-season pack, which is no clean
        // replacement.
        let one_season = eps.iter().all(|(s, _, _)| *s == season);
        let mut holds = PackFound {
            episodes: (eps.iter().filter(|_| one_season))
                .map(|(_, e, _)| *e)
                .collect(),
            files: Default::default(),
        };
        if !need_set.is_subset(&holds.episodes) {
            // It must cover every episode the old pack provided. Its files never change, so it is
            // not staged again for a pack that needs an episode it lacks.
            discard_staged(app, &cand.info_hash, &torrent_id).await;
            remember_pack_found(app, (tmdb_id, season, &hash), holds);
            continue;
        }
        let Some((rs, re, rpath)) = eps.iter().find(|(s, _, _)| *s == season) else {
            discard_staged(app, &cand.info_hash, &torrent_id).await;
            continue;
        };
        // Repoint only the old pack's episodes whose slot it serves (or that have none) — a slot
        // already serving another owned copy (e.g. a better single adopted by phase (a)) keeps
        // it; the old pack's prune doesn't touch that copy.
        let mut slot_files: Vec<(String, String)> = Vec::new();
        let mut in_slots: Vec<((u32, u32), String)> = Vec::new();
        for (s, e, p) in eps.iter().filter(|(_, e, _)| need_set.contains(e)) {
            let slot = crate::store::episode_slot(tmdb_id, *s, *e);
            let served_elsewhere = app
                .store
                .get_selection(slot.clone())
                .await
                .is_some_and(|sel| !sel.hash.eq_ignore_ascii_case(pack_hash));
            if !served_elsewhere {
                slot_files.push((slot, p.clone()));
                in_slots.push(((*s, *e), p.clone()));
            }
        }
        // Every file the swap puts in a slot, and every other file the scan will place on an
        // episode, is read; the first must pass the title check, and those in a slot must pass
        // (rule 28 and ruling Z).
        let files = staged_show_files(&fresh, tmdb_id, &cand_q, &corrections, numbering, searched);
        let none_left_out = std::collections::HashSet::new();
        let first = ((*rs, *re), rpath.as_str());
        let checked = pack_files_to_read(&in_slots, &files, tmdb_id, &none_left_out, first);
        // Each file it puts in a slot must improve on the pack's file of the episode: by its names
        // before it is read, and once more by what was read. A pack that falls short is dropped,
        // and what its files are is remembered.
        let mut improves = |read: &ReadFiles| {
            holds.files.clear();
            let files = checked.in_slots.iter();
            files.fold(true, |every, ((_, episode), path)| {
                let found = crate::languages::FoundFile {
                    release: cand_q.clone(),
                    path: path.clone(),
                    reading: read.get(path).cloned().flatten(),
                };
                let file = found.quality(&wanted);
                let mut of_it = bars.iter().filter(|((_, e), _)| e == episode);
                let better = of_it.all(|(_, served)| served.goes_for_a_pack(&file, prefs));
                // Of two files of one episode, the one that falls short is remembered.
                if !better || !holds.files.contains_key(episode) {
                    holds.files.insert(*episode, found);
                }
                every && better
            })
        };
        let read_before = readings.get(&hash).cloned().unwrap_or_default();
        if !improves(&read_before) {
            debug!(
                "upgrade: tmdb {tmdb_id} s{season} pack {}: a file reads below the step over the pack's file of its episode; not adopted",
                short_hash(&cand.info_hash)
            );
            discard_staged(app, &cand.info_hash, &torrent_id).await;
            remember_pack_found(app, (tmdb_id, season, &hash), holds);
            continue;
        }
        let base = crate::store::AcquireRequest {
            imdb_id: imdb_id.to_string(),
            ..rec.request.clone()
        };
        let staged = StagedCandidate {
            hash: &cand.info_hash,
            torrent_id: &torrent_id,
            fresh: &fresh,
            corrections: &corrections,
            numbering,
            searched,
        };
        match check_staged_pack(app, staged, &checked, tmdb_id, &base).await {
            Ok(()) => {
                let Some(read) = read_of_pack(app, &hash, &checked).await else {
                    discard_staged(app, &cand.info_hash, &torrent_id).await;
                    app.was_not_at_fault(MediaKind::Series, tmdb_id, &hash);
                    return PackReplaced::Waits;
                };
                // Each of those files was read ([`read_of_pack`]).
                if !improves(&read) {
                    info!(
                        "upgrade: tmdb {tmdb_id} s{season} pack {} is dropped after its check: {LESS_THAN_ITS_NAME}",
                        short_hash(&cand.info_hash)
                    );
                    discard_staged(app, &cand.info_hash, &torrent_id).await;
                    remember_pack_found(app, (tmdb_id, season, &hash), holds);
                    continue;
                }
                app.passed(MediaKind::Series, tmdb_id, &hash);
            }
            Err(StagedReject::NextCandidate { why: reason, .. }) => {
                debug!(
                    "upgrade: tmdb {} s{} pack candidate {} not adopted: {}",
                    tmdb_id,
                    season,
                    short_hash(&cand.info_hash),
                    reason
                );
                continue;
            }
            // No verdict (TMDB unreachable): not blacklisted; defer the pack to a later tick.
            Err(StagedReject::TitleUnavailable) => return PackReplaced::Deferred,
            // A read that gave no answer (a CDN fetch that failed transiently) is not held against
            // the candidate, and the pack waits for a later visit, which reads only the files
            // read without an answer.
            Err(StagedReject::ProbeDeferred) => return PackReplaced::Waits,
        }
        let mut base_req = base;
        // A show with a translation records the episode searched, which the scan reads the
        // pack's names against, as it was read here.
        if numbering.is_some() {
            (base_req.season, base_req.episode) = (Some(season), Some(first_searched));
        }
        // `provides` is every episode the replacement holds (it is single-season, checked
        // above), extras included: `provides` never moves a slot, and leaving an extra out would
        // make `monitor_episodes` treat it as unowned and acquire a duplicate single.
        let mut provides: Vec<(u32, u32)> = eps.iter().map(|(s, e, _)| (*s, *e)).collect();
        provides.sort_unstable();
        provides.dedup();
        if record_staged(
            app,
            &cand.info_hash,
            &torrent_id,
            TitleCopy {
                request: base_req,
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides,
                quality: Some(cand_q.clone()),
            },
        )
        .await
        .is_err()
        {
            return PackReplaced::Deferred; // rolled back; reconsider the pack next tick
        }
        match apply_upgrade(
            app,
            StagedUpgrade {
                hash: cand.info_hash.clone(),
                torrent_id: torrent_id.clone(),
                slot_files,
                files,
                info: fresh,
            },
            PrunePlan::Replaced(ReplacedPrune {
                title: (MediaType::Show, tmdb_id),
                found_for: in_its_place.clone(),
                replaced: vec![pack_hash.to_string()],
                config: app.config.clone(),
            }),
            idle_window,
        )
        .await
        {
            Ok(()) => {
                info!(
                    "upgrade: tmdb {} s{} pack {} replaced by pack {}",
                    tmdb_id,
                    season,
                    short_hash(pack_hash),
                    short_hash(&cand.info_hash)
                );
                adopted.push((cand.info_hash.clone(), torrent_id));
                return PackReplaced::Replaced; // one replacement per pack per tick
            }
            // The old pack left the account during the pass: the replacement was rolled back
            // and there is nothing left to replace.
            Err(SwapSkip::Gone(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{} pack {}: {}",
                    tmdb_id,
                    season,
                    short_hash(pack_hash),
                    reason
                );
                return PackReplaced::Searched;
            }
            Err(SwapSkip::Undone(reason)) => {
                info!("upgrade: tmdb {tmdb_id} s{season} pack {reason}; trying the next pack");
                continue;
            }
            // A post-stage defer: a listing failure, a mid-stage read or a table that could not
            // be read rolled the staged pack back, a failed selection write kept it owned
            // (possibly with some slots repointed; the old pack stays), or the staged pack's
            // record no longer stood (nothing pruned). Each must propagate so the caller leaves
            // the round-robin cursor unstamped and this pack is reconsidered next tick — NOT
            // swallowed as a false "pack corrected".
            Err(SwapSkip::Deferred(_)) => return PackReplaced::Deferred,
        }
    }
    PackReplaced::Searched
}

/// How [`replace_wrong_sound_packs`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PackPhase {
    /// Completed, whether or not a pack was replaced.
    Done,
    /// Deferred mid-tick: the caller leaves the round-robin cursor unstamped.
    Deferred,
    /// The provider is busy ([`UpgradeSkip::Busy`]): end the pass.
    Busy,
}

#[cfg(test)]
mod tests;
