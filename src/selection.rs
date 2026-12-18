//! Serve the best copy already in the account: repoint a movie or episode `selection` slot from the
//! copy it serves to a strictly better one that is present, and give a show episode that several
//! present copies hold, and no slot covers, a slot on the best of them.
//!
//! The VFS shows only a slot's selected file. Slots are written when the engine verifies a copy
//! (`observe`) or swaps in an upgrade, so a better copy that arrived any other way (an
//! account-mirror copy, pre-existing or re-added by hand, gets no slot of its own) stayed hidden
//! behind the worse copy the slot already named, and an episode whose copies all came that way had
//! no slot at all, so the VFS listed it once per copy. The scan loop runs
//! [`repoint_to_better_copies`] after dedup, so every such episode gets a slot and every slot ends
//! up serving the best present copy, judged by the file it would serve (a mixed-quality pack is not
//! ranked by its best file). The copies are read from the torrents' records, file by file, so a
//! movie slot moves onto a film's copy inside a set of several films, and off one, like any other.

use crate::rd_client::TorrentInfo;
use crate::read_activity::ReadActivity;
use crate::short_hash;
use crate::store::{OwnedStatus, SelectionEntry, Store};
use crate::torrents::{FileRecord, Placement, TitleCopy, TorrentRecord};
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{debug, info, warn};

/// The upgrade engine's resolution rules, which the planner must not undo: with
/// `allow_resolution_downgrade` the engine moves slots off copies above `max_resolution` (the
/// ceiling), so the planner never moves a slot onto one. Without it the ceiling plays no part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepointRules {
    /// `MAX_RESOLUTION` as a height (720/1080/2160).
    pub max_resolution: u16,
    /// `ALLOW_RESOLUTION_DOWNGRADE`.
    pub allow_resolution_downgrade: bool,
}

/// What an admin decided that the repoint and dedup read (rules 18, 25 and 29 of the releases
/// design): the releases turned away, the live pick marks by slot (a mark is live while its slot
/// names its hash, `Store::try_live_slot_picks`), and the lowercased hashes of the picks still
/// open, requested and not yet swapped in or failed ([`DecidedTables::read`]).
#[derive(Clone, Copy)]
pub(crate) struct Decided<'a> {
    pub turned_away: &'a crate::turned_away::TurnedAway,
    pub picks: &'a HashMap<String, crate::picking::SlotPick>,
    pub open_picks: &'a HashSet<String>,
}

impl Decided<'_> {
    /// Whether the copy `hash` is turned away for the slot of the film `tmdb` (`episode` `None`)
    /// or of the episode `episode` of the show `tmdb`.
    pub(crate) fn refuses(&self, hash: &str, tmdb: u64, episode: Option<(u32, u32)>) -> bool {
        match episode {
            None => self
                .turned_away
                .refuses(hash, crate::scraper::MediaKind::Movie, tmdb, &[]),
            Some(ep) => {
                self.turned_away
                    .refuses(hash, crate::scraper::MediaKind::Series, tmdb, &[ep])
            }
        }
    }

    /// Whether `slot`'s live mark names the copy `hash`, which then holds the slot (rule 18).
    pub(crate) fn picked(&self, slot: &str, hash: &str) -> bool {
        self.picks
            .get(slot)
            .is_some_and(|mark| mark.hash.eq_ignore_ascii_case(hash))
    }

    /// Whether the copy `hash` belongs to a pick still open.
    pub(crate) fn open(&self, hash: &str) -> bool {
        self.open_picks.contains(&hash.to_ascii_lowercase())
    }
}

/// The tables behind a [`Decided`], read once for a pass.
#[derive(Debug, Clone, Default)]
pub(crate) struct DecidedTables {
    pub turned_away: crate::turned_away::TurnedAway,
    pub picks: HashMap<String, crate::picking::SlotPick>,
    pub open_picks: HashSet<String>,
}

impl DecidedTables {
    /// Read the turned-away releases, the live pick marks and the pick requests. A pick is open
    /// while its request has not failed: its copy, once in the library, is left alone until the
    /// pick job swaps it in (decision 20 of the releases plan). Any read that fails as a whole
    /// fails the call, and the caller then moves and removes nothing (decision 11).
    pub(crate) async fn read(store: &Store) -> Result<Self, crate::error::AppError> {
        let turned_away = store.try_turned_away().await?;
        let picks = store.try_live_slot_picks().await?;
        let open_picks = store
            .try_pick_requests()
            .await?
            .into_iter()
            .filter(|req| !matches!(req.state, crate::picking::PickState::Failed { .. }))
            .map(|req| req.hash.to_ascii_lowercase())
            .collect();
        Ok(DecidedTables {
            turned_away,
            picks,
            open_picks,
        })
    }

    /// The tables, borrowed for the planners.
    pub(crate) fn decided(&self) -> Decided<'_> {
        Decided {
            turned_away: &self.turned_away,
            picks: &self.picks,
            open_picks: &self.open_picks,
        }
    }
}

/// One planned slot change: `slot` moves from `from` (what it serves now) to `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotRepoint {
    pub slot: String,
    pub from: SelectionEntry,
    pub to: SelectionEntry,
}

/// PURE planner. For every `selection` slot that serves a present, `Verified` copy, find the best
/// OTHER present `Verified` copy of the same title that supplies the slot, and plan a repoint when
/// the rank of the file that copy would serve is STRICTLY higher than the rank of the file the slot
/// serves now. The copies come from `records` ([`servable_copies`]): a record only shown, one whose
/// files are unread and one whose torrent is not in `present` (the provider listing's identified
/// torrents with their files) give none. A copy supplies an episode with the largest file its
/// record places on that episode as the FIRST one the file carries ([`FileIndex`]), so a
/// multi-episode file is not a target for its later episodes (conservative: the VFS keeps such a
/// file visible while any slot selects it), and a file the torrent places on another show never
/// supplies it. It supplies a movie with the film's copy in its torrent
/// ([`TorrentRecord::film_copy`]), inside a set of several films too (rule 41), and the slot then
/// names that file, never the torrent's largest, which in a set can be another film's. Either file
/// must be one the listing shows (`vfs::emittable_video_files`). Both are ranked per served file
/// (`served_rank`): that file's own quality (rule 4, as dedup ranks it, `tasks::plan_dedup`) as
/// [`crate::release::quality_rank`] reads it (resolution, then source tier, then checked before
/// unverified; score ignored, so equal-quality copies never churn a slot), capped by the
/// resolution and source tier the file's own name tags, else its nearest directory that tags one,
/// and counted checked only for an MKV/MP4 file, so a pack whose files all carry the quality it was
/// fetched at never takes a slot with a worse file, whether the file's name or its season folder
/// shows that. A movie slot is ranked by the film's
/// copy in the slot's torrent, which the VFS serves whatever file the slot names, and an episode
/// slot by the file it names. Among several better copies the highest rank wins, then score, then
/// the smallest hash. A slot whose served copy is absent, unsettled, unowned or unread is left
/// alone (the VFS already falls back for a stale slot), and this planner creates no slot
/// ([`plan_missing_episode_slots`] does).
/// Two exceptions keep the planner from undoing the upgrade engine (`rules`): a slot serving a
/// checked copy moves onto an unchecked one only for a strictly higher resolution, and with
/// `ALLOW_RESOLUTION_DOWNGRADE` no slot moves onto a copy above `MAX_RESOLUTION`. And a copy
/// tagged only with other audio languages never takes a slot:
/// `release::wrong_audio_language` on the copy's torrent name, file name and the directories above
/// the file (a pack may tag a season's language on its folder only), under `prefs` with
/// `AUDIO_LANGUAGE` resolved against the title's recorded languages (the served record's, else any
/// owned record of the title's) — the test the upgrade engine applies before it stages a release,
/// and dedup before it counts one copy as making another redundant ([`copy_tags_wrong_audio`]).
/// Mirror copies are never probed, so a better-ranked wrong-language copy would otherwise take
/// every slot it provides. Under the default `AUDIO_LANGUAGE=original` the test is inert for a title
/// with no recorded language, as it is for acquisition; an explicit `AUDIO_LANGUAGE` applies it to
/// every title.
/// What an admin decided (`decided`) comes before rank. A slot whose live mark names the copy it
/// serves stays (rule 18 of the releases design). A copy turned away for a slot ranks below every
/// other copy of it (rule 25): it is never a candidate, and a slot it serves moves to the best
/// other copy, a worse one too, with only the ceiling and audio-language filters applied, so a
/// slot only turned-away copies can serve stays. A mark on a copy turned away for its slot holds
/// nothing. An open pick's copy is the pick job's to swap in: it is no candidate, and a slot it
/// serves stays.
/// Every repoint moves a slot strictly up in rank, or off a turned-away copy onto one that is not,
/// so repeated passes converge.
pub(crate) fn plan_selection_repoints(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    rules: RepointRules,
    prefs: &crate::config::QualityPrefs,
    decided: Decided<'_>,
) -> Vec<SlotRepoint> {
    let present_by_hash: HashMap<String, &TorrentInfo> = present
        .iter()
        .map(|t| (t.hash.to_ascii_lowercase(), *t))
        .collect();
    let by_title = servable_copies(records, &present_by_hash);
    let copies = crate::torrents::copies(records);
    let title_langs = title_language_requests(&copies);

    let mut out = Vec::new();
    for (slot, entry) in selection {
        let Some(SlotKey {
            is_movie,
            tmdb,
            episode,
        }) = parse_slot(slot)
        else {
            continue;
        };
        let Some(group) = by_title.get(&(is_movie, tmdb)) else {
            continue;
        };
        let current = entry.hash.to_ascii_lowercase();
        let Some(cur) = group.iter().find(|c| c.hash == current) else {
            continue; // absent, unsettled, unowned or unread: not this pass's business
        };
        // A title held once has nothing to move to (skip the lookups below).
        if group.iter().all(|c| c.hash == current) {
            continue;
        }
        // An open pick's copy is the pick job's to swap in (decision 20 of the releases plan).
        if decided.open(&current) {
            continue;
        }
        // A copy turned away for the slot ranks below every other copy of it (rule 25 of the
        // releases design), so any other copy takes the slot. Otherwise a live mark on the slot
        // keeps it where it is (rule 18): a pick that was turned away after it was made no longer
        // holds its slot.
        let cur_refused = decided.refuses(&current, tmdb, episode);
        if !cur_refused && decided.picked(slot, &current) {
            continue;
        }
        // What the slot serves: a film's copy in the slot's torrent, which the VFS serves whatever
        // file the slot names, or the episode file the slot names, each at its own quality (rule
        // 4). A slot naming a file the record does not place on the show reads the copy's.
        let (served, served_quality) = if is_movie {
            match cur.record.film_copy(tmdb) {
                Some(copy) => (copy.path.as_str(), copy.quality.as_ref()),
                None => continue,
            }
        } else {
            (
                entry.file_path.as_str(),
                episode_slot_quality(cur.record, tmdb, &entry.file_path),
            )
        };
        let cur_rank = served_rank(served_quality, served);
        // The title's audio requirement, resolved as acquisition resolves it: from the served
        // copy's languages, else from any copy of the title that has them.
        let audio = title_audio_prefs(
            prefs,
            &cur.copy.request,
            title_langs.get(&(is_movie, tmdb)).copied(),
        );
        // Never undo what the upgrade engine adopts. Its unverified rule swaps an unchecked copy for
        // a checked one of a possibly LOWER tier at the same resolution, so a checked slot moves onto
        // an unchecked copy only for a strictly higher resolution. With downgrades allowed it moves
        // slots off copies above the ceiling, so no slot moves onto one.
        // A slot served by a copy turned away for it outranks no other copy.
        let allowed = |rank: crate::release::QualityRank| {
            (cur_refused || unchecked_may_displace(rank, cur_rank))
                && !(rules.allow_resolution_downgrade && rank.resolution > rules.max_resolution)
        };
        let best = group
            .iter()
            .filter(|c| {
                c.hash != current
                    && !decided.open(&c.hash)
                    && !decided.refuses(&c.hash, tmdb, episode)
            })
            .filter_map(|c| c.files().file_for(episode).map(|file| (c, file)))
            // The quality-rank test is exact and cheap, so it runs before the parse:
            // `served_rank` only ever lowers a quality's axes, so a file whose own quality does not
            // outrank the served file can't serve better.
            .filter(|(_, file)| {
                cur_refused || crate::release::quality_rank(file.quality.as_ref()) > cur_rank
            })
            .map(|(c, file)| (c, served_rank(file.quality.as_ref(), &file.path), file))
            .filter(|(c, rank, file)| {
                (cur_refused || *rank > cur_rank)
                    && allowed(*rank)
                    && !copy_tags_wrong_audio(c.torrent, &file.path, &audio)
            })
            .max_by(|(a, rank_a, _), (b, rank_b, _)| {
                // Highest rank, then score; on a full tie the SMALLER hash wins.
                (rank_a, a.score())
                    .cmp(&(rank_b, b.score()))
                    .then_with(|| b.hash.cmp(&a.hash))
            });
        if let Some((c, _, file)) = best {
            out.push(SlotRepoint {
                slot: slot.clone(),
                from: entry.clone(),
                to: SelectionEntry {
                    hash: c.hash.clone(),
                    file_path: file.path.clone(),
                },
            });
        }
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    out
}

/// A title's copy that can serve a slot ([`servable_copies`]).
struct ServableCopy<'a> {
    /// Its torrent's hash, lowercased.
    hash: String,
    /// The title, as `(is_movie, tmdb_id)`.
    title: (bool, u64),
    /// The copy as [`TorrentRecord::copy_of`] gives it: the title's request, the status and the
    /// copy's quality.
    copy: TitleCopy,
    record: &'a TorrentRecord,
    /// Its torrent in the listing.
    torrent: &'a TorrentInfo,
    /// Its files that can serve the title's slots, indexed on the first lookup.
    files: OnceCell<FileIndex<'a>>,
}

impl<'a> ServableCopy<'a> {
    /// The files it can serve the title's slots with ([`FileIndex`]).
    fn files(&self) -> &FileIndex<'a> {
        self.files
            .get_or_init(|| FileIndex::of(self.record, self.torrent, self.title))
    }

    /// Its quality's score, the lowest when it has no quality.
    fn score(&self) -> i64 {
        self.copy.quality.as_ref().map_or(i64::MIN, |q| q.score)
    }
}

/// Per title (`(is_movie, tmdb_id)`), the copies of it that can serve a slot, in the order of
/// `records`: the copies a record gives ([`TorrentRecord::copy_of`]) when it is settled
/// (`Verified`), its files are read and its torrent is in the listing (`present_by_hash`, by
/// lowercased hash). A record that is only shown gives no copy, since it counts for nothing (rule
/// 7), and nor does a record whose files are unread, since it has no file a slot could name.
fn servable_copies<'a>(
    records: &'a [(String, TorrentRecord)],
    present_by_hash: &HashMap<String, &'a TorrentInfo>,
) -> HashMap<(bool, u64), Vec<ServableCopy<'a>>> {
    let mut by_title: HashMap<(bool, u64), Vec<ServableCopy<'a>>> = HashMap::new();
    for (hash, record) in records {
        let hash = hash.to_ascii_lowercase();
        let Some(&torrent) = present_by_hash.get(&hash) else {
            continue;
        };
        if record.status != OwnedStatus::Verified || !record.files_read() {
            continue;
        }
        for held in &record.titles {
            let Some(copy) = record.copy_of(held.kind, held.tmdb_id) else {
                continue; // a record that does not count
            };
            let title = (held.kind == crate::scraper::MediaKind::Movie, held.tmdb_id);
            by_title.entry(title).or_default().push(ServableCopy {
                hash: hash.clone(),
                title,
                copy,
                record,
                torrent,
                files: OnceCell::new(),
            });
        }
    }
    by_title
}

/// One planned new slot: `slot` holds no entry and will serve `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotCreation {
    pub slot: String,
    pub to: SelectionEntry,
}

/// A copy that supplies an episode, with the file it would serve.
type Supplier<'s, 'a> = (&'s ServableCopy<'a>, &'a FileRecord);

/// PURE planner for the show episodes no `selection` slot covers. The VFS lists every distinct file
/// name of such an episode, so when two or more present, `Verified` copies supply it (each with a
/// file its record places on that episode as the FIRST one the file carries, which the listing
/// shows, as [`plan_selection_repoints`] reads a candidate) the episode shows once per copy. Only a
/// file placed on the show's own episode counts, so in a torrent that holds two shows the other
/// show's file with the same episode code supplies nothing. Plan a slot on the copy that serves it
/// best, ranked and filtered as [`plan_selection_repoints`] ranks candidates: [`served_rank`] of
/// the file it would serve, then score, then the smallest hash;
/// never a copy tagged only with other audio languages ([`copy_tags_wrong_audio`]), nor, with
/// `ALLOW_RESOLUTION_DOWNGRADE` on, one above `MAX_RESOLUTION`. When only one supplier qualifies it
/// still gets the slot, which hides the other copy's file. A slot that exists, even one serving an
/// absent copy (the VFS falls back for it), is not this planner's business, and nor are movies: the
/// VFS shows one copy of a film without a slot. Slots otherwise come only from `observe` and the
/// upgrade engine, so an episode whose engine copy came back without its records (deleted, re-added
/// by hand and adopted by the account mirror) stayed listed twice for good. No slot is made on a
/// copy turned away for the episode, or on an open pick's copy (`decided`), and a chosen
/// multi-episode file takes no later episode it is turned away for.
pub(crate) fn plan_missing_episode_slots(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    rules: RepointRules,
    prefs: &crate::config::QualityPrefs,
    decided: Decided<'_>,
) -> Vec<SlotCreation> {
    use std::collections::BTreeMap;

    let present_by_hash: HashMap<String, &TorrentInfo> = present
        .iter()
        .map(|t| (t.hash.to_ascii_lowercase(), *t))
        .collect();
    let slotted: HashSet<&str> = selection.iter().map(|(slot, _)| slot.as_str()).collect();
    let by_title = servable_copies(records, &present_by_hash);
    let all_copies = crate::torrents::copies(records);
    let title_langs = title_language_requests(&all_copies);
    let mut out = Vec::new();
    for (&(is_movie, tmdb), copies) in &by_title {
        if is_movie || copies.len() < 2 {
            continue;
        }
        // Skip the file lookups below once every episode the copies supply has a slot.
        let unslotted = copies.iter().any(|c| {
            c.copy
                .provides
                .iter()
                .any(|&(s, e)| !slotted.contains(crate::store::episode_slot(tmdb, s, e).as_str()))
        });
        if !unslotted {
            continue;
        }
        let audio = title_audio_prefs(
            prefs,
            &copies[0].copy.request,
            title_langs.get(&(false, tmdb)).copied(),
        );
        // Every episode the copies supply, with the file each copy would serve for it.
        let mut suppliers: BTreeMap<(u32, u32), Vec<Supplier>> = BTreeMap::new();
        for c in copies {
            for (&episode, &file) in &c.files().by_episode {
                suppliers.entry(episode).or_default().push((c, file));
            }
        }
        // Planned slots per episode; a chosen multi-episode file's later episodes join them below.
        let mut planned: BTreeMap<(u32, u32), SelectionEntry> = BTreeMap::new();
        let mut later: Vec<((u32, u32), SelectionEntry)> = Vec::new();
        for ((season, episode), candidates) in suppliers {
            if candidates.len() < 2 {
                continue;
            }
            let slot = crate::store::episode_slot(tmdb, season, episode);
            if slotted.contains(slot.as_str()) {
                continue;
            }
            // No slot is made on a copy turned away for the episode, or on an open pick's copy,
            // which the pick job swaps in.
            let refused = |c: &ServableCopy, ep: (u32, u32)| {
                decided.open(&c.hash) || decided.refuses(&c.hash, tmdb, Some(ep))
            };
            let best = candidates
                .into_iter()
                .filter(|(c, _)| !refused(c, (season, episode)))
                .map(|(c, file)| (c, served_rank(file.quality.as_ref(), &file.path), file))
                .filter(|(c, rank, file)| {
                    !(rules.allow_resolution_downgrade && rank.resolution > rules.max_resolution)
                        && !copy_tags_wrong_audio(c.torrent, &file.path, &audio)
                })
                .max_by(|(a, rank_a, _), (b, rank_b, _)| {
                    // Highest rank, then score; on a full tie the SMALLER hash wins.
                    (rank_a, a.score())
                        .cmp(&(rank_b, b.score()))
                        .then_with(|| b.hash.cmp(&a.hash))
                });
            if let Some((c, _, file)) = best {
                let entry = SelectionEntry {
                    hash: c.hash.clone(),
                    file_path: file.path.clone(),
                };
                // The file serves every episode it is placed on, as `observe` slots it: without a
                // slot on its later episodes the VFS keeps the other copy's file for them.
                if let Placement::Episodes { episodes, .. } = &file.placement {
                    later.extend(
                        episodes
                            .iter()
                            .skip(1)
                            .filter(|&&ep| !refused(c, ep))
                            .map(|&ep| (ep, entry.clone())),
                    );
                }
                planned.insert((season, episode), entry);
            }
        }
        for (ep, entry) in later {
            planned.entry(ep).or_insert(entry);
        }
        for ((season, episode), to) in planned {
            let slot = crate::store::episode_slot(tmdb, season, episode);
            if !slotted.contains(slot.as_str()) {
                out.push(SlotCreation { slot, to });
            }
        }
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    out
}

/// Per title (`(is_movie, tmdb_id)`), the request of the first owned record (present or not) that
/// records the title's languages (an `original_language`): a mirror record lacks them until the
/// upgrade pass backfills them, so the title's other records stand in for it.
pub(crate) fn title_language_requests(
    owned: &[(String, TitleCopy)],
) -> std::collections::HashMap<(bool, u64), &crate::store::AcquireRequest> {
    let mut out = std::collections::HashMap::new();
    for (_, r) in owned {
        if r.request.original_language.is_some() {
            out.entry((
                r.request.kind == crate::scraper::MediaKind::Movie,
                r.request.tmdb_id,
            ))
            .or_insert(&r.request);
        }
    }
    out
}

/// `prefs` with `AUDIO_LANGUAGE` resolved for a title as acquisition resolves it
/// (`QualityPrefs::with_resolved_audio`): from `request`'s recorded languages when it has an
/// original language, else from `fallback`'s (another record of the title,
/// [`title_language_requests`]). With neither, the default `AUDIO_LANGUAGE=original` stays
/// unresolved and [`copy_tags_wrong_audio`] flags nothing.
pub(crate) fn title_audio_prefs(
    prefs: &crate::config::QualityPrefs,
    request: &crate::store::AcquireRequest,
    fallback: Option<&crate::store::AcquireRequest>,
) -> crate::config::QualityPrefs {
    let languages = if request.original_language.is_some() {
        request
    } else {
        fallback.unwrap_or(request)
    };
    prefs.with_resolved_audio(
        languages.original_language.as_deref(),
        languages.spoken_languages.as_deref().unwrap_or_default(),
    )
}

/// Whether the file `file_path` of the present copy `torrent` is tagged only with audio languages
/// other than the title's: [`crate::release::wrong_audio_language`] under `audio` (the prefs
/// resolved for the title, [`title_audio_prefs`]) on the copy's torrent name, the file name and
/// every directory above it, one per line so no tag runs across a `/` (a pack may tag a season's
/// language on its folder only). Mirror copies are never probed, so the tags are all there is. The
/// selection planner never moves a slot onto such a file, and dedup never lets it make a
/// right-language copy redundant.
pub(crate) fn copy_tags_wrong_audio(
    torrent: &TorrentInfo,
    file_path: &str,
    audio: &crate::config::QualityPrefs,
) -> bool {
    if audio.audio == crate::config::AudioReq::Original {
        return false; // unresolved: `wrong_audio_language` never applies (skip the parse)
    }
    let name = if torrent.filename.is_empty() {
        &torrent.original_filename
    } else {
        &torrent.filename
    };
    let base = file_path.rsplit('/').next().unwrap_or(file_path);
    let components: Vec<&str> = file_path.split('/').filter(|c| !c.is_empty()).collect();
    let release = crate::release::parse(&crate::release::RawCandidate {
        name: name.clone(),
        description: components.join("\n"),
        info_hash: torrent.hash.to_ascii_lowercase(),
        file_idx: None,
        file_name: Some(base.to_string()),
    });
    crate::release::wrong_audio_language(&release, audio)
}

/// The files of a copy that can serve its title's slots, as the planners look them up: those its
/// record places on the title that the listing shows (`vfs::emittable_video_files`). A film's is
/// its copy ([`TorrentRecord::film_copy`]), the one file of the torrent a film's slot may name, so
/// no other file stands in while the listing does not show it. A show's are, per episode, the
/// largest file whose FIRST placed episode it is (what an episode copy serves). Of equally large
/// files the LAST in the record's order, which is the provider's, wins, as `Iterator::max_by_key`
/// picks.
struct FileIndex<'a> {
    film: Option<&'a FileRecord>,
    by_episode: HashMap<(u32, u32), &'a FileRecord>,
}

impl<'a> FileIndex<'a> {
    fn of(record: &'a TorrentRecord, torrent: &TorrentInfo, (is_movie, tmdb): (bool, u64)) -> Self {
        let shown: HashSet<&str> = crate::vfs::emittable_video_files(torrent)
            .into_iter()
            .map(|f| f.path.as_str())
            .collect();
        let mut index = FileIndex {
            film: None,
            by_episode: HashMap::new(),
        };
        if is_movie {
            index.film = record
                .film_copy(tmdb)
                .filter(|f| shown.contains(f.path.as_str()));
            return index;
        }
        for (season, episode, f) in record.episode_files(tmdb) {
            let first = match &f.placement {
                Placement::Episodes { episodes, .. } => {
                    episodes.first() == Some(&(season, episode))
                }
                Placement::Film { .. } | Placement::Nothing { .. } => false,
            };
            if !first || !shown.contains(f.path.as_str()) {
                continue;
            }
            let best = index.by_episode.entry((season, episode)).or_insert(f);
            if f.bytes >= best.bytes {
                *best = f;
            }
        }
        index
    }

    /// The file this copy serves for a slot: `episode`'s, or for a film (`None`) its copy.
    fn file_for(&self, episode: Option<(u32, u32)>) -> Option<&'a FileRecord> {
        match episode {
            None => self.film,
            Some(ep) => self.by_episode.get(&ep).copied(),
        }
    }
}

/// The [`QualityRank`](crate::release::QualityRank) of the file a copy serves for a slot: the
/// [`crate::release::quality_rank`] of the file's quality (`record`), lowered on each axis to what
/// the file's name, or failing that its folders, show. A file's quality can be its whole release's:
/// every file of a pack DMM fetched carries the quality the release was fetched at, so a
/// mixed-quality pack — a "complete series" with 1080p BluRay MKVs and a 480p DVDRip `.avi` — would
/// otherwise serve every episode at its best file's rank. A resolution or source tier the file name
/// tags caps the record's. An axis the file name leaves untagged is taken from the nearest
/// directory that tags it: a repackaged pack often tags only its season folders
/// (`Pack.1080p.BluRay/Season 5 [480p DVDRip]/Show - S05E01.avi`). When no directory tags it
/// either, the record's stands, so an engine release with untagged episode files keeps its scraped
/// quality. A standard-definition source tag ([`sd_hints`]: DVD, a DVD remux included, PDTV, SDTV,
/// DSR, TVRip and VHSRip, plus HDTV and the XviD/DivX codecs, which scene naming leaves untagged
/// only on an SD release) stands for at most 576p unless the same name tags a resolution, so a
/// scene `show.s05e01.dvdrip.xvid-grp.avi` or `show.s01e01.hdtv.xvid-lol.avi` doesn't serve at its
/// pack record's 1080p BluRay. A DVD, PDTV, SDTV, DSR, TVRip or VHSRip tag also stands for the
/// lowest source tier (`release::parse` reads most of them as no source); HDTV keeps its tier, and
/// XviD/DivX tag none. A directory's cam word is not read as a cam source, since in a
/// folder it is far likelier a title word (`Body Cam/Season 1/`). The file counts as checked only
/// when the record is and the file is MKV/MP4 (the containers the probe reads). Applied alike to
/// the served copy and to every candidate, so a repoint still strictly raises the slot's rank and
/// repeated passes converge. It never exceeds the record's rank on any axis, so never
/// lexicographically either.
pub(crate) fn served_rank(
    record: Option<&crate::release::QualitySummary>,
    file_path: &str,
) -> crate::release::QualityRank {
    use crate::release::{quality_rank, QualityRank, Source};
    let rank = quality_rank(record);
    let tags = |name: &str, file_name: Option<&str>| {
        crate::release::parse(&crate::release::RawCandidate {
            name: name.to_string(),
            description: String::new(),
            info_hash: String::new(),
            file_idx: None,
            file_name: file_name.map(str::to_string),
        })
    };
    // What one path component tags: its resolution and its source tier, `None` for an axis it
    // leaves untagged. An SD source tag stands for an SD resolution, and some for the lowest tier.
    let component = |name: &str, is_file: bool| {
        let info = tags(name, is_file.then_some(name));
        let sd = sd_hints(name);
        let resolution = info
            .resolution
            .or(sd.resolution.then_some(DVD_MAX_RESOLUTION));
        let tier = match info.source {
            _ if sd.lowest_tier => Some(0),
            Source::Other => None,
            // A directory's cam word is a title word, and so is its bare `web` word when nothing
            // else in its name is a release tag (`Web of Lies/`).
            Source::Cam if !is_file => None,
            Source::Web if !is_file && crate::release::web_source_is_a_title_word(name) => None,
            source => Some(source.tier_score()),
        };
        (info, resolution, tier)
    };
    let mut components = file_path.rsplit('/');
    let base = components.next().unwrap_or(file_path);
    let (file, mut resolution, mut tier) = component(base, true);
    for dir in components.filter(|c| !c.is_empty()) {
        if resolution.is_some() && tier.is_some() {
            break;
        }
        let (_, dir_resolution, dir_tier) = component(dir, false);
        resolution = resolution.or(dir_resolution);
        tier = tier.or(dir_tier);
    }
    QualityRank {
        resolution: resolution.map_or(rank.resolution, |r| r.min(rank.resolution)),
        source_tier: tier.map_or(rank.source_tier, |t| t.min(rank.source_tier)),
        checked: rank.checked && file.container.is_verifiable(),
    }
}

/// The highest resolution a DVD holds (PAL; NTSC is 480), and the cap [`served_rank`] puts on any
/// standard-definition source that tags no resolution.
const DVD_MAX_RESOLUTION: u16 = 576;

/// What one path component's name says about a standard-definition source ([`sd_hints`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SdHints {
    /// It names a source that is standard definition when no resolution is tagged: by scene
    /// convention an `HDTV` or `XviD`/`DivX` release with no resolution tag is SD, and a DVD, PDTV,
    /// SDTV, DSR, TVRip or VHSRip one is SD whatever it says.
    resolution: bool,
    /// It names a source that is never better than the lowest tier (0): DVD (`DVDRip`, `DVD-Rip`,
    /// `DVD`, `DVDR`, `DVD5`, `DVD9`, a DVD remux), PDTV, SDTV, DSR/DSRip, TVRip, VHSRip.
    /// `release::parse` reads most of these as no source at all.
    lowest_tier: bool,
}

/// The standard-definition hints of `name` ([`SdHints`]), read from its alphanumeric tokens, so a
/// tag counts only as a whole token (`MyDVDCollection` tags nothing) and two-token spellings
/// (`DVD-Rip`, `TV-Rip`) read like the glued ones. A DVD or TVRip token right after an `HD` token
/// is HD DVD (`HD-DVD`, `HD.DVD`, `HD-DVDRip`), high definition and no hint; a glued `HDDVD` is no
/// DVD token either.
fn sd_hints(name: &str) -> SdHints {
    let lower = name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let mut hints = SdHints::default();
    for (i, &token) in tokens.iter().enumerate() {
        let after_hd = i > 0 && tokens[i - 1] == "hd";
        let next = tokens.get(i + 1).copied();
        let lowest = match token {
            "dvd" | "dvdrip" | "dvdr" | "dvd5" | "dvd9" | "dvdremux" | "tvrip" => !after_hd,
            "tv" | "vhs" => next == Some("rip") && !after_hd,
            "pdtv" | "sdtv" | "dsr" | "dsrip" | "vhsrip" => true,
            _ => false,
        };
        hints.lowest_tier |= lowest;
        hints.resolution |= lowest || matches!(token, "hdtv" | "hdtvrip" | "xvid" | "divx");
    }
    hints
}

/// Whether a copy of rank `new` may take a slot from one of rank `cur` as far as checking goes: a
/// slot serving a checked copy moves onto an unchecked one only for a strictly higher resolution
/// (the upgrade engine's unverified rule swaps an unchecked copy for a checked one of a possibly
/// lower tier at the same resolution, which must not be undone).
fn unchecked_may_displace(
    new: crate::release::QualityRank,
    cur: crate::release::QualityRank,
) -> bool {
    new.checked || !cur.checked || new.resolution > cur.resolution
}

/// Whether a copy may take an episode slot from the copy serving it, each given as a quality and
/// the file it would serve: the [`served_rank`] of its file is higher (subject to
/// [`unchecked_may_displace`]), or equal with a score at least as high. `observe`'s gate for a newly
/// verified pack meeting a slot another owned release serves. [`plan_selection_repoints`] moves a
/// slot only on a STRICTLY higher served rank under the same rules, so it never moves a slot back
/// from what this gate chose.
pub(crate) fn takes_slot_from(
    new: (Option<&crate::release::QualitySummary>, &str),
    cur: (Option<&crate::release::QualitySummary>, &str),
) -> bool {
    let new_rank = served_rank(new.0, new.1);
    let cur_rank = served_rank(cur.0, cur.1);
    let score = |q: Option<&crate::release::QualitySummary>| q.map(|q| q.score).unwrap_or(i64::MIN);
    unchecked_may_displace(new_rank, cur_rank)
        && (new_rank > cur_rank || (new_rank == cur_rank && score(new.0) >= score(cur.0)))
}

/// The quality an episode slot of the show `tmdb` that names the file `path` is ranked at, in
/// `record`, the record of the torrent the slot serves: that file's own quality (rule 4) when the
/// record places it on an episode of the show, else the copy's ([`TorrentRecord::quality_of`]).
/// [`plan_selection_repoints`] ranks the file a slot serves at it, and `observe`'s pack gate the
/// copy whose slot a pack would take ([`takes_slot_from`]), so the two read that side alike.
pub(crate) fn episode_slot_quality<'a>(
    record: &'a TorrentRecord,
    tmdb: u64,
    path: &str,
) -> Option<&'a crate::release::QualitySummary> {
    match record
        .episode_files(tmdb)
        .into_iter()
        .find(|(_, _, file)| file.path == path)
    {
        Some((_, _, file)) => file.quality.as_ref(),
        None => record.quality_of(crate::scraper::MediaKind::Series, tmdb),
    }
}

/// A parsed slot key ([`crate::store::movie_slot`] / [`crate::store::episode_slot`]).
pub(crate) struct SlotKey {
    pub(crate) is_movie: bool,
    pub(crate) tmdb: u64,
    /// `None` for a movie slot.
    pub(crate) episode: Option<(u32, u32)>,
}

/// Parse a slot key, or `None` for anything else.
pub(crate) fn parse_slot(slot: &str) -> Option<SlotKey> {
    let mut parts = slot.split('|');
    match (
        parts.next()?,
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        ("m", Some(id), None, None, None) => Some(SlotKey {
            is_movie: true,
            tmdb: id.parse().ok()?,
            episode: None,
        }),
        ("e", Some(id), Some(s), Some(e), None) => Some(SlotKey {
            is_movie: false,
            tmdb: id.parse().ok()?,
            episode: Some((s.parse().ok()?, e.parse().ok()?)),
        }),
        _ => None,
    }
}

/// Plan [`plan_missing_episode_slots`] and [`plan_selection_repoints`] over the current library and,
/// when the library is idle (a new or moved slot changes which file an episode shows, so it would
/// cut off a stream of that episode), apply them. Each write is a compare-and-set: a created slot
/// only while the slot is still absent ([`Store::create_selection_if_absent`]), a repoint only while
/// the slot still holds what was planned from ([`Store::repoint_selection_if`]), so a slot the
/// upgrade engine or `observe` wrote, or dedup cleared, since the plan is left alone. Torrents hidden
/// by repair are not candidates, and a wholesale-empty listing plans nothing. Nothing moves either
/// while the turned-away releases, the pick marks or the pick requests cannot be read
/// ([`DecidedTables::read`]). `current` is what the
/// scan tick shows, of which only each torrent's listing is read. Returns how many slots were
/// created or moved; the VFS shows the change on the next scan tick.
pub async fn repoint_to_better_copies(
    store: &Store,
    read_activity: &ReadActivity,
    idle_window: Duration,
    hidden_ids: &HashSet<String>,
    current: &[crate::vfs::ShownTorrent],
    rules: RepointRules,
    prefs: &crate::config::QualityPrefs,
) -> usize {
    let present: Vec<&TorrentInfo> = current
        .iter()
        .map(|shown| &shown.info)
        .filter(|info| !hidden_ids.contains(&info.id))
        .collect();
    if present.is_empty() {
        return 0;
    }
    // The tree serves no copy of a release whose corrections row does not decode, so no slot is
    // moved onto one or created on one. Without the corrections those copies cannot be told
    // apart, so nothing moves this tick.
    let corrections = match store.try_all_corrections().await {
        Ok(corrections) => corrections,
        Err(e) => {
            warn!("selection: the corrections could not be read ({e}); no slot is moved this tick");
            return 0;
        }
    };
    let present: Vec<&TorrentInfo> = present
        .into_iter()
        .filter(|info| {
            !corrections
                .unreadable
                .contains(&info.hash.to_ascii_lowercase())
        })
        .collect();
    if present.is_empty() {
        return 0;
    }
    // What an admin decided: a picked slot stays (rule 18), a turned-away copy takes no slot and
    // gives its slots up to any other copy (rules 25 and 29), and an open pick's copy is left to
    // the pick job. Without them nothing moves this tick (decision 11 of the releases plan).
    let decided = match DecidedTables::read(store).await {
        Ok(decided) => decided,
        Err(e) => {
            warn!("selection: the turned-away releases or the picks could not be read ({e}); no slot is moved this tick");
            return 0;
        }
    };
    let records = store.all_torrents().await;
    let selection = store.all_selection().await;
    let creations = plan_missing_episode_slots(
        &records,
        &selection,
        &present,
        rules,
        prefs,
        decided.decided(),
    );
    let plan = plan_selection_repoints(
        &records,
        &selection,
        &present,
        rules,
        prefs,
        decided.decided(),
    );
    if plan.is_empty() && creations.is_empty() {
        return 0;
    }
    if !read_activity.all_idle(idle_window).await {
        debug!(
            "selection: {} slot(s) could serve a better copy and {} episode(s) held by several \
             copies have none — library not idle, deferring",
            plan.len(),
            creations.len()
        );
        return 0;
    }
    let mut moved = 0usize;
    for c in &creations {
        match store
            .create_selection_if_absent(c.slot.clone(), c.to.clone())
            .await
        {
            Ok(true) => {
                moved += 1;
                info!(
                    "selection: {} now served from {} ({}) — several copies hold it and it had no slot",
                    c.slot,
                    short_hash(&c.to.hash),
                    c.to.file_path.rsplit('/').next().unwrap_or(&c.to.file_path)
                );
            }
            Ok(false) => debug!(
                "selection: {} was written since planning — left alone",
                c.slot
            ),
            Err(e) => warn!("selection: creating {} failed: {}", c.slot, e),
        }
    }
    moved + write_repoints(store, &plan, decided.decided()).await
}

/// Write each repoint of `plan`, planned under `decided`, as a compare-and-set that also gives way
/// to a live pick ([`Store::repoint_selection_unless_picked`]): a pick swapped in on the entry a
/// repoint was planned from, after `decided` was read, holds its slot (rule 18 of the releases
/// design). A pick the plan saw on that entry, which it moves off only because the copy is turned
/// away for the slot, is named as one it may replace. Returns how many slots moved.
async fn write_repoints(store: &Store, plan: &[SlotRepoint], decided: Decided<'_>) -> usize {
    let mut moved = 0usize;
    for r in plan {
        let seen = decided
            .picked(&r.slot, &r.from.hash)
            .then(|| r.from.hash.clone());
        match store
            .repoint_selection_unless_picked(r.slot.clone(), r.from.clone(), r.to.clone(), seen)
            .await
        {
            Ok(true) => {
                moved += 1;
                info!(
                    "selection: {} now served from {} ({}) instead of {} — a better copy is present",
                    r.slot,
                    short_hash(&r.to.hash),
                    r.to.file_path.rsplit('/').next().unwrap_or(&r.to.file_path),
                    short_hash(&r.from.hash)
                );
            }
            Ok(false) => debug!(
                "selection: {} changed since planning, or a pick holds it — left alone",
                r.slot
            ),
            Err(e) => warn!("selection: repointing {} failed: {}", r.slot, e),
        }
    }
    moved
}

/// What an admin decided, for the tests of the repoint and of dedup.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// Nothing an admin decided: no release turned away, no pick.
    pub(crate) fn undecided() -> Decided<'static> {
        static NONE: std::sync::LazyLock<DecidedTables> =
            std::sync::LazyLock::new(DecidedTables::default);
        NONE.decided()
    }

    /// A pick's mark naming `hash`, made by the admin "a1".
    pub(crate) fn mark(hash: &str) -> crate::picking::SlotPick {
        crate::picking::SlotPick {
            hash: hash.into(),
            passed_over: vec![],
            by: "a1".into(),
            at: 1,
            over_the_cap: false,
        }
    }

    /// The tables with `turned` turned away, the live marks `picks` (slot, hash), and the open
    /// picks `open`.
    pub(crate) fn decided(
        turned: Vec<crate::turned_away::TurnedAwayRow>,
        picks: Vec<(String, &str)>,
        open: &[&str],
    ) -> DecidedTables {
        DecidedTables {
            turned_away: crate::turned_away::fixtures::read(turned),
            picks: picks
                .into_iter()
                .map(|(slot, hash)| (slot, mark(hash)))
                .collect(),
            open_picks: open.iter().map(|h| h.to_string()).collect(),
        }
    }

    /// `hash` turned away for everything it holds.
    pub(crate) fn whole(hash: &str) -> crate::turned_away::TurnedAwayRow {
        crate::turned_away::fixtures::row(hash, crate::turned_away::Scope::Everything, vec![], 1)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{decided, mark, undecided, whole};
    use super::*;
    use crate::rd_client::TorrentFile;
    use crate::release::QualitySummary;
    use crate::scraper::MediaKind;
    use crate::store::{episode_slot, movie_slot, AcquireRequest};
    use crate::torrents::fixtures::{added_directly, episode_file, film, film_file, show};
    use crate::torrents::{FileRecord, Files, HeldTitle, Origin, Placement, TitleRef};
    use crate::vfs::{MediaMetadata, MediaType};

    /// The default rules: `ALLOW_RESOLUTION_DOWNGRADE` off, so the ceiling plays no part.
    const OFF: RepointRules = RepointRules {
        max_resolution: 1080,
        allow_resolution_downgrade: false,
    };

    /// The default acquisition prefs: `AUDIO_LANGUAGE=original`, resolved per title.
    fn prefs() -> crate::config::QualityPrefs {
        crate::config::QualityPrefs {
            max_resolution: crate::config::MaxResolution::P1080,
            audio: crate::config::AudioReq::Original,
            subtitle: crate::config::SubReq::None,
            prefer_hevc: true,
            prefer_hdr: false,
        }
    }

    fn q(resolution: u16, source_tier: i64, score: i64) -> Option<QualitySummary> {
        Some(QualitySummary {
            cached: true,
            source_tier,
            resolution,
            score,
            unverified: false,
        })
    }

    fn rec(
        kind: MediaKind,
        tmdb: u64,
        provides: Vec<(u32, u32)>,
        quality: Option<QualitySummary>,
    ) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: tmdb,
                kind,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: "T".into(),
                    year: None,
                    media_type: if kind == MediaKind::Movie {
                        MediaType::Movie
                    } else {
                        MediaType::Show
                    },
                    external_id: Some(format!("tmdb:{tmdb}")),
                },
            },
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides,
            quality,
        }
    }

    fn info(hash: &str, files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            hash: hash.into(),
            status: "downloaded".into(),
            files: files
                .iter()
                .enumerate()
                .map(|(i, (path, bytes))| TorrentFile {
                    id: i as u32,
                    path: (*path).into(),
                    bytes: *bytes,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn sel(hash: &str, path: &str) -> SelectionEntry {
        SelectionEntry {
            hash: hash.into(),
            file_path: path.into(),
        }
    }

    fn eps(season: u32, n: u32) -> Vec<(u32, u32)> {
        (1..=n).map(|e| (season, e)).collect()
    }

    /// The record of a torrent that holds the one title `rec` names, with `rec`'s status, its files
    /// placed from the listing `info` as version 9 read them (`schema_v10::place_by_v9_reading`:
    /// each copy has `rec`'s quality), or unread when the listing does not show it.
    fn placed(rec: &TitleCopy, info: Option<&TorrentInfo>) -> TorrentRecord {
        let record = TorrentRecord::single_title(rec);
        match info {
            Some(info) => TorrentRecord {
                files: Files::Read(crate::schema_v10::place_by_v9_reading(
                    info,
                    &record.titles[0],
                    rec.quality.as_ref(),
                )),
                ..record
            },
            None => record,
        }
    }

    /// `owned` as records, each placed from the torrent of its hash in `listing` ([`placed`]).
    fn records(
        owned: &[(String, TitleCopy)],
        listing: &[&TorrentInfo],
    ) -> Vec<(String, TorrentRecord)> {
        owned
            .iter()
            .map(|(hash, rec)| {
                let info = listing.iter().find(|t| t.hash == *hash).copied();
                (hash.clone(), placed(rec, info))
            })
            .collect()
    }

    /// [`plan_selection_repoints`] over `owned` with its files placed from `present` ([`records`]).
    fn repoints(
        owned: &[(String, TitleCopy)],
        selection: &[(String, SelectionEntry)],
        present: &[&TorrentInfo],
        rules: RepointRules,
        prefs: &crate::config::QualityPrefs,
    ) -> Vec<SlotRepoint> {
        plan_selection_repoints(
            &records(owned, present),
            selection,
            present,
            rules,
            prefs,
            undecided(),
        )
    }

    /// [`plan_missing_episode_slots`] over `owned` with its files placed from `present`
    /// ([`records`]).
    fn creations(
        owned: &[(String, TitleCopy)],
        selection: &[(String, SelectionEntry)],
        present: &[&TorrentInfo],
        rules: RepointRules,
        prefs: &crate::config::QualityPrefs,
    ) -> Vec<SlotCreation> {
        plan_missing_episode_slots(
            &records(owned, present),
            selection,
            present,
            rules,
            prefs,
            undecided(),
        )
    }

    /// A settled torrent added directly whose files are read and placed, with its listing.
    fn read_torrent(
        hash: &str,
        titles: Vec<HeldTitle>,
        files: Vec<FileRecord>,
    ) -> ((String, TorrentRecord), TorrentInfo) {
        let listing: Vec<(&str, u64)> = files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
        let torrent = info(hash, &listing);
        ((hash.to_string(), added_directly(titles, files)), torrent)
    }

    /// `file` with the quality `quality`.
    fn rated(file: FileRecord, quality: Option<QualitySummary>) -> FileRecord {
        FileRecord { quality, ..file }
    }

    /// The planner's cheap pre-filter (a candidate file whose quality's rank doesn't beat the
    /// served file's is skipped before its path is parsed) is exact only because a file's served
    /// rank never exceeds the rank of the quality it is given.
    #[test]
    fn served_rank_never_exceeds_the_record_rank() {
        let unverified = Some(QualitySummary {
            unverified: true,
            ..q(1080, 6_000, 5).unwrap()
        });
        let qualities = [
            None,
            q(1080, 6_000, 5),
            q(720, 0, 5),
            q(0, 8_000, 5),
            q(2160, 8_000, 5), // over a 1080p ceiling
            unverified,
        ];
        let files = [
            "Show.S01E01.2160p.REMUX.mkv",
            "Show.S01E01.480p.DVDRip.XviD.avi",
            "Show.S01E01.mkv",
            "Show.S01E01.avi",
            "Movie.2020.1080p.WEB-DL.mp4",
            "Pack.2160p.REMUX/Season 1 [480p DVDRip]/Show - S01E01.avi",
            "/Pack/Season 2 [2160p BluRay]/Show - S02E01.mkv",
            SCENE_DVDRIP_S05E01,
            SCENE_HDTV_S05E01,
            SCENE_PDTV_S05E01,
            "Show.S01E01.DVD.REMUX.mkv",
            "Pack/Season 3 [DVD9]/Show - S03E01.mkv",
        ];
        for quality in &qualities {
            for file in files {
                let served = served_rank(quality.as_ref(), file);
                let record = crate::release::quality_rank(quality.as_ref());
                assert!(
                    served <= record,
                    "{quality:?} {file}: {served:?} > {record:?}"
                );
            }
        }
    }

    /// `observe`'s pack gate ranks like the planner: a higher-scoring pack of a lower source tier
    /// (the HEVC bonus outweighs a tier step) or an unchecked one never takes a better single's
    /// slot, so the planner never has to move the slot back.
    #[test]
    fn takes_slot_from_ranks_by_quality_before_score() {
        let single = q(1080, 8_000, 1_000_000); // a REMUX x264 single
        let bluray_hevc_pack = q(1080, 6_000, 1_100_000);
        assert!(!takes_slot_from(
            (
                bluray_hevc_pack.as_ref(),
                "P/Show.S01E01.1080p.BluRay.x265.mkv"
            ),
            (single.as_ref(), "Show.S01E01.1080p.REMUX.mkv"),
        ));
        let unchecked_pack = Some(QualitySummary {
            unverified: true,
            ..q(1080, 8_000, 2_000_000).unwrap()
        });
        assert!(!takes_slot_from(
            (unchecked_pack.as_ref(), "P/Show.S01E01.mkv"),
            (single.as_ref(), "Show.S01E01.mkv"),
        ));
        // A higher rank takes it; at equal rank the score decides (ties go to the newcomer).
        assert!(takes_slot_from(
            (q(2160, 3_000, 1).as_ref(), "P/Show.S01E01.mkv"),
            (single.as_ref(), "Show.S01E01.mkv"),
        ));
        assert!(takes_slot_from(
            (q(1080, 8_000, 1_000_000).as_ref(), "P/Show.S01E01.mkv"),
            (single.as_ref(), "Show.S01E01.mkv"),
        ));
        assert!(!takes_slot_from(
            (q(1080, 8_000, 999_999).as_ref(), "P/Show.S01E01.mkv"),
            (single.as_ref(), "Show.S01E01.mkv"),
        ));
        // The file the pack would serve counts, not its best one.
        assert!(!takes_slot_from(
            (
                q(1080, 8_000, 2_000_000).as_ref(),
                "P/Show.S01E01.480p.DVDRip.XviD.avi"
            ),
            (single.as_ref(), "Show.S01E01.mkv"),
        ));
    }

    /// The motivating case: every slot serves the S01–S02 BluRay pack, and a REMUX copy of S01
    /// (a pre-existing / re-added copy, so it has no slots) is present. S01's slots move to the REMUX
    /// files; S02 (which only the pack has) stays.
    #[test]
    fn a_better_present_copy_takes_over_the_slots_it_supplies() {
        let mut pack_eps = eps(1, 2);
        pack_eps.extend(eps(2, 1));
        let owned = vec![
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, pack_eps, q(1080, 6_000, 1_100_000)),
            ),
            (
                "remux".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(1080, 8_000, 1_090_000)),
            ),
        ];
        let pack = info(
            "pack",
            &[
                ("P/Show.S01E01.1080p.BluRay.mkv", 2),
                ("P/Show.S01E02.1080p.BluRay.mkv", 2),
                ("P/Show.S02E01.1080p.BluRay.mkv", 2),
            ],
        );
        let remux = info(
            "remux",
            &[
                ("R/Show.S01E01.1080p.REMUX.mkv", 9),
                ("R/Show.S01E02.1080p.REMUX.mkv", 9),
                ("R/sample.txt", 1),
            ],
        );
        let selection = vec![
            (
                episode_slot(7, 1, 1),
                sel("pack", "P/Show.S01E01.1080p.BluRay.mkv"),
            ),
            (
                episode_slot(7, 1, 2),
                sel("pack", "P/Show.S01E02.1080p.BluRay.mkv"),
            ),
            (
                episode_slot(7, 2, 1),
                sel("pack", "P/Show.S02E01.1080p.BluRay.mkv"),
            ),
        ];
        let plan = repoints(&owned, &selection, &[&pack, &remux], OFF, &prefs());
        assert_eq!(
            plan,
            vec![
                SlotRepoint {
                    slot: episode_slot(7, 1, 1),
                    from: sel("pack", "P/Show.S01E01.1080p.BluRay.mkv"),
                    to: sel("remux", "R/Show.S01E01.1080p.REMUX.mkv"),
                },
                SlotRepoint {
                    slot: episode_slot(7, 1, 2),
                    from: sel("pack", "P/Show.S01E02.1080p.BluRay.mkv"),
                    to: sel("remux", "R/Show.S01E02.1080p.REMUX.mkv"),
                },
            ]
        );
        // Re-planning after the repoint changes nothing (converges).
        let after: Vec<_> = selection
            .iter()
            .map(|(slot, e)| {
                plan.iter()
                    .find(|r| &r.slot == slot)
                    .map(|r| (slot.clone(), r.to.clone()))
                    .unwrap_or_else(|| (slot.clone(), e.clone()))
            })
            .collect();
        assert!(repoints(&owned, &after, &[&pack, &remux], OFF, &prefs()).is_empty());
    }

    /// Only a STRICTLY better rank moves a slot: an equal-quality copy (even one with a higher
    /// score) and a worse one leave it alone.
    #[test]
    fn equal_or_worse_copies_never_move_a_slot() {
        for other in [
            q(1080, 6_000, 9_999_999), // same rank, higher score
            q(720, 8_000, 9_999_999),  // lower resolution
            q(1080, 0, 9_999_999),     // same resolution, untagged source
            None,                      // no recorded quality
        ] {
            let owned = vec![
                (
                    "cur".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 1)),
                ),
                (
                    "other".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 1), other.clone()),
                ),
            ];
            let cur = info("cur", &[("Show.S01E01.mkv", 1)]);
            let alt = info("other", &[("Show.S01E01.other.mkv", 9)]);
            let selection = vec![(episode_slot(7, 1, 1), sel("cur", "Show.S01E01.mkv"))];
            assert!(
                repoints(&owned, &selection, &[&cur, &alt], OFF, &prefs()).is_empty(),
                "{other:?} must not take the slot"
            );
        }
    }

    /// A checked copy beats an unverified one of the same resolution and tier (the rank's last axis).
    #[test]
    fn a_checked_copy_takes_a_slot_from_an_unverified_one_of_equal_quality() {
        let mut unchecked = q(1080, 3_000, 5);
        unchecked.as_mut().unwrap().unverified = true;
        let owned = vec![
            (
                "avi".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), unchecked),
            ),
            (
                "mkv".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 1)),
            ),
        ];
        let avi = info("avi", &[("Show.S01E01.avi", 1)]);
        let mkv = info("mkv", &[("Show.S01E01.mkv", 1)]);
        let selection = vec![(episode_slot(7, 1, 1), sel("avi", "Show.S01E01.avi"))];
        let plan = repoints(&owned, &selection, &[&avi, &mkv], OFF, &prefs());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].to, sel("mkv", "Show.S01E01.mkv"));
    }

    /// The best of several better copies wins: highest rank, then score, then the smallest hash.
    #[test]
    fn the_best_better_copy_wins() {
        let owned = vec![
            (
                "cur".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 1)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 9)),
            ),
            (
                "zremux".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000, 1)),
            ),
            (
                "aremux".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000, 1)),
            ),
        ];
        let infos: Vec<TorrentInfo> = ["cur", "bluray", "zremux", "aremux"]
            .iter()
            .map(|h| info(h, &[(&format!("{h}/Show.S01E01.mkv"), 1)]))
            .collect();
        let refs: Vec<&TorrentInfo> = infos.iter().collect();
        let selection = vec![(episode_slot(7, 1, 1), sel("cur", "cur/Show.S01E01.mkv"))];
        let plan = repoints(&owned, &selection, &refs, OFF, &prefs());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].to, sel("aremux", "aremux/Show.S01E01.mkv"));
    }

    /// A better copy must be settled, present, of the same title, counted, with its files read, and
    /// actually hold a file placed on the slot's episode that the listing shows; the served copy
    /// must itself be present, settled, owned and read.
    #[test]
    fn only_a_settled_present_copy_with_the_episode_file_qualifies() {
        let base = || {
            vec![
                (
                    "cur".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 2), q(720, 3_000, 1)),
                ),
                (
                    "better".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 2), q(1080, 8_000, 1)),
                ),
            ]
        };
        let cur = info("cur", &[("Show.S01E01.mkv", 1), ("Show.S01E02.mkv", 1)]);
        let better = info(
            "better",
            &[("B/Show.S01E01.mkv", 5), ("B/Show.S01E02.mkv", 5)],
        );
        let selection = vec![(episode_slot(7, 1, 1), sel("cur", "Show.S01E01.mkv"))];
        assert_eq!(
            repoints(&base(), &selection, &[&cur, &better], OFF, &prefs()).len(),
            1,
            "control: the better copy takes the slot"
        );

        let mut pending = base();
        pending[1].1.status = OwnedStatus::Pending;
        assert!(repoints(&pending, &selection, &[&cur, &better], OFF, &prefs()).is_empty());

        assert!(
            repoints(&base(), &selection, &[&cur], OFF, &prefs()).is_empty(),
            "an absent copy can't serve"
        );

        let mut other_title = base();
        other_title[1].1.request.tmdb_id = 8;
        assert!(repoints(&other_title, &selection, &[&cur, &better], OFF, &prefs()).is_empty());

        let no_file = info("better", &[("B/Show.S01E02.mkv", 5)]);
        assert!(
            repoints(&base(), &selection, &[&cur, &no_file], OFF, &prefs()).is_empty(),
            "no file is E01"
        );
        // Placed while its E01 file was listed, which the listing now shows unselected.
        let placed_from_better = records(&base(), &[&cur, &better]);
        let mut unselected = better.clone();
        unselected.files[0].selected = 0;
        assert!(
            plan_selection_repoints(
                &placed_from_better,
                &selection,
                &[&cur, &unselected],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a file the VFS wouldn't emit can't serve"
        );

        // Its E01 file is placed beside the show, on no episode.
        let mut not_placed = placed_from_better.clone();
        match &mut not_placed[1].1.files {
            Files::Read(files) => {
                files[0].placement = Placement::Nothing {
                    beside: Some(TitleRef {
                        kind: MediaKind::Series,
                        tmdb_id: 7,
                    }),
                }
            }
            Files::Unread { .. } => panic!("placed from the listing"),
        }
        assert!(
            plan_selection_repoints(
                &not_placed,
                &selection,
                &[&cur, &better],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a file of it named S01E01 is no copy of E01 unless it is placed on E01"
        );

        let mut unread = placed_from_better.clone();
        unread[1].1 = TorrentRecord::single_title(&base()[1].1);
        assert!(
            plan_selection_repoints(
                &unread,
                &selection,
                &[&cur, &better],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a copy whose files are unread has no file to name"
        );
        let mut shown_only = placed_from_better.clone();
        shown_only[1].1.shown_only = true;
        assert!(
            plan_selection_repoints(
                &shown_only,
                &selection,
                &[&cur, &better],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a record only shown counts for nothing"
        );
        let mut cur_unread = placed_from_better.clone();
        cur_unread[0].1 = TorrentRecord::single_title(&base()[0].1);
        assert!(
            plan_selection_repoints(
                &cur_unread,
                &selection,
                &[&cur, &better],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a slot serving a copy whose files are unread is left alone"
        );

        let mut cur_pending = base();
        cur_pending[0].1.status = OwnedStatus::Pending;
        assert!(
            repoints(&cur_pending, &selection, &[&cur, &better], OFF, &prefs()).is_empty(),
            "a slot serving an unsettled copy is left to observe"
        );
        assert!(
            repoints(&base(), &selection, &[&better], OFF, &prefs()).is_empty(),
            "a slot serving an absent copy is left alone (the VFS already falls back)"
        );
    }

    /// Two packs of one show hold the same three episodes and no slot covers them (as when a copy
    /// lost its record and slots, then came back as an account-mirror record): the VFS would list
    /// every distinct file name, so each episode would show twice. Each gets a slot on the copy
    /// that serves it best. An episode with a slot already, and one only one copy supplies, get none.
    #[test]
    fn an_unslotted_episode_two_copies_supply_gets_a_slot_on_the_better_copy() {
        let mut avi_eps = eps(1, 4);
        avi_eps.push((2, 1));
        let owned = vec![
            (
                "avi".to_string(),
                rec(MediaKind::Series, 7, avi_eps, q(0, 0, 1_000_022)),
            ),
            (
                "web".to_string(),
                rec(MediaKind::Series, 7, eps(1, 3), q(0, 3_000, 1_005_000)),
            ),
        ];
        let avi = info(
            "avi",
            &[
                ("A/Season 1/Show - S01E01 - One [dd].avi", 5),
                ("A/Season 1/Show - S01E02 - Two [dd].avi", 5),
                ("A/Season 1/Show - S01E03 - Three [dd].avi", 5),
                ("A/Season 1/Show - S01E04 - Four [dd].avi", 5),
                ("A/Season 2/Show - S02E01 - Five [dd].avi", 5),
            ],
        );
        let web = info(
            "web",
            &[
                ("W/Show.S01E01.One.AMZN.WEB-DL.DD+2.0.H.264.mkv", 3),
                ("W/Show.S01E02.Two.AMZN.WEB-DL.DD+2.0.H.264.mkv", 3),
                ("W/Show.S01E03.Three.AMZN.WEB-DL.DD+2.0.H.264.mkv", 3),
                ("W/RARBG.txt", 1),
            ],
        );
        let selection = vec![
            (
                episode_slot(7, 1, 4),
                sel("avi", "A/Season 1/Show - S01E04 - Four [dd].avi"),
            ),
            (
                episode_slot(7, 2, 1),
                sel("avi", "A/Season 2/Show - S02E01 - Five [dd].avi"),
            ),
        ];
        let plan = creations(&owned, &selection, &[&avi, &web], OFF, &prefs());
        let created = |e: u32, name: &str| SlotCreation {
            slot: episode_slot(7, 1, e),
            to: sel(
                "web",
                &format!("W/Show.S01E0{e}.{name}.AMZN.WEB-DL.DD+2.0.H.264.mkv"),
            ),
        };
        assert_eq!(
            plan,
            vec![created(1, "One"), created(2, "Two"), created(3, "Three")]
        );
        // With the slots in place nothing more is planned, and the repoint keeps them.
        let mut after = selection.clone();
        after.extend(plan.iter().map(|c| (c.slot.clone(), c.to.clone())));
        assert!(creations(&owned, &after, &[&avi, &web], OFF, &prefs()).is_empty());
        assert!(repoints(&owned, &after, &[&avi, &web], OFF, &prefs()).is_empty());
    }

    /// A double-episode file serves both its episodes, so the slot created for its first episode
    /// comes with one for the second, as `observe` slots every episode a file carries. Otherwise the
    /// VFS would keep the other copy's double file for the second episode.
    #[test]
    fn a_created_slot_covers_every_episode_of_a_multi_episode_file() {
        let owned = vec![
            (
                "good".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(1080, 6_000, 1)),
            ),
            (
                "poor".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(480, 3_000, 1)),
            ),
        ];
        let good = info("good", &[("G/Show.S01E01E02.1080p.BluRay.mkv", 2)]);
        let poor = info("poor", &[("P/Show.S01E01E02.480p.WEB.mkv", 9)]);
        let plan = creations(&owned, &[], &[&good, &poor], OFF, &prefs());
        let to = sel("good", "G/Show.S01E01E02.1080p.BluRay.mkv");
        assert_eq!(
            plan,
            vec![
                SlotCreation {
                    slot: episode_slot(7, 1, 1),
                    to: to.clone()
                },
                SlotCreation {
                    slot: episode_slot(7, 1, 2),
                    to
                },
            ]
        );
    }

    /// An episode's slot is made, or moved, only onto a file placed on that episode of the show. In
    /// a torrent that holds two shows, the other show's file with the same episode code is no copy
    /// of it, however large or good.
    #[test]
    fn an_episode_slot_is_made_only_for_a_file_placed_on_that_episode() {
        let seven = "Two/Seven.S01E01.1080p.BluRay.mkv";
        let eight = "Two/Eight.S01E01.2160p.REMUX.mkv";
        let web_path = "Seven.S01E01.720p.WEB.mkv";
        let (two_record, two) = read_torrent(
            "two",
            vec![show(7, "Seven", "2010"), show(8, "Eight", "2012")],
            vec![
                rated(episode_file(seven, 2_000, 7, &[(1, 1)]), q(1080, 6_000, 1)),
                rated(episode_file(eight, 9_000, 8, &[(1, 1)]), q(2160, 8_000, 1)),
            ],
        );
        let (web_record, web) = read_torrent(
            "web",
            vec![show(7, "Seven", "2010")],
            vec![rated(
                episode_file(web_path, 3_000, 7, &[(1, 1)]),
                q(720, 3_000, 1),
            )],
        );
        let records = vec![two_record, web_record];
        assert_eq!(
            plan_missing_episode_slots(&records, &[], &[&two, &web], OFF, &prefs(), undecided()),
            vec![SlotCreation {
                slot: episode_slot(7, 1, 1),
                to: sel("two", seven),
            }],
            "show 8 has one copy and gets no slot"
        );
        let on_web = vec![(episode_slot(7, 1, 1), sel("web", web_path))];
        assert_eq!(
            plan_selection_repoints(&records, &on_web, &[&two, &web], OFF, &prefs(), undecided()),
            vec![SlotRepoint {
                slot: episode_slot(7, 1, 1),
                from: sel("web", web_path),
                to: sel("two", seven),
            }]
        );
    }

    /// A file whose name carries no episode code is a copy of the episode its record places it on
    /// (rule 12), so it supplies a new slot and takes one by rank like a coded file. Version 9 read
    /// episodes from file names alone, and such a file took no slot from these planners.
    #[test]
    fn a_code_less_file_placed_on_an_episode_supplies_and_takes_its_slot() {
        let pilot = "Pack/Season 01/E01 - Pilot.1080p.BluRay.mkv";
        let web_path = "Show.S01E01.720p.WEB.mkv";
        let (pack_record, pack) = read_torrent(
            "pack",
            vec![show(7, "Seven", "2010")],
            vec![
                rated(episode_file(pilot, 2_000, 7, &[(1, 1)]), q(1080, 6_000, 1)),
                rated(
                    episode_file(
                        "Pack/Season 01/E02 - Two.1080p.BluRay.mkv",
                        2_000,
                        7,
                        &[(1, 2)],
                    ),
                    q(1080, 6_000, 1),
                ),
            ],
        );
        assert!(crate::vfs::parse_se_all("E01 - Pilot.1080p.BluRay.mkv").is_empty());
        let (web_record, web) = read_torrent(
            "web",
            vec![show(7, "Seven", "2010")],
            vec![rated(
                episode_file(web_path, 3_000, 7, &[(1, 1)]),
                q(720, 3_000, 1),
            )],
        );
        let records = vec![pack_record, web_record];
        assert_eq!(
            plan_missing_episode_slots(&records, &[], &[&pack, &web], OFF, &prefs(), undecided()),
            vec![SlotCreation {
                slot: episode_slot(7, 1, 1),
                to: sel("pack", pilot),
            }],
            "E02 has one copy and gets no slot"
        );
        let on_web = vec![(episode_slot(7, 1, 1), sel("web", web_path))];
        assert_eq!(
            plan_selection_repoints(
                &records,
                &on_web,
                &[&pack, &web],
                OFF,
                &prefs(),
                undecided()
            ),
            vec![SlotRepoint {
                slot: episode_slot(7, 1, 1),
                from: sel("web", web_path),
                to: sel("pack", pilot),
            }]
        );
    }

    /// A slot is created only where it decides something: two settled, present copies supply the
    /// episode. One copy alone, a `Pending` or absent second copy, and a movie (the VFS shows one
    /// copy of a film without a slot) get none.
    #[test]
    fn no_slot_is_created_for_one_copy_an_unsettled_one_or_a_movie() {
        let show = |h: &str, tier: i64| {
            (
                h.to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, tier, 1)),
            )
        };
        let a = info("a", &[("A/Show.S01E01.1080p.WEB.mkv", 2)]);
        let b = info("b", &[("B/Show.S01E01.1080p.BluRay.mkv", 2)]);
        assert!(creations(&[show("a", 3_000)], &[], &[&a], OFF, &prefs()).is_empty());
        let mut pending = show("b", 6_000);
        pending.1.status = OwnedStatus::Pending;
        assert!(creations(&[show("a", 3_000), pending], &[], &[&a, &b], OFF, &prefs()).is_empty());
        assert!(creations(
            &[show("a", 3_000), show("b", 6_000)],
            &[],
            &[&a],
            OFF,
            &prefs()
        )
        .is_empty());
        let film = |h: &str| {
            (
                h.to_string(),
                rec(MediaKind::Movie, 9, vec![], q(1080, 3_000, 1)),
            )
        };
        let fa = info("fa", &[("Film.2020.1080p.WEB.mkv", 2)]);
        let fb = info("fb", &[("Film.2020.1080p.BluRay.mkv", 2)]);
        assert!(creations(&[film("fa"), film("fb")], &[], &[&fa, &fb], OFF, &prefs()).is_empty());
        // Both settled and present: the BluRay copy gets the slot.
        let plan = creations(
            &[show("a", 3_000), show("b", 6_000)],
            &[],
            &[&a, &b],
            OFF,
            &prefs(),
        );
        assert_eq!(
            plan,
            vec![SlotCreation {
                slot: episode_slot(7, 1, 1),
                to: sel("b", "B/Show.S01E01.1080p.BluRay.mkv"),
            }]
        );
    }

    /// A created slot follows the repoint's rules: never onto a copy tagged only with another audio
    /// language, nor, with `ALLOW_RESOLUTION_DOWNGRADE` on, onto one above `MAX_RESOLUTION`. When
    /// only one copy qualifies it still gets the slot, which hides the other copy's file.
    #[test]
    fn a_created_slot_skips_wrong_language_and_over_ceiling_copies() {
        let english = |mut r: TitleCopy| {
            r.request.original_language = Some("en".into());
            r
        };
        let owned = vec![
            (
                "web".to_string(),
                english(rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9))),
            ),
            (
                "rus".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 9)),
            ),
        ];
        let web = info("web", &[("W/Show.S01E01.1080p.WEB.mkv", 4)]);
        let mut rus = info("rus", &[("R/Show.S01E01.1080p.BluRay.mkv", 8)]);
        rus.filename = "Show.S01.1080p.BluRay.RUS".into();
        let plan = creations(&owned, &[], &[&web, &rus], OFF, &prefs());
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0].to.hash, "web",
            "the English copy serves the English show"
        );

        let ceiling = RepointRules {
            max_resolution: 1080,
            allow_resolution_downgrade: true,
        };
        let owned = vec![
            (
                "hd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 1)),
            ),
            (
                "uhd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(2160, 6_000, 1)),
            ),
        ];
        let hd = info("hd", &[("H/Show.S01E01.1080p.WEB.mkv", 4)]);
        let uhd = info("uhd", &[("U/Show.S01E01.2160p.BluRay.mkv", 8)]);
        let plan = creations(&owned, &[], &[&hd, &uhd], ceiling, &prefs());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].to.hash, "hd");
        let plan = creations(&owned, &[], &[&hd, &uhd], OFF, &prefs());
        assert_eq!(
            plan[0].to.hash, "uhd",
            "with downgrades off the ceiling plays no part"
        );
    }

    /// The executor creates the missing slots too, under the same idle gate (a new slot hides the
    /// other copy's file, which would cut off a stream of it).
    #[tokio::test]
    async fn the_executor_creates_a_missing_slot_when_idle() {
        let (store, current) = better_copy_fixture().await;
        // No slot at all: the episode is listed from both copies.
        store.remove_selection(episode_slot(7, 1, 1)).await.unwrap();
        let busy = ReadActivity::without_startup_grace();
        busy.touch("pack").await;
        let window = Duration::from_secs(300);
        assert_eq!(
            repoint_to_better_copies(
                &store,
                &busy,
                window,
                &HashSet::new(),
                &current,
                OFF,
                &prefs()
            )
            .await,
            0
        );
        assert_eq!(store.get_selection(episode_slot(7, 1, 1)).await, None);
        let idle = ReadActivity::without_startup_grace();
        assert_eq!(
            repoint_to_better_copies(
                &store,
                &idle,
                window,
                &HashSet::new(),
                &current,
                OFF,
                &prefs()
            )
            .await,
            1
        );
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("remux", "Show.S01E01.REMUX.mkv"))
        );
    }

    /// A two-copy show where the better copy holds no slot, as the executor tests' fixture.
    async fn better_copy_fixture() -> (Store, Vec<crate::vfs::ShownTorrent>) {
        let store = Store::in_memory();
        let meta = rec(MediaKind::Series, 7, vec![], None).request.metadata;
        let mut pack = info("pack", &[("Show.S01E01.BluRay.mkv", 1)]);
        pack.id = "id-pack".into();
        let mut remux = info("remux", &[("Show.S01E01.REMUX.mkv", 9)]);
        remux.id = "id-remux".into();
        store
            .put_torrent(
                "pack".into(),
                placed(
                    &rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 1)),
                    Some(&pack),
                ),
            )
            .await
            .unwrap();
        store
            .put_torrent(
                "remux".into(),
                placed(
                    &rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000, 1)),
                    Some(&remux),
                ),
            )
            .await
            .unwrap();
        store
            .put_selection(episode_slot(7, 1, 1), sel("pack", "Show.S01E01.BluRay.mkv"))
            .await
            .unwrap();
        (
            store,
            crate::tasks::test_support::shown_as_identified(vec![
                (pack, meta.clone()),
                (remux, meta),
            ]),
        )
    }

    #[tokio::test]
    async fn the_executor_repoints_when_idle() {
        let (store, current) = better_copy_fixture().await;
        let idle = ReadActivity::without_startup_grace();
        let moved = repoint_to_better_copies(
            &store,
            &idle,
            Duration::from_secs(300),
            &HashSet::new(),
            &current,
            OFF,
            &prefs(),
        )
        .await;
        assert_eq!(moved, 1);
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("remux", "Show.S01E01.REMUX.mkv"))
        );
    }

    /// Repointing changes the file an episode shows, so it waits until nothing is being read, and it
    /// never moves a slot onto a torrent repair has hidden.
    #[tokio::test]
    async fn the_executor_waits_for_an_idle_library_and_skips_hidden_torrents() {
        let (store, current) = better_copy_fixture().await;
        let busy = ReadActivity::without_startup_grace();
        busy.touch("pack").await;
        let window = Duration::from_secs(300);
        assert_eq!(
            repoint_to_better_copies(
                &store,
                &busy,
                window,
                &HashSet::new(),
                &current,
                OFF,
                &prefs()
            )
            .await,
            0
        );
        let idle = ReadActivity::without_startup_grace();
        let hidden: HashSet<String> = ["id-remux".to_string()].into_iter().collect();
        assert_eq!(
            repoint_to_better_copies(&store, &idle, window, &hidden, &current, OFF, &prefs()).await,
            0
        );
        assert_eq!(
            repoint_to_better_copies(&store, &idle, window, &HashSet::new(), &[], OFF, &prefs())
                .await,
            0,
            "an empty listing plans nothing"
        );
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("pack", "Show.S01E01.BluRay.mkv")),
            "the slot is unchanged"
        );
    }

    /// Ruling 10: the repoint never moves a slot onto a copy of a release whose corrections row
    /// does not decode, which the tree cannot serve. With only such a better copy the slot stays
    /// where it is; with another better copy the tree can serve, the slot goes to that one.
    #[tokio::test]
    async fn the_executor_never_repoints_onto_a_copy_whose_corrections_row_does_not_decode() {
        let (store, mut current) = better_copy_fixture().await;
        store.put_raw_row("corrections", "remux", b"not a correction");
        let idle = ReadActivity::without_startup_grace();
        let window = Duration::from_secs(300);
        assert_eq!(
            repoint_to_better_copies(
                &store,
                &idle,
                window,
                &HashSet::new(),
                &current,
                OFF,
                &prefs()
            )
            .await,
            0
        );
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("pack", "Show.S01E01.BluRay.mkv"))
        );

        // A second remux, of a release whose corrections read.
        let meta = rec(MediaKind::Series, 7, vec![], None).request.metadata;
        let mut other = info("other", &[("Show.S01E01.REMUX.mkv", 5)]);
        other.id = "id-other".into();
        store
            .put_torrent(
                "other".into(),
                placed(
                    &rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000, 1)),
                    Some(&other),
                ),
            )
            .await
            .unwrap();
        current.extend(crate::tasks::test_support::shown_as_identified(vec![(
            other, meta,
        )]));
        assert_eq!(
            repoint_to_better_copies(
                &store,
                &idle,
                window,
                &HashSet::new(),
                &current,
                OFF,
                &prefs()
            )
            .await,
            1
        );
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("other", "Show.S01E01.REMUX.mkv"))
        );
    }

    /// A repoint that cannot read the corrections table moves and creates no slot, and says so at
    /// warn, since it cannot tell which copies the tree can serve.
    #[tokio::test]
    async fn the_executor_moves_no_slot_while_the_corrections_table_cannot_be_read() {
        let (store, current) = better_copy_fixture().await;
        store.remove_selection(episode_slot(7, 1, 1)).await.unwrap();
        store.make_corrections_table_unreadable();
        let idle = ReadActivity::without_startup_grace();
        let (moved, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            repoint_to_better_copies(
                &store,
                &idle,
                Duration::from_secs(300),
                &HashSet::new(),
                &current,
                OFF,
                &prefs(),
            ),
        )
        .await;
        assert_eq!(moved, 0);
        assert_eq!(store.get_selection(episode_slot(7, 1, 1)).await, None);
        assert!(
            logs.contains("selection: the corrections could not be read"),
            "{logs}"
        );
    }

    /// Movies: the slot moves to the better copy's file placed on the film, which placing makes
    /// its largest video file (the sample is no video the tree shows).
    #[test]
    fn a_movie_slot_moves_to_a_better_copy() {
        let owned = vec![
            (
                "web".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(1080, 3_000, 1)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(1080, 6_000, 1)),
            ),
        ];
        let web = info("web", &[("Film.1080p.WEB.mkv", 3)]);
        let bluray = info(
            "bluray",
            &[("Film/sample.mkv", 1), ("Film/Film.1080p.BluRay.mkv", 8)],
        );
        let selection = vec![(movie_slot(5), sel("web", "Film.1080p.WEB.mkv"))];
        let plan = repoints(&owned, &selection, &[&web, &bluray], OFF, &prefs());
        assert_eq!(
            plan,
            vec![SlotRepoint {
                slot: movie_slot(5),
                from: sel("web", "Film.1080p.WEB.mkv"),
                to: sel("bluray", "Film/Film.1080p.BluRay.mkv"),
            }]
        );
    }

    /// The file a better copy serves for each slot, as the planner looks it up from the copy's
    /// per-plan file index: the largest listed file whose FIRST placed episode is the slot's episode
    /// (the last of equally large ones, as `Iterator::max_by_key` picks), or for a movie the film's
    /// copy, which placing makes the last of its equally large video files. An episode the pack has
    /// no listed file for (only a sample) is not repointed.
    #[test]
    fn a_pack_serving_several_slots_serves_each_its_own_largest_file() {
        let owned = vec![
            (
                "cur".to_string(),
                rec(MediaKind::Series, 7, eps(1, 4), q(720, 3_000, 1)),
            ),
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, eps(1, 4), q(1080, 8_000, 1)),
            ),
            (
                "web".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(720, 3_000, 1)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(1080, 6_000, 1)),
            ),
        ];
        let cur = info(
            "cur",
            &[
                ("Show.S01E01.mkv", 1),
                ("Show.S01E02.mkv", 1),
                ("Show.S01E03.mkv", 1),
                ("Show.S01E04.mkv", 1),
            ],
        );
        let pack = info(
            "pack",
            &[
                ("P/a/Show.S01E01.mkv", 5),
                ("P/b/Show.S01E01.mkv", 5),
                ("P/Show.S01E02E03.mkv", 9),
                ("P/Show.S01E02.mkv", 4),
                ("P/Show.S01E03.mkv", 6),
                ("P/Sample/Show.S01E04.mkv", 3),
            ],
        );
        let web = info("web", &[("Film.720p.WEB.mkv", 3)]);
        let bluray = info(
            "bluray",
            &[("Film/Film.Part.A.mkv", 8), ("Film/Film.Part.B.mkv", 8)],
        );
        let selection: Vec<_> = (1..=4)
            .map(|e| {
                (
                    episode_slot(7, 1, e),
                    sel("cur", &format!("Show.S01E0{e}.mkv")),
                )
            })
            .chain([(movie_slot(5), sel("web", "Film.720p.WEB.mkv"))])
            .collect();
        let plan = repoints(
            &owned,
            &selection,
            &[&cur, &pack, &web, &bluray],
            OFF,
            &prefs(),
        );
        let to: Vec<_> = plan
            .iter()
            .map(|r| (r.slot.clone(), r.to.clone()))
            .collect();
        let mut expected = vec![
            (episode_slot(7, 1, 1), sel("pack", "P/b/Show.S01E01.mkv")),
            (episode_slot(7, 1, 2), sel("pack", "P/Show.S01E02E03.mkv")),
            (episode_slot(7, 1, 3), sel("pack", "P/Show.S01E03.mkv")),
            (movie_slot(5), sel("bluray", "Film/Film.Part.B.mkv")),
        ];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(to, expected);
    }

    /// A slot never moves from a checked copy onto an unchecked one at the same resolution, even of
    /// a higher tier: the upgrade engine's unverified rule deliberately swaps an unchecked copy for a
    /// checked one of a lower tier (e.g. an unverified BluRay `.avi` pack -> a checked WEB x265 MKV),
    /// and the planner must not move the slot straight back. A strictly higher resolution still wins.
    #[test]
    fn a_checked_slot_is_not_moved_onto_an_unchecked_copy_at_the_same_resolution() {
        let unchecked_pack = |resolution: u16| {
            let mut quality = q(resolution, 6_000, 9);
            quality.as_mut().unwrap().unverified = true;
            rec(MediaKind::Series, 7, eps(1, 2), quality)
        };
        let single = rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9));
        let pack = info(
            "pack",
            &[("P/Show.S01E01.avi", 5), ("P/Show.S01E02.avi", 5)],
        );
        let web = info("web", &[("Show.S01E01.WEB.x265.mkv", 2)]);
        let selection = vec![(
            episode_slot(7, 1, 1),
            sel("web", "Show.S01E01.WEB.x265.mkv"),
        )];

        let owned = vec![
            ("pack".to_string(), unchecked_pack(1080)),
            ("web".to_string(), single.clone()),
        ];
        assert!(
            repoints(&owned, &selection, &[&pack, &web], OFF, &prefs()).is_empty(),
            "a checked 1080p copy keeps its slot against an unchecked 1080p pack of a higher tier"
        );

        let owned = vec![
            ("pack".to_string(), unchecked_pack(2160)),
            ("web".to_string(), single),
        ];
        let plan = repoints(&owned, &selection, &[&pack, &web], OFF, &prefs());
        assert_eq!(plan.len(), 1, "a higher resolution still takes the slot");
        assert_eq!(plan[0].to, sel("pack", "P/Show.S01E01.avi"));
    }

    /// With `ALLOW_RESOLUTION_DOWNGRADE` on, the upgrade engine moves slots off copies above the
    /// ceiling, so the planner never moves a slot onto one. With the flag off the ceiling plays no
    /// part (the documented behaviour: a better copy is served whatever its resolution).
    #[test]
    fn an_over_ceiling_copy_takes_no_slot_when_downgrades_are_allowed() {
        let owned = vec![
            (
                "uhd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(2160, 6_000, 9)),
            ),
            (
                "hd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 9)),
            ),
        ];
        let uhd = info(
            "uhd",
            &[
                ("U/Show.S01E01.2160p.mkv", 9),
                ("U/Show.S01E02.2160p.mkv", 9),
            ],
        );
        let hd = info("hd", &[("Show.S01E01.1080p.mkv", 4)]);
        let selection = vec![(episode_slot(7, 1, 1), sel("hd", "Show.S01E01.1080p.mkv"))];
        let on = RepointRules {
            max_resolution: 1080,
            allow_resolution_downgrade: true,
        };
        assert!(
            repoints(&owned, &selection, &[&uhd, &hd], on, &prefs()).is_empty(),
            "the 2160p pack must not take a slot from the 1080p copy above a 1080p ceiling"
        );
        let plan = repoints(&owned, &selection, &[&uhd, &hd], OFF, &prefs());
        assert_eq!(plan.len(), 1, "with the flag off the ceiling plays no part");
        assert_eq!(plan[0].to, sel("uhd", "U/Show.S01E01.2160p.mkv"));
        let raised = RepointRules {
            max_resolution: 2160,
            allow_resolution_downgrade: true,
        };
        assert_eq!(
            repoints(&owned, &selection, &[&uhd, &hd], raised, &prefs()).len(),
            1,
            "within the ceiling the better copy takes the slot"
        );
    }

    /// A copy tagged only with another audio language never takes a slot from the copy it serves,
    /// exactly as the upgrade engine never stages one (`release::wrong_audio_language` under the
    /// title's resolved `AUDIO_LANGUAGE`): mirror copies are never probed, so the tag is all there
    /// is.
    /// A copy that also carries the title's language, or no language tag, still takes the slot, and
    /// under the default `AUDIO_LANGUAGE=original` with no language recorded for the title the check
    /// is inert.
    #[test]
    fn a_wrong_language_copy_takes_no_slot() {
        let english = |mut r: TitleCopy| {
            r.request.original_language = Some("en".into());
            r
        };
        let served = english(rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9)));
        let selection = vec![(
            episode_slot(7, 1, 1),
            sel("web", "W/Show.S01E01.1080p.WEB.mkv"),
        )];
        let mut web = info("web", &[("W/Show.S01E01.1080p.WEB.mkv", 4)]);
        web.filename = "Show.S01.1080p.WEB".into();
        let bluray = |name: &str| {
            let mut t = info("bluray", &[("B/Show.S01E01.1080p.BluRay.mkv", 8)]);
            t.filename = name.into();
            t
        };
        // The better copy is a mirror record: no recorded language of its own.
        let owned = |served: TitleCopy| {
            vec![
                ("web".to_string(), served),
                (
                    "bluray".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 9)),
                ),
            ]
        };

        let rus = bluray("Show.S01.1080p.BluRay.RUS");
        assert!(
            repoints(
                &owned(served.clone()),
                &selection,
                &[&web, &rus],
                OFF,
                &prefs()
            )
            .is_empty(),
            "a Russian-only copy must not serve an English show"
        );

        for name in ["Show.S01.1080p.BluRay.RUS.ENG", "Show.S01.1080p.BluRay"] {
            let t = bluray(name);
            let plan = repoints(
                &owned(served.clone()),
                &selection,
                &[&web, &t],
                OFF,
                &prefs(),
            );
            assert_eq!(plan.len(), 1, "{name}: the better copy takes the slot");
            assert_eq!(plan[0].to.hash, "bluray");
        }

        // No language recorded anywhere for the title: inert, as for acquisition.
        let unknown = rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9));
        assert_eq!(
            repoints(&owned(unknown), &selection, &[&web, &rus], OFF, &prefs()).len(),
            1
        );

        // The served record lacks a language but another record of the title has one.
        let mut group = owned(rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9)));
        group.push((
            "other".to_string(),
            english(rec(MediaKind::Series, 7, vec![(1, 2)], q(1080, 3_000, 9))),
        ));
        assert!(
            repoints(&group, &selection, &[&web, &rus], OFF, &prefs()).is_empty(),
            "the title's language is taken from any record of the group"
        );
    }

    /// A pack may tag a season's audio language on its folder only (`Season 2 [German]/`), so the
    /// language test reads the file's directories as well as its torrent and file names. A
    /// subtitle language on a folder is no audio language.
    #[test]
    fn a_language_tagged_on_a_folder_counts_for_the_files_under_it() {
        let mut served = rec(MediaKind::Series, 7, vec![(2, 1)], q(1080, 3_000, 9));
        served.request.original_language = Some("en".into());
        let owned = vec![
            ("web".to_string(), served),
            (
                "pack".to_string(),
                rec(
                    MediaKind::Series,
                    7,
                    vec![(1, 1), (2, 1)],
                    q(1080, 6_000, 9),
                ),
            ),
        ];
        let web = info("web", &[("Show.S02E01.1080p.WEB.mkv", 4)]);
        let selection = vec![(
            episode_slot(7, 2, 1),
            sel("web", "Show.S02E01.1080p.WEB.mkv"),
        )];
        let pack = |season_2: &str| {
            let mut t = info(
                "pack",
                &[
                    ("Pack/Season 1/Show.S01E01.1080p.BluRay.mkv", 8),
                    (&format!("Pack/{season_2}/Show.S02E01.1080p.BluRay.mkv"), 8),
                ],
            );
            t.filename = "Show.Complete.1080p.BluRay".into();
            t
        };
        let german = pack("Season 2 [German]");
        assert!(
            repoints(&owned, &selection, &[&web, &german], OFF, &prefs()).is_empty(),
            "a German-only season must not serve an English show"
        );
        for folder in ["Season 2", "Season 2 [German Subs]"] {
            let t = pack(folder);
            assert_eq!(
                repoints(&owned, &selection, &[&web, &t], OFF, &prefs()).len(),
                1,
                "{folder}: the better copy takes the slot"
            );
        }
    }

    /// An explicit `AUDIO_LANGUAGE` is not resolved against the title, so the language test applies
    /// even when no language is recorded for the title (only the default `original` is inert then).
    #[test]
    fn an_explicit_audio_language_applies_to_a_title_with_no_recorded_language() {
        let owned = vec![
            (
                "web".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000, 9)),
            ),
        ];
        let web = info("web", &[("W/Show.S01E01.1080p.WEB.mkv", 4)]);
        let mut rus = info("bluray", &[("B/Show.S01E01.1080p.BluRay.mkv", 8)]);
        rus.filename = "Show.S01.1080p.BluRay.RUS".into();
        let selection = vec![(
            episode_slot(7, 1, 1),
            sel("web", "W/Show.S01E01.1080p.WEB.mkv"),
        )];
        let english = crate::config::QualityPrefs {
            audio: crate::config::AudioReq::Lang("en".into()),
            ..prefs()
        };
        assert!(
            repoints(&owned, &selection, &[&web, &rus], OFF, &english).is_empty(),
            "AUDIO_LANGUAGE=en keeps a Russian-only copy off the slot"
        );
        assert_eq!(
            repoints(&owned, &selection, &[&web, &rus], OFF, &prefs()).len(),
            1,
            "control: under AUDIO_LANGUAGE=original with nothing recorded the test is inert"
        );
    }

    /// A mixed-quality pack (an account-mirror "complete series" whose record quality comes from its
    /// largest file) is ranked by the file it would serve, not by that record: its 480p DVDRip `.avi`
    /// S01E01 never takes the slot from a 1080p WEB single, and an unchecked `.avi` at the same
    /// resolution never takes a checked slot through the pack's MKV-derived `checked` flag.
    #[test]
    fn a_mixed_quality_pack_is_ranked_by_the_file_it_would_serve() {
        let pack_with = |s01e01: &str| {
            info(
                "pack",
                &[
                    ("Pack/Show.S05E10.1080p.BluRay.mkv", 9),
                    (&format!("Pack/{s01e01}"), 2),
                ],
            )
        };
        let owned = vec![
            (
                "single".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000, 9)),
            ),
            (
                "pack".to_string(),
                rec(
                    MediaKind::Series,
                    7,
                    vec![(1, 1), (5, 10)],
                    q(1080, 6_000, 9),
                ),
            ),
        ];
        let single = info("single", &[("Show.S01E01.1080p.WEB-DL.mkv", 4)]);
        let selection = vec![(
            episode_slot(7, 1, 1),
            sel("single", "Show.S01E01.1080p.WEB-DL.mkv"),
        )];

        // Control: a pack whose S01E01 file matches its record takes the slot.
        let good = pack_with("Show.S01E01.1080p.BluRay.mkv");
        assert_eq!(
            repoints(&owned, &selection, &[&single, &good], OFF, &prefs()).len(),
            1,
            "control: a BluRay MKV episode file beats the WEB single"
        );

        let dvd = pack_with("Show.S01E01.480p.DVDRip.XviD.avi");
        assert!(
            repoints(&owned, &selection, &[&single, &dvd], OFF, &prefs()).is_empty(),
            "the pack's 480p .avi must not take the slot from a 1080p single"
        );

        let avi = pack_with("Show.S01E01.1080p.BluRay.avi");
        assert!(
            repoints(&owned, &selection, &[&single, &avi], OFF, &prefs()).is_empty(),
            "an unchecked .avi at the same resolution must not take a checked slot"
        );

        // A slot already serving the pack's 480p file moves to the 1080p single.
        let on_dvd = vec![(
            episode_slot(7, 1, 1),
            sel("pack", "Pack/Show.S01E01.480p.DVDRip.XviD.avi"),
        )];
        let plan = repoints(&owned, &on_dvd, &[&single, &dvd], OFF, &prefs());
        assert_eq!(
            plan,
            vec![SlotRepoint {
                slot: episode_slot(7, 1, 1),
                from: sel("pack", "Pack/Show.S01E01.480p.DVDRip.XviD.avi"),
                to: sel("single", "Show.S01E01.1080p.WEB-DL.mkv"),
            }]
        );
        // ...and stays there (converges).
        let moved = vec![(episode_slot(7, 1, 1), plan[0].to.clone())];
        assert!(repoints(&owned, &moved, &[&single, &dvd], OFF, &prefs()).is_empty());
    }

    /// A repackaged "complete series" tags its quality on the season folders and leaves the episode
    /// files untagged. A file name's untagged axis comes from the nearest directory that tags it
    /// (still capped by the record), and only then from the record; a tag in the file name itself
    /// wins over any directory, and the container still comes from the file name alone.
    #[test]
    fn served_rank_reads_an_untagged_axis_from_the_nearest_directory_that_tags_it() {
        use crate::release::QualityRank;
        let rank = |resolution, source_tier, checked| QualityRank {
            resolution,
            source_tier,
            checked,
        };
        let bluray = q(1080, 6_000, 9);
        // A DVD source is the lowest tier (see the DVD test below), so the torrent folder's BluRay
        // never reaches a file in the DVDRip season folder.
        assert_eq!(
            served_rank(bluray.as_ref(), FOLDER_TAGGED_S05E01),
            rank(480, 0, false)
        );
        // Real-Debrid paths start with a `/`.
        assert_eq!(
            served_rank(
                bluray.as_ref(),
                "/Show.Complete.1080p.BluRay/Season 5 [480p DVDRip]/Show - S05E01 - Title.mkv"
            ),
            rank(480, 0, true)
        );
        // The nearest tagging directory wins over an outer one.
        assert_eq!(
            served_rank(
                q(2160, 8_000, 9).as_ref(),
                "Show.2160p.REMUX/Season 1 [720p WEB-DL]/Show - S01E01.mkv"
            ),
            rank(720, 3_000, true)
        );
        // A tag in the file name wins over any directory.
        assert_eq!(
            served_rank(
                bluray.as_ref(),
                "Season 1 [480p HDTV]/Show.S01E01.1080p.WEB.mkv"
            ),
            rank(1080, 3_000, true)
        );
        // A directory never raises an axis above the record's.
        assert_eq!(
            served_rank(
                q(720, 3_000, 9).as_ref(),
                "Show.S01.2160p.REMUX/Show - S01E01.mkv"
            ),
            rank(720, 3_000, true)
        );
        // A show titled with a cam word names no cam source in its folder, though the folder name
        // alone parses as one (control).
        let folder = crate::release::parse(&crate::release::RawCandidate {
            name: "Body Cam".into(),
            description: String::new(),
            info_hash: String::new(),
            file_idx: None,
            file_name: None,
        });
        assert_eq!(folder.source, crate::release::Source::Cam);
        assert_eq!(
            served_rank(bluray.as_ref(), "Body Cam/Season 1/Body Cam - S01E01.mkv"),
            rank(1080, 6_000, true)
        );
        // Likewise a folder titled with the bare word `Web` names no WEB source, though it parses
        // as one (control); a folder that also tags a resolution, or an explicit WEB-DL, does.
        let folder = crate::release::parse(&crate::release::RawCandidate {
            name: "Web of Lies".into(),
            description: String::new(),
            info_hash: String::new(),
            file_idx: None,
            file_name: None,
        });
        assert_eq!(folder.source, crate::release::Source::Web);
        assert_eq!(
            served_rank(
                bluray.as_ref(),
                "Web of Lies/Season 1/Web of Lies - S01E01.mkv"
            ),
            rank(1080, 6_000, true)
        );
        for path in [
            "Show.Complete.1080p.WEB/Season 1/Show - S01E01.mkv",
            "Show.Complete.WEB-DL/Show - S01E01.mkv",
            "Show.Complete.WEB.x264-GRP/Show - S01E01.mkv",
        ] {
            assert_eq!(
                served_rank(bluray.as_ref(), path),
                rank(1080, 3_000, true),
                "{path}"
            );
        }
        // No directory tags anything: the record's axes, as before.
        assert_eq!(
            served_rank(bluray.as_ref(), "Show/Season 1/Show - S01E01.mkv"),
            rank(1080, 6_000, true)
        );
    }

    /// A repackaged pack's S01E01, in a season folder tagged like its torrent name and record.
    const FOLDER_TAGGED_S01E01: &str =
        "Show.Complete.1080p.BluRay/Season 1 [1080p BluRay]/Show - S01E01 - Title.mkv";
    /// The same pack's S05E01, in a season folder tagged 480p DVDRip.
    const FOLDER_TAGGED_S05E01: &str =
        "Show.Complete.1080p.BluRay/Season 5 [480p DVDRip]/Show - S05E01 - Title.avi";
    /// Another pack's S05E01: a scene DVDRip whose name and folders tag no resolution.
    const SCENE_DVDRIP_S05E01: &str =
        "Show.Complete.1080p.BluRay/Season 5/show.s05e01.dvdrip.xvid-grp.avi";
    /// Another pack's S05E01: a 2000s scene HDTV XviD rip, standard definition by scene convention.
    const SCENE_HDTV_S05E01: &str =
        "Show.Complete.1080p.BluRay/Season 5/show.s05e01.hdtv.xvid-lol.avi";
    /// Another pack's S05E01: a scene PDTV XviD rip.
    const SCENE_PDTV_S05E01: &str =
        "Show.Complete.1080p.BluRay/Season 5/show.s05e01.pdtv.xvid-grp.avi";

    /// Scene naming leaves the resolution off a standard-definition release: an `HDTV.XviD`,
    /// `PDTV`, `DSR`, `SDTV`, `TVRip` or `VHSRip` episode, like a DVD one, is SD, yet would serve at
    /// its pack record's 1080p BluRay (`release::parse` reads no resolution in it, and reads `PDTV`
    /// and the rest as no source at all). A name that tags such a source, or the SD codecs XviD or
    /// DivX, is read as at most 576p when it tags no resolution. A DVD (a DVD remux included), PDTV,
    /// SDTV, DSR, TVRip or VHSRip source also counts as the lowest source tier, while HDTV keeps its
    /// tier and XviD/DivX name no source. An explicit resolution still wins (`720p.HDTV`), and the
    /// record still caps.
    #[test]
    fn an_sd_source_with_no_resolution_tag_serves_as_standard_definition() {
        use crate::release::QualityRank;
        let rank = |resolution, source_tier, checked| QualityRank {
            resolution,
            source_tier,
            checked,
        };
        let bluray = q(1080, 6_000, 9);
        for (name, expected) in [
            ("show.s01e01.hdtv.xvid-lol.avi", rank(576, 1_000, false)),
            ("Show.S01E01.HDTVRip.mkv", rank(576, 1_000, true)),
            ("show.s01e01.pdtv.xvid.avi", rank(576, 0, false)),
            ("show.s01e01.dsr.xvid.avi", rank(576, 0, false)),
            ("Show.S01E01.DSRip.mkv", rank(576, 0, true)),
            ("Show.S01E01.SDTV.mkv", rank(576, 0, true)),
            ("Show.S01E01.TVRip.mkv", rank(576, 0, true)),
            ("Show.S01E01.TV-Rip.mkv", rank(576, 0, true)),
            ("Show.S01E01.VHSRip.avi", rank(576, 0, false)),
            ("Show.S01E01.DVDRemux.mkv", rank(576, 0, true)),
            ("Show.S01E01.DVD.REMUX.mkv", rank(576, 0, true)),
            ("show.s01e01.xvid-grp.avi", rank(576, 6_000, false)),
            ("Show.S01E01.DivX.avi", rank(576, 6_000, false)),
            // An explicit resolution wins.
            ("show.s01e01.720p.hdtv.x264-grp.mkv", rank(720, 1_000, true)),
            ("Show.S01E01.720p.XviD.avi", rank(720, 6_000, false)),
            // A folder's SD tag counts for a file that tags nothing.
            (
                "Show.S01.HDTV.XviD/Show - S01E01.avi",
                rank(576, 1_000, false),
            ),
        ] {
            assert_eq!(served_rank(bluray.as_ref(), name), expected, "{name}");
        }
    }

    /// A DVD is standard definition, and `release::parse` reads `DVDRip` as no source at all, so a
    /// scene `DVDRip.XviD` episode that tags no resolution would serve at its pack record's 1080p
    /// BluRay. A name (the file's, or failing that the nearest folder's) that tags a DVD source is
    /// read as at most 576p when it tags no resolution, at the lowest source tier, still capped by
    /// the record. `HD-DVD` is high definition and no DVD.
    #[test]
    fn a_dvd_source_with_no_resolution_tag_serves_as_standard_definition() {
        use crate::release::QualityRank;
        let rank = |resolution, source_tier, checked| QualityRank {
            resolution,
            source_tier,
            checked,
        };
        let bluray = q(1080, 6_000, 9);
        assert_eq!(
            served_rank(bluray.as_ref(), SCENE_DVDRIP_S05E01),
            rank(576, 0, false)
        );
        // A folder's DVD tag counts for a file that tags nothing.
        assert_eq!(
            served_rank(
                bluray.as_ref(),
                "Show.Complete.1080p.BluRay/Season 5 [DVDRip]/Show - S05E01 - Title.mkv"
            ),
            rank(576, 0, true)
        );
        for name in [
            "Show.S05E01.DVD-Rip.mkv",
            "Show S05E01 DVD.mkv",
            "Show_S05E01_DVD9.mkv",
            "Show.S05E01.DVD5.mkv",
            "Show.S05E01.DVDR.mkv",
        ] {
            assert_eq!(
                served_rank(bluray.as_ref(), name),
                rank(576, 0, true),
                "{name}"
            );
        }
        // An explicit resolution wins over the DVD tag (an upscaled DVDRip), in the file name or
        // in a folder.
        assert_eq!(
            served_rank(bluray.as_ref(), "Show.S05E01.720p.DVDRip.mkv"),
            rank(720, 0, true)
        );
        assert_eq!(
            served_rank(bluray.as_ref(), "Season 5 [480p]/Show.S05E01.DVDRip.mkv"),
            rank(576, 0, true),
            "the file's own DVD tag is nearer than the folder's resolution"
        );
        // The record still caps, and an unknown record stays unknown.
        assert_eq!(
            served_rank(q(480, 1_000, 9).as_ref(), SCENE_DVDRIP_S05E01),
            rank(480, 0, false)
        );
        assert_eq!(
            served_rank(q(0, 0, 9).as_ref(), SCENE_DVDRIP_S05E01),
            rank(0, 0, false)
        );
        // HD DVD is high definition, and a word merely containing `dvd` tags nothing.
        for name in [
            "Movie.2006.HD-DVD.x264.mkv",
            "Movie.2006.HDDVD.x264.mkv",
            "Movie.2006.HD.DVD.x264.mkv",
            "Show/MyDVDCollection/Show - S01E01.mkv",
        ] {
            assert_eq!(
                served_rank(bluray.as_ref(), name),
                rank(1080, 6_000, true),
                "{name}"
            );
        }
    }

    /// A pack whose torrent name and largest file claim 1080p BluRay, but whose season 5 folder is
    /// a 480p DVDRip, serves S05E01 at 480p: its `.avi` never takes the slot from a checked 720p
    /// WEB single, and a slot already on it moves to the single.
    #[test]
    fn a_pack_tagged_on_its_season_folders_is_ranked_by_the_folder_of_the_file_it_would_serve() {
        // The scene SD episodes, which tag no resolution, behave the same way.
        for s05e01 in [
            FOLDER_TAGGED_S05E01,
            SCENE_DVDRIP_S05E01,
            SCENE_HDTV_S05E01,
            SCENE_PDTV_S05E01,
        ] {
            pack_s05e01_never_takes_a_better_singles_slot(s05e01);
        }
    }

    fn pack_s05e01_never_takes_a_better_singles_slot(s05e01: &str) {
        let owned = vec![
            (
                "single".to_string(),
                rec(MediaKind::Series, 7, vec![(5, 1)], q(720, 3_000, 9)),
            ),
            (
                "pack".to_string(),
                rec(
                    MediaKind::Series,
                    7,
                    vec![(1, 1), (5, 1)],
                    q(1080, 6_000, 9),
                ),
            ),
        ];
        let pack = info("pack", &[(FOLDER_TAGGED_S01E01, 9), (s05e01, 2)]);
        let single = info("single", &[("Show.S05E01.720p.WEB.mkv", 4)]);
        let on_single = vec![(
            episode_slot(7, 5, 1),
            sel("single", "Show.S05E01.720p.WEB.mkv"),
        )];
        assert!(
            repoints(&owned, &on_single, &[&single, &pack], OFF, &prefs()).is_empty(),
            "the pack's SD {s05e01} must not take the slot from a 720p single"
        );
        let on_pack = vec![(episode_slot(7, 5, 1), sel("pack", s05e01))];
        assert_eq!(
            repoints(&owned, &on_pack, &[&single, &pack], OFF, &prefs()),
            vec![SlotRepoint {
                slot: episode_slot(7, 5, 1),
                from: sel("pack", s05e01),
                to: sel("single", "Show.S05E01.720p.WEB.mkv"),
            }]
        );
        // `observe`'s pack gate ranks the same way.
        assert!(!takes_slot_from(
            (q(1080, 6_000, 2_000_000).as_ref(), s05e01),
            (q(720, 3_000, 1).as_ref(), "Show.S05E01.720p.WEB.mkv"),
        ));
    }

    /// Dedup ranks a copy's coverage of an episode with [`served_rank`] too: the folder-tagged
    /// pack's 480p S05E01, or a scene DVDRip S05E01 that tags no resolution, never makes a 720p
    /// single of S05E01 redundant.
    #[test]
    fn dedup_keeps_a_single_a_folder_tagged_pack_serves_at_a_lower_resolution() {
        for s05e01 in [
            FOLDER_TAGGED_S05E01,
            SCENE_DVDRIP_S05E01,
            SCENE_HDTV_S05E01,
            SCENE_PDTV_S05E01,
        ] {
            dedup_keeps_the_single_beside(s05e01);
        }
    }

    fn dedup_keeps_the_single_beside(s05e01: &str) {
        let owned = [
            (
                "single".to_string(),
                rec(MediaKind::Series, 7, vec![(5, 1)], q(720, 3_000, 1)),
            ),
            (
                "pack".to_string(),
                rec(
                    MediaKind::Series,
                    7,
                    vec![(1, 1), (5, 1)],
                    q(1080, 6_000, 9),
                ),
            ),
        ];
        let pack = info(
            "pack",
            &[(FOLDER_TAGGED_S01E01, 9_000_000_000), (s05e01, 700_000_000)],
        );
        let single = info("single", &[("Show.S05E01.720p.WEB.mkv", 3_000_000_000)]);
        let files: std::collections::HashMap<String, &TorrentInfo> =
            [("pack".to_string(), &pack), ("single".to_string(), &single)]
                .into_iter()
                .collect();
        // Each record with its files placed as the scan reads them, every copy with its quality.
        let records: Vec<(String, crate::torrents::TorrentRecord)> = owned
            .iter()
            .map(|(hash, rec)| {
                let title = crate::torrents::HeldTitle::from_request(&rec.request);
                let placed = crate::schema_v10::place_by_v9_reading(
                    files[hash],
                    &title,
                    rec.quality.as_ref(),
                );
                let record = crate::torrents::TorrentRecord {
                    files: crate::torrents::Files::Read(placed),
                    ..crate::torrents::TorrentRecord::single_title(rec)
                };
                (hash.clone(), record)
            })
            .collect();
        let kept = records.iter().flat_map(|(_, r)| r.title_keys()).collect();
        let selection = vec![(
            crate::store::episode_slot(7, 5, 1),
            SelectionEntry {
                hash: "single".into(),
                file_path: "Show.S05E01.720p.WEB.mkv".into(),
            },
        )];
        let plan = crate::tasks::plan_dedup(
            &records,
            &kept,
            &selection,
            &files,
            &prefs(),
            &Default::default(),
            undecided(),
        );
        assert!(
            plan.remove.is_empty(),
            "the 720p single is kept beside {s05e01}: {plan:?}"
        );
    }

    /// Rule 4: the repoint ranks an episode by its own file's quality, as dedup does
    /// (`tasks::plan_dedup`), so the two agree on a pack whose files differ in quality while their
    /// names tag nothing. The pack's S01E01 is 1080p BluRay and its smaller S01E02 720p WEB, and a
    /// 1080p WEB single serves S01E02: the slot stays on the single, and dedup keeps the single.
    /// With the pack's S01E02 at 1080p BluRay too, the slot moves onto the pack, and dedup removes
    /// the single.
    #[test]
    fn the_repoint_ranks_an_episode_by_its_own_file_as_dedup_does() {
        let show_7 = show(7, "Show", "2010");
        let single = read_torrent(
            "single",
            vec![show_7.clone()],
            vec![rated(
                episode_file("Show.S01E02.mkv", 3_000, 7, &[(1, 2)]),
                q(1080, 3_000, 1),
            )],
        );
        let pack = |e02| {
            read_torrent(
                "pack",
                vec![show_7.clone()],
                vec![
                    rated(
                        episode_file("Pack/Show.S01E01.mkv", 4_000, 7, &[(1, 1)]),
                        q(1080, 6_000, 1),
                    ),
                    rated(
                        episode_file("Pack/Show.S01E02.mkv", 2_000, 7, &[(1, 2)]),
                        e02,
                    ),
                ],
            )
        };
        let selection = vec![(episode_slot(7, 1, 2), sel("single", "Show.S01E02.mkv"))];
        for (e02, moves) in [(q(720, 3_000, 1), false), (q(1080, 6_000, 1), true)] {
            let (single_record, single_info) = single.clone();
            let (pack_record, pack_info) = pack(e02);
            let records = vec![single_record, pack_record];
            let repoints = plan_selection_repoints(
                &records,
                &selection,
                &[&single_info, &pack_info],
                OFF,
                &prefs(),
                undecided(),
            );
            let files: HashMap<String, &TorrentInfo> = [
                ("single".to_string(), &single_info),
                ("pack".to_string(), &pack_info),
            ]
            .into();
            let kept = records.iter().flat_map(|(_, r)| r.title_keys()).collect();
            let removed = crate::tasks::plan_dedup(
                &records,
                &kept,
                &selection,
                &files,
                &prefs(),
                &Default::default(),
                undecided(),
            )
            .remove;
            if moves {
                assert_eq!(
                    repoints,
                    vec![SlotRepoint {
                        slot: episode_slot(7, 1, 2),
                        from: sel("single", "Show.S01E02.mkv"),
                        to: sel("pack", "Pack/Show.S01E02.mkv"),
                    }]
                );
                assert_eq!(removed, vec!["single".to_string()]);
            } else {
                assert!(repoints.is_empty(), "{repoints:?}");
                assert!(removed.is_empty(), "{removed:?}");
            }
        }
    }

    /// A 1080p WEB single of S01E02 ("single"), and a pack ("pack") whose S01E01 is 1080p BluRay
    /// and whose smaller S01E02 is 720p WEB, their names tagging nothing. The pack's copy has the
    /// quality of its largest file, 1080p BluRay.
    fn a_single_and_a_pack_with_a_worse_s01e02() -> [((String, TorrentRecord), TorrentInfo); 2] {
        let show_7 = show(7, "Show", "2010");
        let single = read_torrent(
            "single",
            vec![show_7.clone()],
            vec![rated(
                episode_file("Show.S01E02.mkv", 3_000, 7, &[(1, 2)]),
                q(1080, 3_000, 1),
            )],
        );
        let pack = read_torrent(
            "pack",
            vec![show_7],
            vec![
                rated(
                    episode_file("Pack/Show.S01E01.mkv", 4_000, 7, &[(1, 1)]),
                    q(1080, 6_000, 1),
                ),
                rated(
                    episode_file("Pack/Show.S01E02.mkv", 2_000, 7, &[(1, 2)]),
                    q(720, 3_000, 1),
                ),
            ],
        );
        assert_eq!(
            pack.0 .1.quality_of(MediaKind::Series, 7),
            q(1080, 6_000, 1).as_ref()
        );
        [single, pack]
    }

    /// Rule 4: the file a slot serves is ranked at its own quality as well, never at its copy's. A
    /// slot on the pack's 720p WEB S01E02 moves to the 1080p WEB single, though the pack's copy is
    /// 1080p BluRay.
    #[test]
    fn the_repoint_ranks_the_file_a_slot_serves_at_its_own_quality() {
        let [(single_record, single), (pack_record, pack)] =
            a_single_and_a_pack_with_a_worse_s01e02();
        let records = vec![single_record, pack_record];
        let on_pack = vec![(episode_slot(7, 1, 2), sel("pack", "Pack/Show.S01E02.mkv"))];
        assert_eq!(
            plan_selection_repoints(
                &records,
                &on_pack,
                &[&single, &pack],
                OFF,
                &prefs(),
                undecided()
            ),
            vec![SlotRepoint {
                slot: episode_slot(7, 1, 2),
                from: sel("pack", "Pack/Show.S01E02.mkv"),
                to: sel("single", "Show.S01E02.mkv"),
            }]
        );
    }

    /// Rule 4: a slot made for an episode that has none goes to the copy whose own file for the
    /// episode serves it best, never to the copy whose quality is higher: the 1080p WEB single wins
    /// over the pack, whose copy is 1080p BluRay and whose S01E02 is 720p WEB.
    #[test]
    fn a_created_slot_ranks_each_copy_by_its_own_file_for_the_episode() {
        let [(single_record, single), (pack_record, pack)] =
            a_single_and_a_pack_with_a_worse_s01e02();
        let records = vec![single_record, pack_record];
        assert_eq!(
            plan_missing_episode_slots(
                &records,
                &[],
                &[&single, &pack],
                OFF,
                &prefs(),
                undecided()
            ),
            vec![SlotCreation {
                slot: episode_slot(7, 1, 2),
                to: sel("single", "Show.S01E02.mkv"),
            }]
        );
    }

    /// A feature-sized video, as a set of several films holds several of.
    const FEATURE: u64 = 4_000_000_000;

    const SKYFALL: u64 = 37724;
    const QUANTUM: u64 = 10764;
    const SET_SKYFALL: &str = "Bond/Skyfall.2012.1080p.BluRay.mkv";
    const SET_QUANTUM: &str = "Bond/Quantum.of.Solace.2008.1080p.BluRay.mkv";

    /// The two films of [`bond_set`].
    fn bond_films() -> Vec<HeldTitle> {
        vec![
            film(SKYFALL, "Skyfall", "2012"),
            film(QUANTUM, "Quantum of Solace", "2008"),
        ]
    }

    /// `bond`, a set of two films, each a feature-sized 1080p BluRay copy.
    fn bond_set() -> ((String, TorrentRecord), TorrentInfo) {
        read_torrent(
            "bond",
            bond_films(),
            vec![
                rated(
                    film_file(SET_SKYFALL, FEATURE + 1, SKYFALL),
                    q(1080, 6_000, 1),
                ),
                rated(film_file(SET_QUANTUM, FEATURE, QUANTUM), q(1080, 6_000, 1)),
            ],
        )
    }

    /// A single-film copy of Quantum of Solace under `hash`, its one file `path` of `quality`.
    fn quantum(
        hash: &str,
        path: &str,
        quality: Option<QualitySummary>,
    ) -> ((String, TorrentRecord), TorrentInfo) {
        read_torrent(
            hash,
            vec![film(QUANTUM, "Quantum of Solace", "2008")],
            vec![rated(film_file(path, FEATURE, QUANTUM), quality)],
        )
    }

    /// Rule 41: a film's slot moves onto the film's copy inside a set of several films when that
    /// copy is better, as onto any other copy, and stays there.
    #[test]
    fn a_films_slot_moves_onto_a_better_copy_inside_a_set() {
        let web_path = "Quantum.of.Solace.2008.1080p.WEB.mkv";
        let (set_record, set) = bond_set();
        let (web_record, web) = quantum("web", web_path, q(1080, 3_000, 1));
        let records = vec![set_record, web_record];
        let on_web = vec![(movie_slot(QUANTUM), sel("web", web_path))];
        let plan =
            plan_selection_repoints(&records, &on_web, &[&set, &web], OFF, &prefs(), undecided());
        assert_eq!(
            plan,
            vec![SlotRepoint {
                slot: movie_slot(QUANTUM),
                from: sel("web", web_path),
                to: sel("bond", SET_QUANTUM),
            }]
        );
        let moved = vec![(movie_slot(QUANTUM), plan[0].to.clone())];
        assert!(plan_selection_repoints(
            &records,
            &moved,
            &[&set, &web],
            OFF,
            &prefs(),
            undecided()
        )
        .is_empty());
    }

    /// Rule 41: a film's slot on its copy inside a set moves off it onto a better single-film copy.
    /// Only that film's slot moves: the set's other film keeps its slot on the set.
    #[test]
    fn off_a_set_onto_a_better_single_copy() {
        let remux_path = "Quantum.of.Solace.2008.1080p.REMUX.mkv";
        let (set_record, set) = bond_set();
        let (remux_record, remux) = quantum("remux", remux_path, q(1080, 8_000, 1));
        let records = vec![set_record, remux_record];
        let on_set = vec![
            (movie_slot(QUANTUM), sel("bond", SET_QUANTUM)),
            (movie_slot(SKYFALL), sel("bond", SET_SKYFALL)),
        ];
        let plan = plan_selection_repoints(
            &records,
            &on_set,
            &[&set, &remux],
            OFF,
            &prefs(),
            undecided(),
        );
        assert_eq!(
            plan,
            vec![SlotRepoint {
                slot: movie_slot(QUANTUM),
                from: sel("bond", SET_QUANTUM),
                to: sel("remux", remux_path),
            }]
        );
        let moved = vec![(movie_slot(QUANTUM), plan[0].to.clone()), on_set[1].clone()];
        assert!(plan_selection_repoints(
            &records,
            &moved,
            &[&set, &remux],
            OFF,
            &prefs(),
            undecided()
        )
        .is_empty());
    }

    /// A film's slot the planner writes names the film's own copy in the torrent, never the
    /// torrent's largest file, which in a set is another film's. When the listing no longer shows
    /// the film's copy, the set is no candidate: no other file of it stands in for the copy.
    #[test]
    fn a_film_slot_always_names_the_films_own_file_in_the_torrent() {
        let web_path = "Quantum.of.Solace.2008.1080p.WEB.mkv";
        // Too small to count as feature films, so only the placements tell the films apart.
        let set_listing_quantum = |selected: u32| {
            let (record, mut set) = read_torrent(
                "bond",
                bond_films(),
                vec![
                    rated(film_file(SET_SKYFALL, 9_000, SKYFALL), q(1080, 6_000, 1)),
                    rated(film_file(SET_QUANTUM, 7_000, QUANTUM), q(1080, 6_000, 1)),
                ],
            );
            set.files[1].selected = selected;
            (record, set)
        };
        let (web_record, web) = quantum("web", web_path, q(1080, 3_000, 1));
        let on_web = vec![(movie_slot(QUANTUM), sel("web", web_path))];

        let (set_record, set) = set_listing_quantum(1);
        let records = vec![set_record, web_record.clone()];
        let to: Vec<SelectionEntry> =
            plan_selection_repoints(&records, &on_web, &[&set, &web], OFF, &prefs(), undecided())
                .into_iter()
                .map(|r| r.to)
                .collect();
        assert_eq!(to, vec![sel("bond", SET_QUANTUM)]);

        let (set_record, unlisted) = set_listing_quantum(0);
        let records = vec![set_record, web_record];
        assert!(
            plan_selection_repoints(
                &records,
                &on_web,
                &[&unlisted, &web],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "Skyfall's file never stands in for Quantum of Solace's"
        );
    }

    /// A film's copy inside a set is ranked by its own file, not by the set's largest file, which
    /// is another film's. That holds for a candidate, and for the copy a slot on the set serves:
    /// the film's copy, whatever file of the set the slot names.
    #[test]
    fn the_rank_of_a_film_in_a_set_is_its_own_files_and_not_the_largest_files() {
        let uhd_quantum = "Bond/Quantum.of.Solace.2008.2160p.REMUX.mkv";
        let web_skyfall = "Bond/Skyfall.2012.720p.WEB.mkv";
        let bluray_path = "Quantum.of.Solace.2008.1080p.BluRay.mkv";
        let (bluray_record, bluray) = quantum("bluray", bluray_path, q(1080, 6_000, 1));
        let on_bluray = vec![(movie_slot(QUANTUM), sel("bluray", bluray_path))];

        // Skyfall's larger file is a 720p WEB copy, Quantum of Solace's a 2160p REMUX.
        let (set_record, set) = read_torrent(
            "bond",
            bond_films(),
            vec![
                rated(film_file(web_skyfall, 9_000, SKYFALL), q(720, 3_000, 1)),
                rated(film_file(uhd_quantum, 7_000, QUANTUM), q(2160, 8_000, 1)),
            ],
        );
        let records = vec![set_record, bluray_record.clone()];
        let to: Vec<SelectionEntry> = plan_selection_repoints(
            &records,
            &on_bluray,
            &[&set, &bluray],
            OFF,
            &prefs(),
            undecided(),
        )
        .into_iter()
        .map(|r| r.to)
        .collect();
        assert_eq!(to, vec![sel("bond", uhd_quantum)]);
        let naming_skyfall = vec![(movie_slot(QUANTUM), sel("bond", web_skyfall))];
        assert!(
            plan_selection_repoints(
                &records,
                &naming_skyfall,
                &[&set, &bluray],
                OFF,
                &prefs(),
                undecided()
            )
            .is_empty(),
            "the slot serves the 2160p copy, which the 1080p single does not beat"
        );

        // Skyfall's larger 2160p REMUX does not lift a 720p copy of Quantum of Solace.
        let (set_record, set) = read_torrent(
            "bond",
            bond_films(),
            vec![
                rated(
                    film_file("Bond/Skyfall.2012.2160p.REMUX.mkv", 9_000, SKYFALL),
                    q(2160, 8_000, 1),
                ),
                rated(
                    film_file("Bond/Quantum.of.Solace.2008.720p.WEB.mkv", 7_000, QUANTUM),
                    q(720, 3_000, 1),
                ),
            ],
        );
        let records = vec![set_record, bluray_record];
        assert!(plan_selection_repoints(
            &records,
            &on_bluray,
            &[&set, &bluray],
            OFF,
            &prefs(),
            undecided()
        )
        .is_empty());
    }

    // ── what an admin decided: picks and turned-away releases ─────────────────────────────────

    /// `hash` turned away for the episode `(season, episode)` of the show 7.
    fn for_episode(hash: &str, season: u32, episode: u32) -> crate::turned_away::TurnedAwayRow {
        crate::turned_away::fixtures::row(
            hash,
            crate::turned_away::fixtures::episode(7, season, episode),
            vec![],
            1,
        )
    }

    /// The records of a film's two copies, their torrents in the listing, and the slots.
    type FilmHeldTwice = (
        Vec<(String, TorrentRecord)>,
        [TorrentInfo; 2],
        Vec<(String, SelectionEntry)>,
    );

    /// The film 5 held as `low` at 720p WEB and as `uhd` at 2160p REMUX, and the slot on `on`.
    fn film_held_low_and_uhd(on: &str) -> FilmHeldTwice {
        let owned = vec![
            (
                "low".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(720, 3_000, 1)),
            ),
            (
                "uhd".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(2160, 8_000, 1)),
            ),
        ];
        let low = info("low", &[("Film.720p.WEB.mkv", 3)]);
        let uhd = info("uhd", &[("Film.2160p.REMUX.mkv", 9)]);
        let path = if on == "low" {
            "Film.720p.WEB.mkv"
        } else {
            "Film.2160p.REMUX.mkv"
        };
        let selection = vec![(movie_slot(5), sel(on, path))];
        (records(&owned, &[&low, &uhd]), [low, uhd], selection)
    }

    /// [`plan_selection_repoints`] of [`film_held_low_and_uhd`] under `tables`.
    fn film_repoints(on: &str, tables: &DecidedTables) -> Vec<SlotRepoint> {
        let (records, [low, uhd], selection) = film_held_low_and_uhd(on);
        plan_selection_repoints(
            &records,
            &selection,
            &[&low, &uhd],
            OFF,
            &prefs(),
            tables.decided(),
        )
    }

    /// Rule 18: a slot a pick holds is never moved, though a better copy is present.
    #[test]
    fn a_picked_slot_is_never_moved() {
        assert_eq!(
            film_repoints("low", &DecidedTables::default()).len(),
            1,
            "without the pick the slot moves to the 2160p copy"
        );
        let picked = decided(vec![], vec![(movie_slot(5), "LOW")], &[]);
        assert!(film_repoints("low", &picked).is_empty());
    }

    /// A mark that names another hash than the slot's is dead: the slot moves as it would without
    /// it.
    #[test]
    fn a_slot_whose_mark_is_dead_moves_as_today() {
        let dead = decided(vec![], vec![(movie_slot(5), "gone")], &[]);
        let plan = film_repoints("low", &dead);
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0].to.hash, "uhd");
    }

    /// Rule 29: no slot moves onto a copy turned away for it, and none is created on one.
    #[test]
    fn no_slot_moves_onto_a_turned_away_copy() {
        let turned = decided(vec![whole("uhd")], vec![], &[]);
        assert!(film_repoints("low", &turned).is_empty());

        // An episode two copies supply and no slot covers gets its slot on the copy that is not
        // turned away for it, and a copy turned away for another episode is still one of this.
        let owned = vec![
            (
                "web".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(720, 3_000, 1)),
            ),
            (
                "uhd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(2160, 8_000, 1)),
            ),
        ];
        let web = info(
            "web",
            &[("W/Show.S01E01.720p.mkv", 3), ("W/Show.S01E02.720p.mkv", 3)],
        );
        let uhd = info(
            "uhd",
            &[
                ("U/Show.S01E01.2160p.mkv", 9),
                ("U/Show.S01E02.2160p.mkv", 9),
            ],
        );
        let records = records(&owned, &[&web, &uhd]);
        let turned = decided(vec![for_episode("uhd", 1, 1)], vec![], &[]);
        assert_eq!(
            plan_missing_episode_slots(
                &records,
                &[],
                &[&web, &uhd],
                OFF,
                &prefs(),
                turned.decided()
            ),
            vec![
                SlotCreation {
                    slot: episode_slot(7, 1, 1),
                    to: sel("web", "W/Show.S01E01.720p.mkv"),
                },
                SlotCreation {
                    slot: episode_slot(7, 1, 2),
                    to: sel("uhd", "U/Show.S01E02.2160p.mkv"),
                },
            ]
        );
        let both = decided(vec![whole("uhd"), whole("web")], vec![], &[]);
        assert!(plan_missing_episode_slots(
            &records,
            &[],
            &[&web, &uhd],
            OFF,
            &prefs(),
            both.decided()
        )
        .is_empty());
    }

    /// Rule 25: a slot a copy turned away for it serves moves to any other copy, a worse one too,
    /// one slot at a time, and the slots the copy is not turned away for stay.
    #[test]
    fn a_slot_served_by_a_turned_away_copy_moves_to_any_other_copy() {
        let turned = decided(vec![whole("uhd")], vec![], &[]);
        assert_eq!(
            film_repoints("uhd", &turned),
            vec![SlotRepoint {
                slot: movie_slot(5),
                from: sel("uhd", "Film.2160p.REMUX.mkv"),
                to: sel("low", "Film.720p.WEB.mkv"),
            }]
        );
        assert!(
            film_repoints("low", &turned).is_empty(),
            "once moved it stays"
        );

        let owned = vec![
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(2160, 8_000, 1)),
            ),
            (
                "single".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(720, 3_000, 1)),
            ),
        ];
        let pack = info(
            "pack",
            &[
                ("P/Show.S01E01.2160p.mkv", 9),
                ("P/Show.S01E02.2160p.mkv", 9),
            ],
        );
        let single = info("single", &[("Show.S01E01.720p.mkv", 3)]);
        let selection = vec![
            (
                episode_slot(7, 1, 1),
                sel("pack", "P/Show.S01E01.2160p.mkv"),
            ),
            (
                episode_slot(7, 1, 2),
                sel("pack", "P/Show.S01E02.2160p.mkv"),
            ),
        ];
        let records = records(&owned, &[&pack, &single]);
        let turned = decided(vec![for_episode("pack", 1, 1)], vec![], &[]);
        assert_eq!(
            plan_selection_repoints(
                &records,
                &selection,
                &[&pack, &single],
                OFF,
                &prefs(),
                turned.decided()
            ),
            vec![SlotRepoint {
                slot: episode_slot(7, 1, 1),
                from: sel("pack", "P/Show.S01E01.2160p.mkv"),
                to: sel("single", "Show.S01E01.720p.mkv"),
            }]
        );
    }

    /// Rule 25: a slot only a turned-away copy can serve stays on it, and so does one whose every
    /// other copy is turned away too.
    #[test]
    fn a_slot_a_turned_away_copy_alone_can_serve_stays() {
        let owned = vec![(
            "uhd".to_string(),
            rec(MediaKind::Movie, 5, vec![], q(2160, 8_000, 1)),
        )];
        let uhd = info("uhd", &[("Film.2160p.REMUX.mkv", 9)]);
        let selection = vec![(movie_slot(5), sel("uhd", "Film.2160p.REMUX.mkv"))];
        let turned = decided(vec![whole("uhd")], vec![], &[]);
        assert!(plan_selection_repoints(
            &records(&owned, &[&uhd]),
            &selection,
            &[&uhd],
            OFF,
            &prefs(),
            turned.decided()
        )
        .is_empty());
        let both = decided(vec![whole("uhd"), whole("low")], vec![], &[]);
        assert!(film_repoints("uhd", &both).is_empty());
    }

    /// Decision 20: an open pick's copy takes no slot, and a slot it serves stays, until the pick
    /// job swaps it in.
    #[test]
    fn an_open_pick_s_copy_is_left_to_the_pick_job() {
        let open_uhd = decided(vec![], vec![], &["uhd"]);
        assert!(film_repoints("low", &open_uhd).is_empty());
        let open_low = decided(vec![], vec![], &["low"]);
        assert!(film_repoints("low", &open_low).is_empty());
    }

    /// Rule 18 through the store: a live mark keeps the slot on its copy.
    #[tokio::test]
    async fn the_executor_keeps_a_picked_slot() {
        let (store, current) = better_copy_fixture().await;
        store
            .put_slot_picks(vec![(episode_slot(7, 1, 1), mark("pack"))])
            .await
            .unwrap();
        let idle = ReadActivity::without_startup_grace();
        let moved = repoint_to_better_copies(
            &store,
            &idle,
            Duration::from_secs(300),
            &HashSet::new(),
            &current,
            OFF,
            &prefs(),
        )
        .await;
        assert_eq!(moved, 0);
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("pack", "Show.S01E01.BluRay.mkv"))
        );
    }

    /// Rule 21 of the numbering design: a slot a stopgap holds, a copy picked above the cap, stays
    /// on it as on any pick, though a better copy is present.
    #[tokio::test]
    async fn the_repoint_keeps_a_stopgap_in_its_slot() {
        let (store, current) = better_copy_fixture().await;
        store
            .put_slot_picks(vec![(
                episode_slot(7, 1, 1),
                crate::picking::SlotPick {
                    over_the_cap: true,
                    ..mark("pack")
                },
            )])
            .await
            .unwrap();
        let idle = ReadActivity::without_startup_grace();
        let moved = repoint_to_better_copies(
            &store,
            &idle,
            Duration::from_secs(300),
            &HashSet::new(),
            &current,
            OFF,
            &prefs(),
        )
        .await;
        assert_eq!(moved, 0);
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("pack", "Show.S01E01.BluRay.mkv"))
        );
    }

    /// Carried item 4 of the releases plan: a pick swapped in on the very entry a repoint was
    /// planned from, after the repoint read the marks, holds its slot; a pick the plan saw on a copy
    /// turned away for the slot does not.
    #[tokio::test]
    async fn a_repoint_planned_before_a_pick_leaves_the_slot_to_it() {
        let slot = episode_slot(7, 1, 1);
        let plan = vec![SlotRepoint {
            slot: slot.clone(),
            from: sel("pack", "Show.S01E01.BluRay.mkv"),
            to: sel("remux", "Show.S01E01.REMUX.mkv"),
        }];
        let (store, _) = better_copy_fixture().await;
        // The plan read no mark; the pick job then marked the slot on the copy it already names.
        let read_before = DecidedTables::default();
        store
            .put_slot_picks(vec![(slot.clone(), mark("pack"))])
            .await
            .unwrap();
        assert_eq!(
            write_repoints(&store, &plan, read_before.decided()).await,
            0
        );
        assert_eq!(
            store.get_selection(slot.clone()).await.unwrap().hash,
            "pack"
        );

        // A plan that saw the pick, on a copy turned away for the slot, moves the slot off it.
        let seen = decided(vec![whole("pack")], vec![(slot.clone(), "pack")], &[]);
        assert_eq!(write_repoints(&store, &plan, seen.decided()).await, 1);
        assert_eq!(store.get_selection(slot).await.unwrap().hash, "remux");
    }

    /// Decision 11: a pass that cannot read the turned-away releases, the marks or the pick
    /// requests moves and creates no slot that tick, and says so at warn.
    #[tokio::test]
    async fn the_executor_moves_no_slot_while_a_decided_table_cannot_be_read() {
        for table in ["turned_away", "slot_picks", "pick_requests"] {
            let (store, current) = better_copy_fixture().await;
            store.make_json_table_unreadable(table);
            let idle = ReadActivity::without_startup_grace();
            let (moved, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                repoint_to_better_copies(
                    &store,
                    &idle,
                    Duration::from_secs(300),
                    &HashSet::new(),
                    &current,
                    OFF,
                    &prefs(),
                ),
            )
            .await;
            assert_eq!(moved, 0, "{table}");
            assert_eq!(
                store.get_selection(episode_slot(7, 1, 1)).await,
                Some(sel("pack", "Show.S01E01.BluRay.mkv")),
                "{table}"
            );
            assert!(
                logs.contains("selection: the turned-away releases or the picks could not be read"),
                "{table}: {logs}"
            );
        }
    }
}
