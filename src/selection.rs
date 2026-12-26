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
//! ranked by its best file). Before quality it asks what the languages of the two files count as
//! ([`crate::languages::takes_slot`]), and a film without a slot gets one when the copy the VFS
//! would show has the wrong sound or is of a kind an admin ruled out. The copies are read from the
//! torrents' records, file by file, so a movie slot moves onto a film's copy inside a set of
//! several films, and off one, like any other.

use crate::languages::{Judged, Standing};
use crate::points;
use crate::rd_client::TorrentInfo;
use crate::read_activity::ReadActivity;
use crate::release::QualitySummary;
use crate::short_hash;
use crate::store::{OwnedStatus, SelectionEntry, Store};
use crate::torrents::{FileRecord, Placement, TitleCopy, TorrentRecord};
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{debug, info, warn};

/// What comes before quality wherever copies are compared. What an admin decided (rules 18, 25 and
/// 29 of the releases design): the releases turned away, the live pick marks by slot (a mark is
/// live while its slot names its hash, `Store::try_live_slot_picks`), and the lowercased hashes of
/// the picks still open, requested and not yet swapped in or failed. And what the sound and
/// subtitles of each file count as, with the files an admin keeps (`judged`, rules 16 to 23 and 34
/// of the unread-files design). [`DecidedTables::read`] reads it all.
#[derive(Clone, Copy)]
pub(crate) struct Decided<'a> {
    pub turned_away: &'a crate::turned_away::TurnedAway,
    pub picks: &'a HashMap<String, crate::picking::SlotPick>,
    pub void_picks: &'a HashSet<String>,
    pub open_picks: &'a HashSet<String>,
    pub judged: &'a Judged,
    /// [`DecidedTables::settling`], [`DecidedTables::names`] and [`DecidedTables::corrections`].
    settling: bool,
    names: Option<crate::vfs::EpisodeNames>,
    corrections: &'a crate::corrections::AllCorrections,
}

impl<'a> Decided<'a> {
    /// The same decisions, with files that count as `judged` says.
    pub(crate) fn with_files_as(self, judged: &'a Judged) -> Decided<'a> {
        Decided { judged, ..self }
    }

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

    /// Whether a live mark on `slot` is known, which a move off the copy `hash` may write over: one
    /// that names it, or one that holds nothing because the file has the wrong sound.
    fn may_write_over_the_pick(&self, slot: &str, hash: &str) -> bool {
        self.picked(slot, hash) || self.void_picks.contains(slot)
    }

    /// Whether the tree is known to show the files `a` and `b` of a show, both in the torrent
    /// `torrent`, under one name ([`crate::vfs::share_a_name`]).
    fn share_a_name(&self, torrent: &TorrentInfo, a: &FileRecord, b: &FileRecord) -> bool {
        let of_it = self.corrections.of(&torrent.hash);
        let corrected = if of_it.is_empty() {
            HashMap::new()
        } else {
            crate::corrections::by_listed_path(of_it, torrent)
        };
        let told = |file: &FileRecord| corrected.contains_key(&file.path);
        (self.names)
            .is_some_and(|names| crate::vfs::share_a_name(names, (a, told(a)), (b, told(b))))
    }

    /// Whether the copy `hash` belongs to a pick still open.
    pub(crate) fn open(&self, hash: &str) -> bool {
        self.open_picks.contains(&hash.to_ascii_lowercase())
    }
}

/// Why nothing moves or goes while [`DecidedTables::settling`], for a log line or a reason to wait.
pub(crate) const SETTLING: &str = "a language setting or the points changed less than a day ago";

/// The tables behind a [`Decided`], read once for a pass.
#[derive(Debug, Clone, Default)]
pub(crate) struct DecidedTables {
    pub turned_away: crate::turned_away::TurnedAway,
    pub picks: HashMap<String, crate::picking::SlotPick>,
    /// The slots whose live mark is not in `picks`, because the picked file has the wrong sound.
    pub void_picks: HashSet<String>,
    pub open_picks: HashSet<String>,
    pub judged: Judged,
    /// The day after a language setting or the points changed is still running, in which no slot
    /// moves and no copy is removed (rule 14 of the unread-files design, rule 27 of the points
    /// design; [`crate::store::SettingChanges::settling`]).
    pub settling: bool,
    /// When a language setting last changed ([`Store::languages_changed_at`]). A change of the
    /// points is none of a language.
    pub languages_changed_at: Option<u64>,
    /// When the points last changed ([`Store::points_changed_at`]).
    pub points_changed_at: Option<u64>,
    /// The naming the tree serves episodes in, which says whether two files share a name. `None`
    /// when that is not recorded or could not be read, and then none are known to.
    pub names: Option<crate::vfs::EpisodeNames>,
    /// What a person said the files of each release are, which can change the name of one.
    pub corrections: crate::corrections::AllCorrections,
}

impl DecidedTables {
    /// Read the turned-away releases, the live pick marks and the pick requests, and judge the
    /// files of `records`, the torrent records as just read, under `prefs` at `now`. A pick is open
    /// while its request has not failed: its copy, once in the library, is left alone until the
    /// pick job swaps it in (decision 20 of the releases plan). Any read that fails as a whole
    /// fails the call, and the caller then moves and removes nothing (decision 11). That holds for
    /// the stored readings too: without its reading a copy DMM fetched would count as one that
    /// passed (rule 11 of the unread-files design).
    pub(crate) async fn read(
        store: &Store,
        records: &[(String, TorrentRecord)],
        prefs: &crate::config::QualityPrefs,
        now: u64,
    ) -> Result<Self, crate::error::AppError> {
        let open_picks = store
            .try_pick_requests()
            .await?
            .into_iter()
            .filter(|req| !matches!(req.state, crate::picking::PickState::Failed { .. }))
            .map(|req| req.hash.to_ascii_lowercase())
            .collect();
        Ok(DecidedTables {
            open_picks,
            ..Self::read_all_but_open_picks(store, records, prefs, now).await?
        })
    }

    /// [`Self::read`] without the picks still open, for a caller that asks nothing of them.
    pub(crate) async fn read_all_but_open_picks(
        store: &Store,
        records: &[(String, TorrentRecord)],
        prefs: &crate::config::QualityPrefs,
        now: u64,
    ) -> Result<Self, crate::error::AppError> {
        let turned_away = store.try_turned_away().await?;
        let mut picks = store.try_live_slot_picks().await?;
        let keeps = store.try_all_keeps().await?;
        let changes = store.setting_changes().await?;
        let judged =
            Judged::of(records, &store.try_all_readings().await?, &keeps, prefs).settled_at(now);
        // A pick does not hold a slot whose file has the wrong sound (rule 22 of the unread-files
        // design), so no reader of the marks sees its mark. In the day after a language setting
        // changed it still does, since the change may be put back. The points say nothing of a
        // file's sound, so a change of theirs leaves the mark as void as it was.
        let selection = store.try_all_selection().await?;
        let mut void_picks = HashSet::new();
        if !picks.is_empty() && !crate::languages::settling(changes.languages, now) {
            for (slot, entry) in &selection {
                if picks.contains_key(slot) && serves_wrong_sound(records, &judged, slot, entry) {
                    picks.remove(slot);
                    void_picks.insert(slot.clone());
                }
            }
        }
        let corrections = store.try_all_corrections().await?;
        let mut tables = DecidedTables {
            turned_away,
            picks,
            void_picks,
            open_picks: HashSet::new(),
            judged: judged.with_corrections(records, &corrections),
            settling: changes.settling(now),
            languages_changed_at: changes.languages,
            points_changed_at: changes.points,
            names: store.served_episode_names().await,
            corrections,
        };
        tables.know_slots(&selection);
        Ok(tables)
    }

    /// The tables, borrowed for the planners.
    pub(crate) fn decided(&self) -> Decided<'_> {
        Decided {
            turned_away: &self.turned_away,
            picks: &self.picks,
            void_picks: &self.void_picks,
            open_picks: &self.open_picks,
            judged: &self.judged,
            settling: self.settling,
            names: self.names,
            corrections: &self.corrections,
        }
    }

    /// Have `judged` know the slots of `selection`, so that a torrent that holds an episode twice is
    /// judged by the file its slot names ([`episode_file`]), and what an admin decided of each.
    pub(crate) fn know_slots(&mut self, selection: &[(String, SelectionEntry)]) {
        let judged = std::mem::take(&mut self.judged);
        let decided = self.decided();
        let stays = |slot: &str, hash: &str| {
            let refused =
                parse_slot(slot).is_some_and(|key| decided.refuses(hash, key.tmdb, key.episode));
            refused || decided.open(hash)
        };
        let judged = judged.with_slots(selection, stays);
        self.judged = judged;
    }
}

/// Whether the file `entry` serves for `slot` has the wrong sound: the film's copy in the entry's
/// torrent, whatever file the entry names, or the episode's file it names.
fn serves_wrong_sound(
    records: &[(String, TorrentRecord)],
    judged: &Judged,
    slot: &str,
    entry: &SelectionEntry,
) -> bool {
    let Some(key) = parse_slot(slot) else {
        return false;
    };
    let film_copy = || {
        records
            .iter()
            .find(|(hash, _)| hash.eq_ignore_ascii_case(&entry.hash))
            .and_then(|(_, rec)| rec.film_copy(key.tmdb))
    };
    let path = match key.is_movie.then(film_copy).flatten() {
        Some(copy) => copy.path.as_str(),
        None => entry.file_path.as_str(),
    };
    judged.standing(&entry.hash, path, slot) == Standing::WrongSound
}

/// One planned slot change: `slot` moves from `from` (what it serves now) to `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotRepoint {
    pub slot: String,
    pub from: SelectionEntry,
    pub to: SelectionEntry,
}

/// PURE planner. For every `selection` slot that serves a present, `Verified` copy, find the best
/// OTHER present `Verified` copy of the same title that supplies the slot, or the best other file
/// the same torrent holds of the episode (ruling 114 of the points plan), and plan a repoint when
/// the rank of the file that copy would serve is STRICTLY higher than the rank of the file the slot
/// serves now. The copies come from `records` ([`servable_copies`]): a record only shown, one whose
/// files are unread and one whose torrent is not in `present` (the provider listing's identified
/// torrents with their files) give none. A copy supplies an episode with each file its record
/// places on that episode as the FIRST one the file carries ([`FileIndex`]), so a
/// multi-episode file is not a target for its later episodes (conservative: the VFS keeps such a
/// file visible while any slot selects it), unless the slot's file has the wrong sound: the
/// largest file without it that carries the episode after another is then a candidate too (ruling
/// Y of the unread-files plan). A file the torrent places on another show never supplies it. A copy
/// supplies a movie with the film's copy in its torrent ([`TorrentRecord::film_copy`]), inside a set of several films too (rule 41), and the slot then
/// names that file, never the torrent's largest, which in a set can be another film's. Either file
/// must be one the listing shows (`vfs::emittable_video_files`). Both are ranked per served file
/// ([`served_quality`]): that file's own quality (rule 4, as dedup ranks it, `tasks::plan_dedup`)
/// by the points of its kinds ([`points::rank`]), its resolution and source capped by what the
/// file's own name tags, else its nearest directory that tags one, and counted checked only for an
/// MKV/MP4 file, so a pack whose files all carry the quality it was fetched at never takes a slot
/// with a worse file, whether the file's name or its season folder shows that. A slot stays while
/// either file still has to be read for its picture (rule 19 of the points design), and between
/// copies of equal rank, so equal copies never churn it. A movie slot is ranked by the film's
/// copy in the slot's torrent, which the VFS serves whatever file the slot names, and an episode
/// slot by the file it names. Among several better copies the highest rank wins, then the smallest
/// hash. A slot whose served copy is absent, unsettled, unowned or unread is left alone (the VFS
/// already falls back for a stale slot), and this planner creates no slot
/// ([`plan_missing_episode_slots`] does).
/// Between the files of the slot's own torrent [`FileChoice::moves_to`] decides, which also gives
/// two versions of a double episode as targets for each of its episodes and moves their slots
/// together. A slot on a clip ([`files_by_episode`]) goes back to the episode's own file.
/// One exception keeps the planner from undoing the upgrade engine: a slot serving a checked copy
/// moves onto an unchecked one only when its resolution has more points ([`points::takes_slot`]).
/// And a copy tagged only with other audio languages never takes a slot:
/// `release::wrong_audio_language` on the copy's torrent name, file name and the directories above
/// the file (a pack may tag a season's language on its folder only), under `prefs` with
/// `AUDIO_LANGUAGE` resolved against the title's recorded languages (the served record's, else any
/// owned record of the title's) — the test the upgrade engine applies before it stages a release,
/// and dedup before it counts one copy as making another redundant ([`copy_tags_wrong_audio`]).
/// No fetch checked a mirror copy, so a better-ranked wrong-language copy would otherwise take
/// every slot it provides. Under the default `AUDIO_LANGUAGE=original` the test is inert for a title
/// with no recorded language, as it is for acquisition; an explicit `AUDIO_LANGUAGE` applies it to
/// every title.
/// What an admin decided (`decided`) comes before rank. A slot whose live mark names the copy it
/// serves stays (rule 18 of the releases design). A copy turned away for a slot ranks below every
/// other copy of it (rule 25): it is never a candidate, and a slot it serves moves to the best
/// other copy, a worse one too, with only the audio-language filter applied, so a slot only
/// turned-away copies can serve stays. A mark on a copy turned away for its slot holds
/// nothing. An open pick's copy is the pick job's to swap in: it is no candidate, and a slot it
/// serves stays.
/// The languages of the two files come next ([`crate::languages::takes_slot`], rules 16, 17 and 34
/// of the unread-files design). A kept file takes its slot from any other, a picked one too, and
/// gives it to none. A slot whose file has the wrong sound moves to any copy that has not, a worse
/// one too, and no slot moves onto the wrong sound except off a turned-away copy. A file nobody has
/// read takes no slot from a checked one. Quality is judged with each file's `unverified` mark as
/// its tracks set it ([`Judged::as_judged`]), and the audio-language test is not asked of a file
/// whose tracks state a wanted language.
/// Every repoint moves a slot strictly up, from a turned-away copy to one with the wrong sound, to
/// any other, to a kept one, and to a higher rank among those others, so repeated passes converge.
pub(crate) fn plan_selection_repoints(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    prefs: &crate::config::QualityPrefs,
    decided: Decided<'_>,
) -> Vec<SlotRepoint> {
    let present_by_hash: HashMap<String, &TorrentInfo> = present
        .iter()
        .map(|t| (t.hash.to_ascii_lowercase(), *t))
        .collect();
    let records = &decided.judged.all_as_judged(records);
    let by_title = servable_copies(records, &present_by_hash, decided.judged);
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
        // An episode held once has nothing to move to (skip the lookups below).
        let held_twice = cur.holds_twice(episode);
        if !held_twice && group.iter().all(|c| c.hash == current) {
            continue;
        }
        // An open pick's copy is the pick job's to swap in (decision 20 of the releases plan).
        if decided.open(&current) {
            continue;
        }
        // A copy turned away for the slot ranks below every other copy of it (rule 25 of the
        // releases design), so any other copy takes the slot. Otherwise a live mark on the slot
        // keeps it where it is (rule 18), unless another file is kept for the slot: a pick that was
        // turned away after it was made no longer holds its slot.
        let cur_refused = decided.refuses(&current, tmdb, episode);
        let picked = !cur_refused && decided.picked(slot, &current);
        // What the slot serves: a film's copy in the slot's torrent, which the VFS serves whatever
        // file the slot names, or the episode file the slot names, each at its own quality (rule
        // 4). A slot naming a file the record does not place on the show reads the copy's.
        let (served, recorded) = if is_movie {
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
        let cur_quality = served_quality(recorded, served);
        let cur_standing = decided.judged.standing(&current, served, slot);
        // The title's audio requirement, resolved as acquisition resolves it: from the served
        // copy's languages, else from any copy of the title that has them.
        let audio = title_audio_prefs(
            prefs,
            &cur.copy.request,
            title_langs.get(&(is_movie, tmdb)).copied(),
        );
        // Between the files of the torrent the slot names, what moves together is decided in one
        // place, which dedup and the upgrade pass ask too. It knows no file the record does not
        // place on the episode.
        let within = episode.and_then(|ep| {
            let choice = cur.choice(prefs);
            let named = choice.slots_file(ep)?;
            Some((named.too_small_to_serve, choice.moves_to(ep)))
        });
        // The slot names a file that is too small to serve. The episode's own file then goes
        // before it whatever holds the slot, and any copy of another torrent does unless a pick
        // holds it.
        let on_a_clip = matches!(within, Some((true, _)));
        // Whether a file outranks the served one is asked only when neither's sound decides it. A
        // slot served by a copy turned away for it outranks no other copy.
        let taking = |c: &ServableCopy, file: &FileRecord| {
            let standing = decided.judged.standing(&c.hash, &file.path, slot);
            if cur_refused || (on_a_clip && !picked) {
                Some(true)
            } else if picked && c.hash != current && standing != Standing::Kept {
                Some(false)
            } else {
                crate::languages::takes_slot(standing, cur_standing)
            }
        };
        // A file with the wrong sound gives its slot to a file that carries the episode after
        // another too (ruling Y of the unread-files plan).
        let later_too = cur_standing == Standing::WrongSound;
        // Nothing is made of the points of a torrent's file while another of its files of the
        // episode is still to be read (ruling 114 of the points plan).
        let unread = |c: &ServableCopy| {
            c.holds_twice(episode) && c.serving(episode, prefs).is_some_and(|s| s.unread)
        };
        let cur_unread = unread(cur);
        let candidates: Vec<Candidate> = group
            .iter()
            .filter(|c| {
                let is_refused = || decided.refuses(&c.hash, tmdb, episode);
                (c.hash != current || held_twice)
                    && !decided.open(&c.hash)
                    && ((on_a_clip && c.hash == current) || !is_refused())
            })
            .flat_map(|c| {
                let files: Vec<&FileRecord> = match &within {
                    Some((_, within)) if c.hash == current => within.clone(),
                    _ => {
                        let choice = c.choice(prefs);
                        let of_it = c.files().files_for(episode, later_too);
                        let may_come = |file: &&'_ FileRecord| {
                            episode.is_none_or(|ep| choice.is_the_version_served(ep, file))
                        };
                        of_it.filter(may_come).collect()
                    }
                };
                files.into_iter().map(move |file| (c, file))
            })
            .filter(|(c, file)| c.hash != current || file.path != served)
            .filter_map(|(c, file)| {
                let decided_already = within.is_some() && c.hash == current;
                let takes = if decided_already {
                    Some(true)
                } else {
                    taking(c, file)
                };
                if takes == Some(false) {
                    return None;
                }
                let candidate = Candidate::of(c, file, slot, prefs);
                takes
                    .unwrap_or_else(|| {
                        let new = candidate.quality.as_ref();
                        !cur_unread
                            && points::takes_slot(new, cur_quality.as_ref(), prefs)
                            && !unread(c)
                    })
                    .then_some(candidate)
            })
            .collect();
        let (may_serve, last): (Vec<_>, Vec<_>) =
            candidates
                .into_iter()
                .partition(|c| match c.copy.hash == current {
                    true => c.may_serve_in_its_torrent() && !cur_refused,
                    false => c.may_serve(&audio),
                });
        // With no other copy the episode goes before a clip about it, though it is a dub or the
        // torrent was turned away.
        let beside_the_clip = || {
            let own = last.into_iter().filter(|c| c.copy.hash == current);
            on_a_clip.then(|| best_of(own.collect())).flatten()
        };
        if let Some(best) = best_of(may_serve).or_else(beside_the_clip) {
            out.push(SlotRepoint {
                slot: slot.clone(),
                from: entry.clone(),
                to: best.entry(),
            });
        }
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    out
}

/// A copy that could take a slot, with the file it would serve it from.
struct Candidate<'c, 'a> {
    copy: &'c ServableCopy<'a>,
    file: &'a FileRecord,
    /// The [`served_quality`] of `file`.
    quality: Option<QualitySummary>,
    /// The rank of that quality.
    rank: points::Rank,
    /// What `file` counts as for the slot.
    standing: Standing,
}

impl<'c, 'a> Candidate<'c, 'a> {
    fn of(
        copy: &'c ServableCopy<'a>,
        file: &'a FileRecord,
        slot: &str,
        prefs: &crate::config::QualityPrefs,
    ) -> Self {
        let quality = served_quality(file.quality.as_ref(), &file.path);
        Candidate {
            copy,
            file,
            rank: points::rank(quality.as_ref(), prefs),
            quality,
            standing: copy.judged.standing(&copy.hash, &file.path, slot),
        }
    }

    /// Whether the copy may take a slot at all: its name does not say it is in other languages than
    /// `audio`. The name is not asked of a file whose tracks state a wanted language, nor of one
    /// known to have the wrong sound, which only serves a slot nothing better can. A kept file may
    /// take any slot.
    fn may_serve(&self, audio: &crate::config::QualityPrefs) -> bool {
        matches!(self.standing, Standing::Kept | Standing::WrongSound) || !self.is_a_dub(audio)
    }

    /// [`Self::may_serve`] in place of another file of its torrent: the release's name speaks for
    /// both, so only the file's own path is asked.
    fn may_serve_in_its_torrent(&self) -> bool {
        let copy = self.copy;
        matches!(self.standing, Standing::Kept | Standing::WrongSound)
            || !(copy.judged).is_a_dub_by_its_path(&copy.hash, &self.file.path)
    }

    /// Whether the file is a dub by its name ([`copy_tags_wrong_audio`]), which its tracks do not
    /// answer.
    fn is_a_dub(&self, audio: &crate::config::QualityPrefs) -> bool {
        let copy = self.copy;
        !copy.judged.states_the_language(&copy.hash, &self.file.path)
            && copy_tags_wrong_audio(copy.torrent, &self.file.path, audio)
    }

    fn entry(&self) -> SelectionEntry {
        SelectionEntry {
            hash: self.copy.hash.clone(),
            file_path: self.file.path.clone(),
        }
    }

    /// Its place among the candidates for a slot (rule 17 of the unread-files design): a kept file
    /// goes before any other, and one with the wrong sound after them.
    fn class(&self) -> u8 {
        class_of(self.standing)
    }
}

/// [`Candidate::class`] of a file of `standing`.
fn class_of(standing: Standing) -> u8 {
    match standing {
        Standing::Kept => 2,
        Standing::WrongSound => 0,
        _ => 1,
    }
}

/// How the pages order the copies of a title, so that a card's best copy and the first line of a
/// title's page are the copy the library plays: a film's copy that plays first, then as
/// [`plan_selection_repoints`] ranks what may take a slot. A copy that cannot serve is still
/// placed, after those that can. It moves nothing.
pub(crate) struct CopyOrder {
    /// The torrents that hold a title more than one holds, by lowercased hash, as judged.
    records: HashMap<String, TorrentRecord>,
    /// The torrent each film among them plays from, by lowercased hash.
    plays: HashMap<u64, String>,
    /// The copies that can serve a slot ([`servable_copies`]). One the instant repair hides, or
    /// whose corrections row does not decode, cannot.
    servable: HashSet<CopyKey>,
    /// Those of them that may take no slot ([`Candidate::may_serve`]), for the file that speaks for
    /// the copy: a dub by its name.
    dubs: HashSet<CopyKey>,
    /// Those of them that are due to be read and give way to copies that passed in most of the
    /// slots they could serve ([`Self::gives_way`]).
    behind: HashSet<CopyKey>,
    judged: Judged,
    turned_away: crate::turned_away::TurnedAway,
    prefs: crate::config::QualityPrefs,
}

/// A copy: its torrent's lowercased hash, and its title as `(is_movie, tmdb_id)`.
type CopyKey = (String, (bool, u64));

/// A copy's place in a [`CopyOrder`], the greater first: the film plays from it, it can serve a
/// slot, it was not turned away, it is no dub by its name, the class of its file's languages, it
/// does not give way to copies that passed, and its rank. Of equal ones the first is the one of the
/// earlier episode, a copy of none known before the others, and then that of the smaller hash.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct CopyPlace {
    plays: bool,
    servable: bool,
    not_turned_away: bool,
    no_dub: bool,
    class: u8,
    not_behind_one_that_passed: bool,
    rank: points::Rank,
    first_episode: std::cmp::Reverse<Option<(u32, u32)>>,
    hash: std::cmp::Reverse<String>,
}

impl CopyOrder {
    /// The order of the copies in `records` under `prefs`, with `infos` as the stored listings of the
    /// torrents the VFS serves ([`servable_torrents`]). A title that one torrent holds needs none, so
    /// nothing is read for it. A read that fails is logged, and the copies are then ranked without
    /// what it would have said.
    pub(crate) async fn read<'a>(
        store: &Store,
        records: &[(String, TorrentRecord)],
        infos: impl IntoIterator<Item = &'a TorrentInfo>,
        prefs: &crate::config::QualityPrefs,
    ) -> CopyOrder {
        let mut holders: HashMap<_, usize> = HashMap::new();
        let counting = || records.iter().filter(|(_, rec)| rec.counts());
        for title in counting().flat_map(|(_, rec)| rec.title_keys()) {
            *holders.entry(title).or_default() += 1;
        }
        let several = |rec: &TorrentRecord| rec.title_keys().iter().any(|t| holders[t] > 1);
        let compared: Vec<(String, TorrentRecord)> = counting()
            .filter(|(_, rec)| several(rec))
            .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec.clone()))
            .collect();
        let mut order = CopyOrder {
            records: HashMap::new(),
            plays: HashMap::new(),
            servable: HashSet::new(),
            dubs: HashSet::new(),
            behind: HashSet::new(),
            judged: Judged::default(),
            turned_away: Default::default(),
            prefs: prefs.clone(),
        };
        if compared.is_empty() {
            return order;
        }
        // A live pick needs no question of its own: the slot names its copy.
        let hashes = compared.iter().map(|(hash, _)| hash.clone()).collect();
        let read = async {
            let readings = store.try_readings_of(hashes).await?;
            let keeps = store.try_all_keeps().await?;
            Ok::<_, crate::error::AppError>(Judged::of(&compared, &readings, &keeps, prefs))
        };
        match read.await {
            Ok(judged) => order.judged = judged,
            Err(e) => warn!("A page ranks copies by what their records say alone: {e}"),
        }
        match store.try_turned_away().await {
            Ok(turned_away) => order.turned_away = turned_away,
            Err(e) => warn!("A page ranks copies as if none was turned away: {e}"),
        }
        let selection = store.try_all_selection().await.unwrap_or_else(|e| {
            warn!("A page could not read which copies the library plays: {e}");
            Vec::new()
        });
        let present: Vec<&TorrentInfo> = infos.into_iter().collect();
        let films: HashSet<u64> = holders
            .iter()
            .filter(|((media_type, _), held)| {
                *media_type == crate::vfs::MediaType::Movie && **held > 1
            })
            .map(|((_, tmdb), _)| *tmdb)
            .collect();
        // A torrent that is only shown is no copy the page lists, but the VFS can play the film from
        // it, and then from none of those.
        order.plays = films_shown_without_a_slot(records, &present, &films);
        // A slot that names a torrent no longer there, or one that does not hold the film any more,
        // leaves the film to the largest one, as in the VFS.
        let there: HashMap<String, &TorrentInfo> = present
            .iter()
            .map(|info| (info.hash.to_ascii_lowercase(), *info))
            .collect();
        let of_each_film = film_holders(records, &there);
        for (slot, entry) in selection {
            let hash = entry.hash.to_ascii_lowercase();
            let Some(film) = parse_slot(&slot).filter(|key| key.is_movie) else {
                continue;
            };
            let holds_it = (of_each_film.get(&film.tmdb))
                .is_some_and(|held| held.iter().any(|(of_it, ..)| *of_it == hash));
            if films.contains(&film.tmdb) && holds_it {
                order.plays.insert(film.tmdb, hash);
            }
        }
        let judged_records = order.judged.all_as_judged(&compared);
        let copies = crate::torrents::copies(&judged_records);
        let languages = title_language_requests(&copies);
        let (mut servable, mut dubs, mut behind) = (HashSet::new(), HashSet::new(), HashSet::new());
        for (title, copies) in servable_copies(&judged_records, &there, &order.judged) {
            let key = |copy: &ServableCopy| (copy.hash.clone(), title);
            servable.extend(copies.iter().map(key));
            if copies.len() < 2 {
                continue;
            }
            let fallback = languages.get(&title).copied();
            let audio = title_audio_prefs(prefs, &copies[0].copy.request, fallback);
            dubs.extend(copies.iter().filter(|c| c.is_kept_out(&audio)).map(key));
            // Only a file due to be read gives way, and once the job is through there is none.
            for copy in copies.iter().filter(|copy| copy.has_a_file_due()) {
                if order.gives_way(copy, &copies, &audio) {
                    behind.insert(key(copy));
                }
            }
        }
        (order.servable, order.dubs, order.behind) = (servable, dubs, behind);
        order.records = judged_records.into_iter().collect();
        order
    }

    /// Whether `copy` gives way to the others of `copies`, the title's copies that can serve a slot,
    /// in more than half of the slots it could serve: its file for the slot is due to be read, and
    /// the file another copy would take the slot with passed, as [`best_of`] asks slot by slot. A
    /// copy of another season therefore holds none back, and a pack is not put behind the single
    /// episode that passed.
    fn gives_way(
        &self,
        copy: &ServableCopy,
        copies: &[ServableCopy],
        audio: &crate::config::QualityPrefs,
    ) -> bool {
        let (kind, tmdb) = (copy.copy.request.kind, copy.copy.request.tmdb_id);
        let one_passed = |episode: Option<(u32, u32)>, slot: &str| {
            let asked: Vec<(u32, u32)> = episode.into_iter().collect();
            copies.iter().any(|other| {
                // No slot goes to a file for an episode it carries after another.
                let by_episode = &other.files().by_episode;
                let supplies_it = episode.is_none_or(|ep| by_episode.contains_key(&ep));
                let serving = supplies_it.then(|| other.serving(episode, &self.prefs));
                serving.flatten().is_some_and(|serving| {
                    let standing = serving.standing(other.judged, &other.hash, slot);
                    matches!(standing, Standing::Passed { .. })
                        && !self.turned_away.refuses(&other.hash, kind, tmdb, &asked)
                        && other.may_serve_with(serving.file, slot, audio)
                })
            })
        };
        let slots = copy.slots(&self.prefs);
        let given = slots.iter().filter(|(episode, slot, serving)| {
            serving.standing(copy.judged, &copy.hash, slot) == Standing::Due
                && one_passed(*episode, slot)
        });
        2 * given.count() > slots.len()
    }

    /// `rec`, the record of the torrent `hash`, with what was read of its files in their qualities
    /// ([`Judged::as_judged`]).
    pub(crate) fn as_judged<'a>(&'a self, hash: &str, rec: &'a TorrentRecord) -> &'a TorrentRecord {
        self.records.get(&hash.to_ascii_lowercase()).unwrap_or(rec)
    }

    /// The place of the copy of `kind` `tmdb` in the torrent `hash`, whose record is `rec`, among
    /// the title's copies. The film's copy, or the largest file placed on the show's episodes,
    /// speaks for the whole copy, as its quality does ([`TorrentRecord::quality_of`]), but where the
    /// copy is asked slot by slot ([`Self::gives_way`]).
    pub(crate) fn place(
        &self,
        hash: &str,
        rec: &TorrentRecord,
        kind: crate::scraper::MediaKind,
        tmdb: u64,
    ) -> CopyPlace {
        let hash = hash.to_ascii_lowercase();
        let rec = self.as_judged(&hash, rec);
        let film = kind == crate::scraper::MediaKind::Movie;
        let file = speaking_file(rec, kind, tmdb);
        let quality = match file {
            Some(file) => served_quality(file.quality.as_ref(), &file.path),
            None => rec.quality_of(kind, tmdb).cloned(),
        };
        let standing = file.map_or(Standing::Unjudged, |file| {
            let slots = crate::languages::slots_of(&file.placement);
            slots.first().map_or(Standing::Unjudged, |slot| {
                self.judged.standing(&hash, &file.path, slot)
            })
        });
        // A show's copy is turned away when each of its episodes is: with one marked as bad it
        // still plays the others.
        let refuses =
            |episodes: &[(u32, u32)]| self.turned_away.refuses(&hash, kind, tmdb, episodes);
        let episodes = if film {
            Vec::new()
        } else {
            rec.episodes_of(tmdb)
        };
        let turned_away =
            refuses(&[]) || (!episodes.is_empty() && episodes.iter().all(|e| refuses(&[*e])));
        let plays = film && self.plays.get(&tmdb) == Some(&hash);
        let supplied = rec.copy_of(kind, tmdb);
        let supplied = supplied.map(|copy| crate::tasks::supplied_episodes(&copy));
        let first_episode = supplied.and_then(|episodes| episodes.into_iter().min());
        let key = (hash.clone(), (film, tmdb));
        CopyPlace {
            plays,
            servable: self.servable.contains(&key),
            not_turned_away: !turned_away,
            no_dub: !self.dubs.contains(&key),
            class: class_of(standing),
            not_behind_one_that_passed: !self.behind.contains(&key),
            rank: points::rank(quality.as_ref(), &self.prefs),
            first_episode: std::cmp::Reverse(first_episode),
            hash: std::cmp::Reverse(hash),
        }
    }
}

/// The file that speaks for the copy of the title `kind` `tmdb` in the torrent of `rec`, whose
/// quality is the copy's ([`TorrentRecord::quality_of`]): the film's copy, or the largest file
/// placed on the show's episodes.
fn speaking_file(
    rec: &TorrentRecord,
    kind: crate::scraper::MediaKind,
    tmdb: u64,
) -> Option<&FileRecord> {
    let files = rec.read_files();
    let of_it = rec.quality_files(kind, tmdb).into_iter();
    of_it.map(|i| &files[i]).max_by_key(|file| file.bytes)
}

/// The file a torrent serves an episode from ([`episode_file`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct EpisodeFile<'a> {
    pub(crate) file: &'a FileRecord,
    /// One of the torrent's files of the episode is still to be read, and it may be the better one.
    unread: bool,
    /// The slot names this file, and the next repoint moves it to another file of the torrent.
    moves: bool,
}

impl<'a> EpisodeFile<'a> {
    /// The one file a torrent holds of an episode or a film, which says itself whether it is due.
    pub(crate) fn alone(file: &'a FileRecord) -> Self {
        EpisodeFile {
            file,
            unread: false,
            moves: false,
        }
    }

    /// The quality the episode is served at ([`served_quality`]) from a record [as
    /// judged](Judged::as_judged). The copy counts as due while another file of the torrent is
    /// unread or is about to serve in this one's place, so nothing is made of its points till then.
    pub(crate) fn quality(&self) -> Option<QualitySummary> {
        let quality = served_quality(self.file.quality.as_ref(), &self.file.path)?;
        Some(QualitySummary {
            kinds_due: quality.kinds_due || self.unread || self.moves,
            ..quality
        })
    }

    /// What the file, one of the torrent `hash`, counts as for `slot`: due while another file of the
    /// torrent is unread, unless an admin keeps it.
    pub(crate) fn standing(&self, judged: &Judged, hash: &str, slot: &str) -> Standing {
        match judged.standing(hash, &self.file.path, slot) {
            Standing::Kept => Standing::Kept,
            _ if self.unread => Standing::Due,
            standing => standing,
        }
    }
}

/// The file the torrent `hash`, whose record is `rec`, serves the episode `episode` of the show
/// `show` from. `None` when no file of it is placed on the episode. Every planner asks this one
/// function, so none judges a torrent by another file than the one the tree shows (ruling 114 of
/// the points plan): the slots, dedup, the upgrade pass and the screen of the points.
///
/// It is the file the episode's slot names, when that names this torrent and a file placed on the
/// episode ([`Judged::with_slots`]). Otherwise it is the file a slot would be given of those that
/// carry the episode first, or of all when none does: a kept one, else one that is no dub by its
/// path, then by the class of its languages, its [`points::rank`] and its size. While one of them
/// is due to be read, for its languages or its picture, it is the largest, and the copy counts as
/// due ([`EpisodeFile::quality`], [`EpisodeFile::standing`]). A file taken for a clip about the
/// episode serves nothing ([`is_a_clip`]).
pub(crate) fn episode_file<'a>(
    judged: &Judged,
    hash: &str,
    rec: &'a TorrentRecord,
    show: u64,
    episode: (u32, u32),
    prefs: &crate::config::QualityPrefs,
) -> Option<EpisodeFile<'a>> {
    let placed = files_by_episode(judged, hash, rec, show, None);
    let choice = FileChoice {
        judged,
        hash,
        show,
        placed: &placed,
        shown: None,
        prefs,
    };
    choice.serving(episode)
}

/// What a file holds of each episode it carries, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SizePerEpisode {
    bytes: u64,
    episodes: u64,
}

impl SizePerEpisode {
    pub(crate) const fn new(bytes: u64, episodes: usize) -> Self {
        let episodes = if episodes == 0 { 1 } else { episodes as u64 };
        SizePerEpisode { bytes, episodes }
    }

    pub(crate) fn of(file: &FileRecord) -> Self {
        Self::new(file.bytes, episodes_of(file).len())
    }

    /// Whether it is less than a quarter of `other`. A size of 0 is one the debrid service does not
    /// know yet, so such a file is far smaller than none, and none is far smaller than it.
    pub(crate) fn is_far_smaller_than(self, other: Self) -> bool {
        let of_an_episode = |size: Self, by: Self| u128::from(size.bytes) * u128::from(by.episodes);
        self.bytes > 0 && of_an_episode(self, other) * 4 < of_an_episode(other, self)
    }
}

/// A file of a torrent on an episode, by what [`is_a_clip`] asks of it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OnAnEpisode {
    pub(crate) size: SizePerEpisode,
    /// The debrid service still lists it, or no listing is at hand.
    pub(crate) listed: bool,
    /// An admin keeps it, or placed it on the episode by a correction.
    pub(crate) spared: bool,
}

/// Whether `file` is taken for a clip about an episode beside `files`, those its torrent holds of
/// that episode: it is far smaller than one that is still listed, and nobody said that it is the
/// episode (rulings 119 and 125 of the points plan). A clip carries the episode's code and may
/// outrank it by its points or its sound, and would then hide the episode itself. A small version
/// taken for a clip leaves a larger one to serve.
///
/// This is the one place that says which file is too small to serve. The slots, dedup, the prune
/// after a swap and the upgrade engine ask it through [`files_by_episode`], and a check of a fetch
/// through [`crate::numbering::Reading::episode_files`].
pub(crate) fn is_a_clip(file: OnAnEpisode, files: impl IntoIterator<Item = OnAnEpisode>) -> bool {
    let mut listed = files.into_iter().filter(|other| other.listed);
    !file.spared && listed.any(|other| file.size.is_far_smaller_than(other.size))
}

/// The files a torrent holds of one episode, in the record's order.
#[derive(Debug, Clone, Default)]
pub(crate) struct FilesOfAnEpisode<'a> {
    /// The ones the episode may be served from.
    pub(crate) may_serve: Vec<&'a FileRecord>,
    /// The ones taken for clips ([`is_a_clip`]). None of them serves the episode, but each may
    /// still protect the torrent from being deleted (ruling 126 of the points plan).
    pub(crate) too_small_to_serve: Vec<&'a FileRecord>,
}

/// The files of a torrent by the episode of a show they are placed on.
pub(crate) type FilesByEpisode<'a> = std::collections::BTreeMap<(u32, u32), FilesOfAnEpisode<'a>>;

/// The paths of the video files `listing` shows.
pub(crate) fn listed_paths(listing: &TorrentInfo) -> HashSet<&str> {
    let files = crate::vfs::emittable_video_files(listing).into_iter();
    files.map(|file| file.path.as_str()).collect()
}

/// The files the torrent `hash`, whose record is `rec`, holds of each episode of the show `show`.
/// `listed` are the paths its listing shows, where one is at hand. Dedup, the prune and the slots
/// have one. The upgrade pass and the pages go by the record, which the next scan corrects.
pub(crate) fn files_by_episode<'a>(
    judged: &Judged,
    hash: &str,
    rec: &'a TorrentRecord,
    show: u64,
    listed: Option<&HashSet<&str>>,
) -> FilesByEpisode<'a> {
    let mut placed: std::collections::BTreeMap<(u32, u32), Vec<&FileRecord>> = Default::default();
    for (season, episode, file) in rec.episode_files(show) {
        placed.entry((season, episode)).or_default().push(file);
    }
    let split = placed.into_iter().map(|((season, episode), files)| {
        let slot = crate::store::episode_slot(show, season, episode);
        let on_it = |file: &FileRecord| OnAnEpisode {
            size: SizePerEpisode::of(file),
            listed: listed.is_none_or(|listed| listed.contains(file.path.as_str())),
            spared: judged.standing(hash, &file.path, &slot) == Standing::Kept
                || judged.is_placed_by_a_person(hash, &file.path),
        };
        let (too_small_to_serve, may_serve) = (files.iter())
            .partition(|file| is_a_clip(on_it(file), files.iter().map(|other| on_it(other))));
        let of_it = FilesOfAnEpisode {
            may_serve,
            too_small_to_serve,
        };
        ((season, episode), of_it)
    });
    split.collect()
}

/// Each episode of the show `show` that `rec` places a file on, with its [`episode_file`]. `listed`
/// is that of [`files_by_episode`].
pub(crate) fn episode_files<'a>(
    judged: &Judged,
    hash: &str,
    rec: &'a TorrentRecord,
    show: u64,
    listed: Option<&HashSet<&str>>,
    prefs: &crate::config::QualityPrefs,
) -> std::collections::BTreeMap<(u32, u32), EpisodeFile<'a>> {
    let placed = files_by_episode(judged, hash, rec, show, listed);
    let choice = FileChoice {
        judged,
        hash,
        show,
        placed: &placed,
        shown: None,
        prefs,
    };
    let serving = placed
        .keys()
        .filter_map(|&episode| Some((episode, choice.serving(episode)?)));
    serving.collect()
}

/// The files of the torrent `hash` that a slot of the show `show` can name, each with whether it is
/// still to be read. Of an episode the torrent holds in several files that is each of those
/// [`episode_file`] chooses from, so a file is given once for each episode it can serve. `rec` is the
/// torrent's record [as judged](Judged::as_judged).
pub(crate) fn files_a_slot_can_name<'a>(
    judged: &Judged,
    hash: &str,
    rec: &'a TorrentRecord,
    show: u64,
    prefs: &crate::config::QualityPrefs,
) -> Vec<(&'a FileRecord, bool)> {
    let placed = files_by_episode(judged, hash, rec, show, None);
    let choice = FileChoice {
        judged,
        hash,
        show,
        placed: &placed,
        shown: None,
        prefs,
    };
    let files = placed
        .keys()
        .flat_map(|&episode| choice.candidates(episode))
        .map(|weighed| (weighed.file, weighed.due));
    files.collect()
}

/// The choice between the files the torrent `hash` holds of an episode of the show `show`: which
/// serves it ([`Self::serving`]), and which its slot moves to ([`Self::moves_to`]).
#[derive(Clone, Copy)]
struct FileChoice<'j, 'a> {
    judged: &'j Judged,
    hash: &'j str,
    show: u64,
    /// [`files_by_episode`] of the torrent.
    placed: &'j FilesByEpisode<'a>,
    /// The paths the listing shows, the only ones chosen from. `None`: no listing is at hand, and
    /// all of them are.
    shown: Option<&'j HashSet<&'a str>>,
    prefs: &'j crate::config::QualityPrefs,
}

impl<'a> FileChoice<'_, 'a> {
    /// The file the torrent serves `episode` from ([`episode_file`]).
    fn serving(&self, episode: (u32, u32)) -> Option<EpisodeFile<'a>> {
        // Nearly every episode is held in one file. There is nothing to weigh then, so its names are
        // not read.
        if let [only] = self.placed.get(&episode)?.may_serve[..] {
            return self.is_shown(only).then(|| EpisodeFile::alone(only));
        }
        let choice = self.candidates(episode);
        let named = self.slots_file(episode);
        let named = named.filter(|named| !named.too_small_to_serve && self.is_shown(named.file));
        if let Some(SlotsFile { file, .. }) = named {
            let moves = !self.moves_to(episode).is_empty();
            if choice.len() == 1 && !moves {
                return Some(EpisodeFile::alone(file));
            }
            return Some(EpisodeFile {
                file,
                unread: choice.iter().any(|w| w.due),
                moves,
            });
        }
        if let [only] = &choice[..] {
            return Some(EpisodeFile::alone(only.file));
        }
        let unread = choice.iter().any(|w| w.due);
        let one_is_kept = choice.iter().any(|w| w.standing == Standing::Kept);
        let greater = |w: &FileOfAnEpisode, best: &FileOfAnEpisode| {
            if unread && !one_is_kept {
                w.file.bytes > best.file.bytes
            } else {
                w.place(self.prefs) > best.place(self.prefs)
            }
        };
        // The first of equal ones, in the order the debrid service lists them.
        let first_of_the_greatest = |best, w| if greater(&w, &best) { w } else { best };
        let best = choice.into_iter().reduce(first_of_the_greatest)?;
        Some(EpisodeFile {
            file: best.file,
            unread,
            moves: false,
        })
    }

    /// The files the slot of `episode` may move to from the file of the torrent it names, none when
    /// it names no file of the episode here. A file of several episodes gives up the slots that
    /// another file carries too all together: while one of them may not move, the tree would show
    /// both files, each for the slot that names it, so none of them moves (ruling 114 of the points
    /// plan). A slot that names another torrent is no part of that.
    ///
    /// Every slot that names a file too small to serve goes to the file that serves its episode, and
    /// nothing holds one back (ruling 127 of the points plan).
    fn moves_to(&self, episode: (u32, u32)) -> Vec<&'a FileRecord> {
        let Some(named) = self.slots_file(episode) else {
            return Vec::new();
        };
        let from = named.file;
        if named.too_small_to_serve {
            let serving = self.serving(episode).into_iter();
            return serving.map(|serving| serving.file).collect();
        }
        let shared = |to: &FileRecord| {
            let carried = episodes_of(from).iter();
            let both = carried.filter(|ep| **ep != episode && episodes_of(to).contains(ep));
            let mut named = both.filter(|ep| {
                (self.slots_file(**ep)).is_some_and(|named| named.file.path == from.path)
            });
            named.all(|&ep| self.takes_the_slot(ep, to))
        };
        self.may_take(episode)
            .into_iter()
            .map(|w| w.file)
            .filter(|to| to.path != from.path && self.takes_the_slot(episode, to) && shared(to))
            .collect()
    }

    /// Whether the file `to` takes the slot of `episode` from the file of the torrent it names, by
    /// what a repoint asks between two torrents. The name of the release speaks for both files, so
    /// only their own paths say which is a dub.
    fn takes_the_slot(&self, episode: (u32, u32), to: &FileRecord) -> bool {
        let Some(named) = self.slots_file(episode) else {
            return false;
        };
        if named.too_small_to_serve {
            return true;
        }
        let may_take = self.may_take(episode);
        let Some(to) = may_take.iter().find(|w| w.file.path == to.path) else {
            return false;
        };
        let from = self.weigh(episode, named.file);
        let outranks = || {
            let weight = |w: &FileOfAnEpisode| points::Weight::of(w.quality.as_ref(), self.prefs);
            !self.candidates(episode).iter().any(|w| w.due)
                && weight(to).takes_slot_from(&weight(&from))
        };
        !named.stays
            && to.may_serve()
            && self.is_the_version_served(episode, to.file)
            && crate::languages::takes_slot(to.standing, from.standing).unwrap_or_else(outranks)
    }

    /// [`Self::candidates`], and off a file with the wrong sound the largest one without that
    /// carries the episode after another (ruling Y of the unread-files plan).
    fn may_take(&self, episode: (u32, u32)) -> Vec<FileOfAnEpisode<'a>> {
        let mut may_take = self.candidates(episode);
        let named = self.slots_file(episode);
        let wrong_sound = |file| self.weigh(episode, file).standing == Standing::WrongSound;
        if named.is_some_and(|named| wrong_sound(named.file)) {
            let others = self.weighed(episode).into_iter();
            let later = others
                .filter(|w| w.standing != Standing::WrongSound)
                .filter(|w| !may_take.iter().any(|of_it| of_it.file.path == w.file.path))
                .max_by_key(|w| w.file.bytes);
            may_take.extend(later);
        }
        may_take
    }

    /// Whether the slot of `episode` may come to `file`: not while the slot of a neighbour names
    /// another version that carries `episode` too, since the tree would then show both. The version
    /// the slot leaves is none, as its slots move together ([`Self::moves_to`]), nor is one too small
    /// to serve, which every slot leaves. A kept file takes the neighbour's slot as well.
    fn is_the_version_served(&self, episode: (u32, u32), file: &'a FileRecord) -> bool {
        let leaves = self.slots_file(episode).map(|named| &named.file.path);
        let another = |&neighbour: &(u32, u32)| {
            let named = (neighbour != episode).then(|| self.slots_file(neighbour));
            named.flatten().is_some_and(|named| {
                named.file.path != file.path
                    && !named.too_small_to_serve
                    && Some(&named.file.path) != leaves
                    && episodes_of(named.file).contains(&episode)
            })
        };
        !episodes_of(file).iter().any(another)
            || self.weigh(episode, file).standing == Standing::Kept
    }

    /// The files chosen between for `episode`: those that carry it first and any kept one, with the
    /// file the slot names and the other versions of that. Such a version starts at the same episode
    /// as the slot's file, or at a later one whose slot names that file too, as a file of episodes 2
    /// and 3 beside one of 1 to 3: the two slots can then move together ([`Self::moves_to`]). All of
    /// them when that gives none. With no slot on the torrent, a version it does not serve is none
    /// ([`Self::is_the_version_served`]).
    fn candidates(&self, episode: (u32, u32)) -> Vec<FileOfAnEpisode<'a>> {
        let named = self.slots_file(episode);
        let starts_at = named.and_then(|named| episodes_of(named.file).first());
        let is_played_from_the_same = |first: &(u32, u32)| {
            let of_the_first = self.slots_file(*first);
            let paths = named.zip(of_the_first);
            paths.is_some_and(|(this, first)| this.file.path == first.file.path)
        };
        let mut weighed = self.weighed(episode);
        if named.is_none_or(|named| named.too_small_to_serve) {
            weighed.retain(|w| self.is_the_version_served(episode, w.file));
        }
        let is_one = |w: &FileOfAnEpisode| {
            let first = episodes_of(w.file).first();
            w.standing == Standing::Kept
                || first == Some(&episode)
                || first == starts_at
                || first.is_some_and(is_played_from_the_same)
        };
        if weighed.iter().any(is_one) {
            weighed.into_iter().filter(is_one).collect()
        } else {
            weighed
        }
    }

    /// The files that may serve `episode` and that the listing shows.
    fn weighed(&self, episode: (u32, u32)) -> Vec<FileOfAnEpisode<'a>> {
        let files = self.placed.get(&episode).into_iter();
        files
            .flat_map(|of_it| &of_it.may_serve)
            .filter(|file| self.is_shown(file))
            .map(|file| self.weigh(episode, file))
            .collect()
    }

    fn weigh(&self, (season, episode): (u32, u32), file: &'a FileRecord) -> FileOfAnEpisode<'a> {
        let slot = crate::store::episode_slot(self.show, season, episode);
        FileOfAnEpisode::of(self.judged, self.hash, file, &slot)
    }

    fn is_shown(&self, file: &FileRecord) -> bool {
        self.shown
            .is_none_or(|shown| shown.contains(file.path.as_str()))
    }

    /// The file of the torrent the slot of `episode` names, when it is one placed on the episode.
    fn slots_file(&self, (season, episode): (u32, u32)) -> Option<SlotsFile<'a>> {
        let slot = crate::store::episode_slot(self.show, season, episode);
        let named = self.judged.named_by_its_slot(self.hash, &slot)?;
        let of_it = self.placed.get(&(season, episode))?;
        let find =
            |files: &[&'a FileRecord]| files.iter().copied().find(|file| file.path == named.path);
        let may_serve = find(&of_it.may_serve);
        Some(SlotsFile {
            file: may_serve.or_else(|| find(&of_it.too_small_to_serve))?,
            stays: named.stays,
            too_small_to_serve: may_serve.is_none(),
        })
    }
}

/// The file of a torrent that an episode's slot names, for [`FileChoice`].
#[derive(Clone, Copy)]
struct SlotsFile<'a> {
    file: &'a FileRecord,
    /// [`crate::languages::SlotFile::stays`].
    stays: bool,
    /// [`FilesOfAnEpisode::too_small_to_serve`] holds it.
    too_small_to_serve: bool,
}

/// The episodes `file` is placed on, in its name's order, none for a film's.
fn episodes_of(file: &FileRecord) -> &[(u32, u32)] {
    match &file.placement {
        Placement::Episodes { episodes, .. } => episodes,
        Placement::Film { .. } | Placement::Nothing { .. } => &[],
    }
}

/// One of the files a torrent holds of an episode, as [`FileChoice`] weighs them.
struct FileOfAnEpisode<'a> {
    file: &'a FileRecord,
    standing: Standing,
    /// The quality it is served at, as judged.
    quality: Option<QualitySummary>,
    /// It is a dub by its path.
    dub: bool,
    /// It still has to be read, for its languages or its picture.
    due: bool,
}

impl<'a> FileOfAnEpisode<'a> {
    fn of(judged: &Judged, hash: &str, file: &'a FileRecord, slot: &str) -> Self {
        let standing = judged.standing(hash, &file.path, slot);
        let as_judged = judged.file_as_judged(hash, file.clone());
        let quality = served_quality(as_judged.quality.as_ref(), &file.path);
        FileOfAnEpisode {
            file,
            standing,
            dub: judged.is_a_dub_by_its_path(hash, &file.path),
            due: standing == Standing::Due || points::Rank::due(quality.as_ref()),
            quality,
        }
    }

    /// [`Candidate::may_serve`], by the path alone.
    fn may_serve(&self) -> bool {
        matches!(self.standing, Standing::Kept | Standing::WrongSound) || !self.dub
    }

    /// Its place among the files a slot could be given, the greater first.
    fn place(&self, prefs: &crate::config::QualityPrefs) -> (bool, u8, points::Rank, u64) {
        let rank = points::rank(self.quality.as_ref(), prefs);
        (
            self.may_serve(),
            class_of(self.standing),
            rank,
            self.file.bytes,
        )
    }
}

/// The candidate that takes the slot: the one of the highest class ([`Candidate::class`]), then the
/// highest rank, the SMALLER hash between equal ones, and the larger file of one torrent. A file
/// nobody has read for its languages gives way to any that passed (rule 16 of the unread-files
/// design).
fn best_of<'c, 'a>(mut candidates: Vec<Candidate<'c, 'a>>) -> Option<Candidate<'c, 'a>> {
    let passed = |c: &Candidate| matches!(c.standing, Standing::Passed { .. });
    if candidates.iter().any(passed) {
        candidates.retain(|c| c.standing != Standing::Due);
    }
    candidates.into_iter().reduce(|best, c| {
        let greater = (c.class(), c.rank)
            .cmp(&(best.class(), best.rank))
            .then_with(|| best.copy.hash.cmp(&c.copy.hash))
            .then_with(|| c.file.bytes.cmp(&best.file.bytes));
        if greater.is_gt() {
            c
        } else {
            best
        }
    })
}

/// A title's copy that can serve a slot ([`servable_copies`]).
struct ServableCopy<'a> {
    /// Its torrent's hash, lowercased.
    hash: String,
    /// The title, as `(is_movie, tmdb_id)`.
    title: (bool, u64),
    /// The copy as [`TorrentRecord::copy_of`] gives it, for the title's request and the episodes.
    copy: TitleCopy,
    record: &'a TorrentRecord,
    judged: &'a Judged,
    /// Its torrent in the listing.
    torrent: &'a TorrentInfo,
    /// Its files that can serve the title's slots, indexed on the first lookup.
    files: OnceCell<FileIndex<'a>>,
    /// The episodes it holds in several files ([`Self::holds_twice`]).
    doubled: OnceCell<HashSet<(u32, u32)>>,
}

/// A slot's episode, `None` for a film, the slot, and the file a copy would serve it from.
type ServedSlot<'a> = (Option<(u32, u32)>, String, EpisodeFile<'a>);

impl<'a> ServableCopy<'a> {
    /// The files it can serve the title's slots with ([`FileIndex`]).
    fn files(&self) -> &FileIndex<'a> {
        self.files
            .get_or_init(|| FileIndex::of(self.record, self.torrent, self.title, self.judged))
    }

    /// The file it serves a slot from: the film's copy (`episode` `None`), or the [`episode_file`]
    /// of `episode` among the files the listing shows.
    fn serving(
        &self,
        episode: Option<(u32, u32)>,
        prefs: &crate::config::QualityPrefs,
    ) -> Option<EpisodeFile<'a>> {
        match episode {
            None => self.files().film.map(EpisodeFile::alone),
            Some(ep) => self.choice(prefs).serving(ep),
        }
    }

    /// The choice between its files of an episode that the listing shows.
    fn choice<'j>(&'j self, prefs: &'j crate::config::QualityPrefs) -> FileChoice<'j, 'a> {
        let files = self.files();
        FileChoice {
            judged: self.judged,
            hash: &self.hash,
            show: self.title.1,
            placed: &files.placed,
            shown: Some(&files.shown),
            prefs,
        }
    }

    /// The files of the show the listing shows, those far smaller than an episode among them, each
    /// once for every episode it is placed on.
    fn shown_files(&self) -> impl Iterator<Item = ((u32, u32), &'a FileRecord)> + '_ {
        let placed = self.record.episode_files(self.title.1).into_iter();
        placed
            .filter(|(.., file)| self.files().shown.contains(file.path.as_str()))
            .map(|(season, episode, file)| ((season, episode), file))
    }

    /// The slots of the title it could serve, each with its episode, `None` for a film, and the file
    /// it would serve it from.
    fn slots(&self, prefs: &crate::config::QualityPrefs) -> Vec<ServedSlot<'a>> {
        let tmdb = self.title.1;
        let film = (self.serving(None, prefs))
            .map(|serving| (None, crate::store::movie_slot(tmdb), serving));
        let episodes = self.files().by_episode.keys().filter_map(|&(s, e)| {
            let serving = self.serving(Some((s, e)), prefs)?;
            Some((
                Some((s, e)),
                crate::store::episode_slot(tmdb, s, e),
                serving,
            ))
        });
        film.into_iter().chain(episodes).collect()
    }

    /// Whether the torrent places several files on `episode`, asked before its files are looked up
    /// in the listing.
    fn holds_twice(&self, episode: Option<(u32, u32)>) -> bool {
        episode.is_some_and(|ep| self.doubled().contains(&ep))
    }

    /// Whether it places several files on any episode.
    fn holds_any_twice(&self) -> bool {
        !self.doubled().is_empty()
    }

    /// The episodes it places several files on, none for a film.
    fn doubled(&self) -> &HashSet<(u32, u32)> {
        self.doubled.get_or_init(|| {
            if self.title.0 {
                return HashSet::new();
            }
            let (mut once, mut twice) = (HashSet::new(), HashSet::new());
            for (season, episode, _) in self.record.episode_files(self.title.1) {
                if !once.insert((season, episode)) {
                    twice.insert((season, episode));
                }
            }
            twice
        })
    }

    /// Whether it may take `slot` with `file` ([`Candidate::may_serve`]).
    fn may_serve_with(
        &self,
        file: &'a FileRecord,
        slot: &str,
        audio: &crate::config::QualityPrefs,
    ) -> bool {
        Candidate::of(self, file, slot, audio).may_serve(audio)
    }

    /// Whether the file that speaks for it may not take the first slot it is placed on.
    fn is_kept_out(&self, audio: &crate::config::QualityPrefs) -> bool {
        let title = &self.copy.request;
        speaking_file(self.record, title.kind, title.tmdb_id).is_some_and(|file| {
            let slots = crate::languages::slots_of(&file.placement);
            (slots.first()).is_some_and(|slot| !self.may_serve_with(file, slot, audio))
        })
    }

    /// Whether one of the torrent's files is due to be read for its languages.
    fn has_a_file_due(&self) -> bool {
        let standing = |file: &FileRecord| self.judged.standing_unkept(&self.hash, &file.path);
        let mut files = self.record.read_files().iter();
        files.any(|file| standing(file) == Standing::Due)
    }
}

/// The torrents of `listed` a slot may be served from, in their order: those the instant repair
/// does not hide (`hidden_ids`, by torrent id), of a release whose corrections row decodes
/// (`unreadable` holds the lowercased hashes whose row does not). What [`repoint_to_better_copies`]
/// moves slots onto, and what a keep may take a slot for (`languages::slots_to_take`).
pub(crate) fn servable_torrents<'a>(
    listed: impl IntoIterator<Item = &'a TorrentInfo>,
    hidden_ids: &HashSet<String>,
    unreadable: &HashSet<String>,
) -> Vec<&'a TorrentInfo> {
    listed
        .into_iter()
        .filter(|info| !hidden_ids.contains(&info.id))
        .filter(|info| !unreadable.contains(&info.hash.to_ascii_lowercase()))
        .collect()
}

/// Whether `record`, once its torrent is servable ([`servable_torrents`]), gives copies a slot can
/// name: settled (`Verified`) and with its files read, so it has a file a slot could name. Each
/// title it holds gives a copy only where [`TorrentRecord::copy_of`] does, so a record that does
/// not count gives none.
pub(crate) fn gives_servable_copies(record: &TorrentRecord) -> bool {
    record.status == OwnedStatus::Verified && record.files_read()
}

/// Per title (`(is_movie, tmdb_id)`), the copies of it that can serve a slot, in the order of
/// `records`: the copies a record gives ([`TorrentRecord::copy_of`]) when it is settled
/// (`Verified`), its files are read and its torrent is in the listing (`present_by_hash`, by
/// lowercased hash). A record that is only shown gives no copy, since it counts for nothing (rule
/// 7), and nor does a record whose files are unread, since it has no file a slot could name.
/// `judged` says what each file counts as.
fn servable_copies<'a>(
    records: &'a [(String, TorrentRecord)],
    present_by_hash: &HashMap<String, &'a TorrentInfo>,
    judged: &'a Judged,
) -> HashMap<(bool, u64), Vec<ServableCopy<'a>>> {
    let mut by_title: HashMap<(bool, u64), Vec<ServableCopy<'a>>> = HashMap::new();
    for (hash, record) in records {
        let hash = hash.to_ascii_lowercase();
        let Some(&torrent) = present_by_hash.get(&hash) else {
            continue;
        };
        if !gives_servable_copies(record) {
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
                judged,
                torrent,
                files: OnceCell::new(),
                doubled: OnceCell::new(),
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
/// best, ranked and filtered as [`plan_selection_repoints`] ranks candidates: the rank of the
/// [`served_quality`] of the file it would serve, then the smallest hash. A file not read for its
/// picture yet is ranked by its names, since the episode has to be served by one of them;
/// never a copy tagged only with other audio languages ([`copy_tags_wrong_audio`]). When only one
/// supplier qualifies it still gets the slot, which hides the other copy's file. A slot that
/// exists, even one serving an absent copy (the VFS falls back for it), is not this planner's
/// business, and nor are movies: the VFS shows one copy of a film without a slot
/// ([`plan_missing_film_slots`] gives some of them one).
/// An episode that one torrent alone supplies, in two or more files the tree shows under one name,
/// gets a slot too, on the best of those files, once each of them was read and no changed setting
/// holds it back (ruling 113 of the points plan, rules 19 and 27 of the points design). It takes no
/// slot that would hide a file shown under another name. That torrent may carry the episode after
/// another one in each of its files, as in two versions of a double episode.
/// A kept file goes before every other copy, and one with the wrong sound gets the slot only when no
/// other copy qualifies (rules 17 and 34 of the unread-files design).
/// When a file of the episode has the wrong sound and no file that carries it first may serve
/// without, the largest file of another copy that carries it after another episode and has not the
/// wrong sound gets the slot, and no slot of its other episodes (ruling Y of the unread-files
/// plan); one copy that supplies the episode first is then enough.
/// Slots otherwise come only from `observe` and the upgrade engine, so an episode whose engine copy
/// came back without its records (deleted, re-added by hand and adopted by the account mirror)
/// stayed listed twice for good. No slot is made on a copy turned away for the episode, or on an
/// open pick's copy (`decided`), and a chosen multi-episode file takes no later episode it is turned
/// away for.
pub(crate) fn plan_missing_episode_slots(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    prefs: &crate::config::QualityPrefs,
    decided: Decided<'_>,
) -> Vec<SlotCreation> {
    use std::collections::BTreeMap;

    let present_by_hash: HashMap<String, &TorrentInfo> = present
        .iter()
        .map(|t| (t.hash.to_ascii_lowercase(), *t))
        .collect();
    let slots: HashMap<&str, &SelectionEntry> = selection
        .iter()
        .map(|(slot, entry)| (slot.as_str(), entry))
        .collect();
    let slotted = |slot: &str| slots.contains_key(slot);
    let records = &decided.judged.all_as_judged(records);
    let by_title = servable_copies(records, &present_by_hash, decided.judged);
    let all_copies = crate::torrents::copies(records);
    let title_langs = title_language_requests(&all_copies);
    let mut out = Vec::new();
    for (&(is_movie, tmdb), copies) in &by_title {
        if is_movie || (copies.len() < 2 && !copies.iter().any(ServableCopy::holds_any_twice)) {
            continue;
        }
        // Skip the file lookups below once every episode the copies supply has a slot.
        let unslotted = copies.iter().any(|c| {
            c.copy
                .provides
                .iter()
                .any(|&(s, e)| !slotted(&crate::store::episode_slot(tmdb, s, e)))
        });
        if !unslotted {
            continue;
        }
        let audio = title_audio_prefs(
            prefs,
            &copies[0].copy.request,
            title_langs.get(&(false, tmdb)).copied(),
        );
        // Every episode the copies supply, with the file each copy would serve for it, and apart
        // from those the files that carry an episode after another, which serve it only in place
        // of the wrong sound (ruling Y of the unread-files plan).
        let mut suppliers: BTreeMap<(u32, u32), Vec<Supplier>> = BTreeMap::new();
        let mut later_suppliers: BTreeMap<(u32, u32), Vec<Supplier>> = BTreeMap::new();
        let mut served_wrong: HashSet<(u32, u32)> = HashSet::new();
        for c in copies {
            let files = c.files();
            for (&episode, of_it) in &files.by_episode {
                // Of a torrent that holds the episode twice either file may serve it, but while one
                // is unread it is the one the torrent serves it from now.
                let serving = c.serving(Some(episode), prefs);
                let of_it = match &serving {
                    Some(serving) if serving.unread => std::slice::from_ref(&serving.file),
                    _ => of_it.as_slice(),
                };
                let choice = c.choice(prefs);
                let of_it = of_it.iter().copied();
                let of_it = of_it.filter(|file| choice.is_the_version_served(episode, file));
                let supplied = suppliers.entry(episode).or_default();
                supplied.extend(of_it.map(|file| (c, file)));
            }
            for (&episode, &file) in &files.later {
                later_suppliers.entry(episode).or_default().push((c, file));
            }
            served_wrong.extend(&files.wrong);
        }
        // An episode only one torrent holds, after another in each of its files, as in two versions
        // of a double episode whose first one another copy serves.
        let mut only_after_another: BTreeMap<(u32, u32), Vec<&ServableCopy>> = BTreeMap::new();
        for c in copies {
            for &episode in c.files().placed.keys() {
                if !suppliers.contains_key(&episode) {
                    only_after_another.entry(episode).or_default().push(c);
                }
            }
        }
        only_after_another.retain(|_, held| held.len() == 1);
        for (&episode, held) in &only_after_another {
            for &c in held {
                let of_it = c.choice(prefs).candidates(episode).into_iter();
                suppliers.insert(episode, of_it.map(|w| (c, w.file)).collect());
            }
        }
        let episodes: std::collections::BTreeSet<(u32, u32)> = suppliers
            .keys()
            .chain(
                later_suppliers
                    .keys()
                    .filter(|ep| served_wrong.contains(ep)),
            )
            .copied()
            .collect();
        // Planned slots per episode; a chosen multi-episode file's later episodes join them below.
        let mut planned: BTreeMap<(u32, u32), SelectionEntry> = BTreeMap::new();
        let mut later: Vec<((u32, u32), SelectionEntry)> = Vec::new();
        for (season, episode) in episodes {
            let slot = crate::store::episode_slot(tmdb, season, episode);
            // The version that got the first episode's slot serves this one too.
            let comes_along = only_after_another.contains_key(&(season, episode))
                && later.iter().any(|(ep, _)| *ep == (season, episode));
            if slotted(&slot) || comes_along {
                continue;
            }
            // No slot is made on a copy turned away for the episode, or on an open pick's copy,
            // which the pick job swaps in.
            let refused = |c: &ServableCopy, ep: (u32, u32)| {
                decided.open(&c.hash) || decided.refuses(&c.hash, tmdb, Some(ep))
            };
            let leaves = |c: &ServableCopy| !refused(c, (season, episode));
            let mut firsts = suppliers.get(&(season, episode));
            let hashes: HashSet<&String> =
                (firsts.into_iter().flatten().map(|(c, _)| &c.hash)).collect();
            // One torrent alone holds it: then in files the tree shows under one name, which is a
            // choice between them like one between two torrents. A clip under the episode's name is
            // one of these files, and is not chosen.
            let in_one_torrent = hashes.len() == 1;
            let is_read = |c: &ServableCopy| {
                let serving = c.serving(Some((season, episode)), prefs);
                serving.is_some_and(|serving| !serving.unread)
            };
            let of_one_name: Vec<Supplier> = match firsts {
                Some(found) if in_one_torrent && !decided.settling && is_read(found[0].0) => {
                    let has_its_name = |&&(c, file): &&Supplier| {
                        c.shown_files().any(|(ep, other)| {
                            ep == (season, episode)
                                && other.path != file.path
                                && decided.share_a_name(c.torrent, file, other)
                        })
                    };
                    found.iter().filter(has_its_name).copied().collect()
                }
                _ => Vec::new(),
            };
            if !of_one_name.is_empty() {
                firsts = Some(&of_one_name);
            }
            let several = hashes.len() > 1 || !of_one_name.is_empty();
            // The episode is served with the wrong sound when no file of it serves without, and a
            // file that carries it after another then takes it.
            let (best, by_a_later_one) = match best_supplier(firsts, &slot, leaves, &audio) {
                Some(best) if best.standing != Standing::WrongSound => (Some(best), false),
                best => {
                    let laters = later_suppliers.get(&(season, episode));
                    let in_its_place = (copies.len() > 1
                        && served_wrong.contains(&(season, episode)))
                    .then(|| best_supplier(laters, &slot, leaves, &audio))
                    .flatten();
                    match in_its_place {
                        Some(later) => (Some(later), true),
                        None => (best, false),
                    }
                }
            };
            if !(several || by_a_later_one) {
                continue;
            }
            if let Some(best) = best {
                if by_a_later_one {
                    planned.insert((season, episode), best.entry());
                    continue;
                }
                let entry = best.entry();
                // A slot hides a file whose every episode is then served from another. Where one
                // torrent holds the episode, none is made that hides a name the tree shows.
                let c = best.copy;
                let shares = |a: &FileRecord, b: &FileRecord| decided.share_a_name(c.torrent, a, b);
                let is_hidden = |file: &FileRecord| {
                    episodes_of(file).iter().all(|&ep| {
                        let slot = crate::store::episode_slot(tmdb, ep.0, ep.1);
                        let of_a_later_one = later.iter().find(|(of, _)| *of == ep);
                        let entry = (planned.get(&ep))
                            .or(of_a_later_one.map(|(_, entry)| entry))
                            .or(slots.get(slot.as_str()).copied());
                        ep == (season, episode)
                            || entry.is_some_and(|entry| {
                                !entry.hash.eq_ignore_ascii_case(&c.hash)
                                    || entry.file_path != file.path
                            })
                    })
                };
                let hides_a_name = |(ep, file): ((u32, u32), &FileRecord)| {
                    ep == (season, episode)
                        && !shares(best.file, file)
                        && c.shown_files().map(|(_, other)| other).all(|other| {
                            (other.path != file.path && !shares(file, other)) || is_hidden(other)
                        })
                };
                if in_one_torrent && c.shown_files().any(hides_a_name) {
                    continue;
                }
                // The file serves every episode it is placed on, as `observe` slots it: without a
                // slot on its later episodes the VFS keeps the other copy's file for them. One with
                // the wrong sound leaves those to a copy that has not.
                let has_a_better = |(s, e): (u32, u32)| {
                    let slot = crate::store::episode_slot(tmdb, s, e);
                    copies.iter().any(|c| {
                        let files = c.record.episode_files(tmdb);
                        let mut of_it = files.iter().filter(|(fs, fe, _)| (*fs, *fe) == (s, e));
                        !refused(c, (s, e))
                            && of_it.any(|(_, _, f)| {
                                c.judged.standing(&c.hash, &f.path, &slot) != Standing::WrongSound
                            })
                    })
                };
                let wrong_sound = best.standing == Standing::WrongSound;
                // Where one torrent holds the episode in two files of one name, the slot of a later
                // one would hide a file the tree shows under another name.
                let hides_another_name = |ep: (u32, u32)| {
                    in_one_torrent
                        && copies.iter().any(|c| {
                            let files = c.record.episode_files(tmdb);
                            let mut of_it = files.iter().filter(|(s, e, _)| (*s, *e) == ep);
                            of_it.any(|(_, _, file)| !shares(best.file, file))
                        })
                };
                if let Placement::Episodes { episodes, .. } = &best.file.placement {
                    later.extend(
                        episodes
                            .iter()
                            .skip(1)
                            .filter(|&&ep| !refused(best.copy, ep))
                            .filter(|&&ep| !(wrong_sound && has_a_better(ep)))
                            .filter(|&&ep| !hides_another_name(ep))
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
            if !slotted(&slot) {
                out.push(SlotCreation { slot, to });
            }
        }
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    out
}

/// Of the suppliers `found` of the episode whose slot is `slot`, the one that takes the slot
/// ([`best_of`]): one that `leaves` and that [`Candidate::may_serve`] lets serve under `audio`.
fn best_supplier<'s, 'a>(
    found: Option<&Vec<Supplier<'s, 'a>>>,
    slot: &str,
    leaves: impl Fn(&ServableCopy<'a>) -> bool,
    audio: &crate::config::QualityPrefs,
) -> Option<Candidate<'s, 'a>> {
    let candidates = found
        .into_iter()
        .flatten()
        .filter(|(c, _)| leaves(c))
        .map(|&(c, file)| Candidate::of(c, file, slot, audio))
        .filter(|c| c.may_serve(audio))
        .collect();
    best_of(candidates)
}

/// PURE planner for the films no `selection` slot covers. The VFS then serves a film from the
/// torrent that holds the most bytes of it, whatever its file counts as. Plan a slot on the best
/// other copy that a slot on that file would move to: whatever that copy is when an admin turned
/// that torrent away for the film (ruling 45 of the points plan), when that file has the wrong sound
/// and another has not (rule 23 of the unread-files design), when another is worth more by its
/// points ([`points::takes_slot`], ruling 39 of the points plan), and on a kept file when that
/// torrent's is another (rule 34 of the unread-files design). So the next repoint leaves the new
/// slot where it is. The copies are those [`plan_selection_repoints`] moves a slot
/// between, ranked as it ranks them, and none turned away for the film, of an open pick, or tagged
/// only with other audio languages than the title's (`Candidate::may_serve`) gets the slot. A film
/// whose largest file no other outranks gets none, and nor does one with a slot, even one on an
/// absent copy.
pub(crate) fn plan_missing_film_slots(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    prefs: &crate::config::QualityPrefs,
    decided: Decided<'_>,
) -> Vec<SlotCreation> {
    let present_by_hash: HashMap<String, &TorrentInfo> = present
        .iter()
        .map(|t| (t.hash.to_ascii_lowercase(), *t))
        .collect();
    let slotted: HashSet<&str> = selection.iter().map(|(slot, _)| slot.as_str()).collect();
    let records = &decided.judged.all_as_judged(records);
    let by_title = servable_copies(records, &present_by_hash, decided.judged);
    let all_copies = crate::torrents::copies(records);
    let title_langs = title_language_requests(&all_copies);
    let holders = film_holders(records, &present_by_hash);
    let mut out = Vec::new();
    for (&(is_movie, tmdb), copies) in &by_title {
        let slot = crate::store::movie_slot(tmdb);
        if !is_movie || slotted.contains(slot.as_str()) {
            continue;
        }
        // A film one torrent holds has no other copy to give the slot to.
        let Some(holders) = holders.get(&tmdb).filter(|held| held.len() > 1) else {
            continue;
        };
        let Some((shown, shown_file)) = largest_holder(holders, tmdb) else {
            continue;
        };
        if decided.open(&shown) {
            continue;
        }
        // A copy turned away ranks below any other (ruling 45 of the points plan), as where a slot
        // names it.
        let shown_refused = decided.refuses(&shown, tmdb, None);
        let shown_standing = decided.judged.standing(&shown, shown_file, &slot);
        let shown_quality = holders
            .iter()
            .find(|(hash, ..)| *hash == shown)
            .and_then(|(_, rec, _)| rec.film_copy(tmdb))
            .and_then(|copy| served_quality(copy.quality.as_ref(), &copy.path));
        let audio = title_audio_prefs(
            prefs,
            &copies[0].copy.request,
            title_langs.get(&(true, tmdb)).copied(),
        );
        let candidates = copies
            .iter()
            .filter(|c| {
                c.hash != shown && !decided.open(&c.hash) && !decided.refuses(&c.hash, tmdb, None)
            })
            .filter_map(|c| Some(Candidate::of(c, c.files().film?, &slot, prefs)))
            .filter(|c| c.may_serve(&audio))
            .filter(|c| match c.standing {
                _ if shown_refused => true,
                Standing::Kept => shown_standing != Standing::Kept,
                new => crate::languages::takes_slot(new, shown_standing).unwrap_or_else(|| {
                    points::takes_slot(c.quality.as_ref(), shown_quality.as_ref(), prefs)
                }),
            })
            .collect();
        if let Some(best) = best_of(candidates) {
            let to = best.entry();
            out.push(SlotCreation { slot, to });
        }
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    out
}

/// A present torrent whose record holds a film: its lowercased hash, record and file list.
type FilmHolder<'a> = (String, &'a TorrentRecord, &'a TorrentInfo);

/// The present torrents whose record holds each film, by the film's TMDB id.
fn film_holders<'a>(
    records: &'a [(String, TorrentRecord)],
    present_by_hash: &HashMap<String, &'a TorrentInfo>,
) -> HashMap<u64, Vec<FilmHolder<'a>>> {
    let mut holders: HashMap<u64, Vec<FilmHolder<'a>>> = HashMap::new();
    for (hash, rec) in records {
        let hash = hash.to_ascii_lowercase();
        let Some(&torrent) = present_by_hash.get(&hash) else {
            continue;
        };
        for title in &rec.titles {
            if title.kind == crate::scraper::MediaKind::Movie {
                let held = holders.entry(title.tmdb_id).or_default();
                held.push((hash.clone(), rec, torrent));
            }
        }
    }
    holders
}

/// The torrent the VFS serves the film `tmdb` from while no slot names one, by lowercased hash,
/// with the path of its copy of the film: of `holders`, the present torrents that hold it, the one
/// with the most bytes of it, then the smaller hash. A torrent of one title counts with its whole
/// size and one of several with its listed copy of the film, as the VFS counts them (`vfs`,
/// `GroupMember::bytes_of_film`). A record with no copy of the film gives an empty path.
fn largest_holder<'a>(holders: &[FilmHolder<'a>], tmdb: u64) -> Option<(String, &'a str)> {
    holders
        .iter()
        .filter_map(|(hash, rec, torrent)| {
            let files = crate::vfs::emittable_video_files(torrent);
            if files.is_empty() {
                return None;
            }
            let path = rec.film_copy(tmdb).map_or("", |copy| copy.path.as_str());
            let bytes = if rec.titles.len() > 1 {
                let copy = files.iter().find(|f| f.path == path);
                copy.map_or(0, |f| f.bytes)
            } else {
                torrent.bytes
            };
            Some((bytes, hash, path))
        })
        .max_by(|(a, hash_a, _), (b, hash_b, _)| a.cmp(b).then_with(|| hash_b.cmp(hash_a)))
        .map(|(_, hash, path)| (hash.clone(), path))
}

/// The torrent the VFS serves the film `tmdb` from while no slot names one, by lowercased hash, of
/// the `records` in the torrents `present` ([`largest_holder`]).
pub(crate) fn film_shown_without_a_slot(
    records: &[(String, TorrentRecord)],
    present: &[&TorrentInfo],
    tmdb: u64,
) -> Option<String> {
    films_shown_without_a_slot(records, present, &HashSet::from([tmdb])).remove(&tmdb)
}

/// [`film_shown_without_a_slot`] for each of `films`, by TMDB id, in one pass over the records.
pub(crate) fn films_shown_without_a_slot(
    records: &[(String, TorrentRecord)],
    present: &[&TorrentInfo],
    films: &HashSet<u64>,
) -> HashMap<u64, String> {
    let present_by_hash: HashMap<String, &TorrentInfo> = present
        .iter()
        .map(|t| (t.hash.to_ascii_lowercase(), *t))
        .collect();
    let holders = film_holders(records, &present_by_hash);
    let shown = |tmdb: &u64| Some((*tmdb, largest_holder(holders.get(tmdb)?, *tmdb)?.0));
    films.iter().filter_map(shown).collect()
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
/// language on its folder only). It goes by the tags alone, so the planners and dedup do not ask it
/// of a file whose stored tracks state a wanted language ([`Judged::states_the_language`]). The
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
/// no other file stands in while the listing does not show it. A show's are, per episode, the files
/// whose FIRST placed episode it is (what an episode copy serves), in the record's order, which is
/// the provider's; [`ServableCopy::serving`] says which of several serves it. A file kept for an
/// episode counts for each episode it is placed on: it holds the slots of all of them (rule 34 of
/// the unread-files design). Apart from those, per episode, the largest shown file without the wrong sound that carries it
/// after another episode (`later`), which only takes a slot off a file with the wrong sound (ruling
/// Y of the unread-files plan), and the episodes a shown file of the copy serves with the wrong
/// sound (`wrong`). A file too small to serve is in none of these, only in `placed`
/// ([`files_by_episode`]), which also has the files the listing does not show. `shown` are the
/// paths it does.
struct FileIndex<'a> {
    film: Option<&'a FileRecord>,
    placed: FilesByEpisode<'a>,
    shown: HashSet<&'a str>,
    by_episode: HashMap<(u32, u32), Vec<&'a FileRecord>>,
    later: HashMap<(u32, u32), &'a FileRecord>,
    wrong: HashSet<(u32, u32)>,
}

impl<'a> FileIndex<'a> {
    fn of(
        record: &'a TorrentRecord,
        torrent: &'a TorrentInfo,
        (is_movie, tmdb): (bool, u64),
        judged: &Judged,
    ) -> Self {
        let standing = |path: &str, season: u32, episode: u32| {
            let slot = crate::store::episode_slot(tmdb, season, episode);
            judged.standing(&torrent.hash, path, &slot)
        };
        let shown = listed_paths(torrent);
        let mut index = FileIndex {
            film: None,
            placed: FilesByEpisode::new(),
            shown,
            by_episode: HashMap::new(),
            later: HashMap::new(),
            wrong: HashSet::new(),
        };
        if is_movie {
            index.film = record
                .film_copy(tmdb)
                .filter(|f| index.shown.contains(f.path.as_str()));
            return index;
        }
        let listed = Some(&index.shown);
        index.placed = files_by_episode(judged, &torrent.hash, record, tmdb, listed);
        let placed = index.placed.iter();
        for ((season, episode), f) in
            placed.flat_map(|(&episode, of_it)| of_it.may_serve.iter().map(move |&f| (episode, f)))
        {
            if !index.shown.contains(f.path.as_str()) {
                continue;
            }
            let first = episodes_of(f).first() == Some(&(season, episode));
            let this = standing(&f.path, season, episode);
            let is_kept = this == Standing::Kept;
            if this == Standing::WrongSound {
                index.wrong.insert((season, episode));
            }
            if !(first || is_kept) {
                if this != Standing::WrongSound {
                    let later = index.later.entry((season, episode)).or_insert(f);
                    if f.bytes >= later.bytes {
                        *later = f;
                    }
                }
                continue;
            }
            let of_it = index.by_episode.entry((season, episode)).or_default();
            of_it.push(f);
        }
        index
    }

    /// The files that carry `episode` first.
    fn of_the_episode(&self, episode: (u32, u32)) -> &[&'a FileRecord] {
        self.by_episode.get(&episode).map_or(&[], Vec::as_slice)
    }

    /// The files this copy may serve a slot with: the film's copy (`episode` `None`), or each that
    /// carries `episode` first, and with `later_too` the file without the wrong sound that carries
    /// it after another.
    fn files_for(
        &self,
        episode: Option<(u32, u32)>,
        later_too: bool,
    ) -> impl Iterator<Item = &'a FileRecord> + '_ {
        let firsts = episode.map_or(&[][..], |ep| self.of_the_episode(ep));
        let later = episode
            .filter(|_| later_too)
            .and_then(|ep| self.later.get(&ep).copied());
        let film = self.film.filter(|_| episode.is_none());
        film.into_iter().chain(firsts.iter().copied()).chain(later)
    }
}

/// The quality a copy is served at from the file `path`: the recorded quality `record`, lowered on
/// each axis to what the file's name, or failing that its folders, show. `None` when nothing is
/// recorded. Its [`points::rank`] is the file's place among the copies of a slot. A file's quality
/// can be its whole release's: every file of a pack DMM fetched carries the quality the release was
/// fetched at, so a mixed-quality pack (a "complete series" with 1080p BluRay MKVs and a 480p
/// DVDRip `.avi`) would otherwise serve every episode at its best file's rank.
///
/// A resolution or source tier the file name tags caps the record's. An axis the file name leaves
/// untagged is taken from the nearest directory that tags it: a repackaged pack often tags only its
/// season folders (`Pack.1080p.BluRay/Season 5 [480p DVDRip]/Show - S05E01.avi`). When no directory
/// tags it either, the record's stands, so an engine release with untagged episode files keeps its
/// scraped quality. The resolution the size of the file's image gives is not capped, and counts before
/// both ([`QualitySummary::image_resolution`]).
///
/// A standard-definition source tag ([`sd_hints`]: DVD, a DVD remux included, PDTV, SDTV, DSR,
/// TVRip and VHSRip, plus HDTV and the XviD/DivX codecs, which scene naming leaves untagged only on
/// an SD release) stands for at most 576p unless the same name tags a resolution, so a scene
/// `show.s05e01.dvdrip.xvid-grp.avi` or `show.s01e01.hdtv.xvid-lol.avi` doesn't serve at its pack
/// record's 1080p BluRay. A DVD, PDTV, SDTV, DSR, TVRip or VHSRip tag also stands for the lowest
/// source tier (`release::parse` reads most of them as no source); HDTV keeps its tier, and
/// XviD/DivX tag none. A directory's cam word is not read as a cam source, since in a folder it is
/// far likelier a title word (`Body Cam/Season 1/`).
///
/// The file counts as checked only when the record is and the file is MKV/MP4 (the containers the
/// probe reads). The rest, the codec and the picture among it, stays the record's. Applied alike to
/// the served copy and to every candidate, so a repoint still strictly raises the slot's rank and
/// repeated passes converge. Neither its resolution nor its source is ever above the record's, but
/// its rank can be, where an admin gave the lower one more points.
pub(crate) fn served_quality(
    record: Option<&QualitySummary>,
    file_path: &str,
) -> Option<QualitySummary> {
    use crate::release::Source;
    let recorded = record?;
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
    Some(QualitySummary {
        resolution: resolution.map_or(recorded.resolution, |r| r.min(recorded.resolution)),
        source_tier: tier.map_or(recorded.source_tier, |t| t.min(recorded.source_tier)),
        unverified: recorded.unverified || !file.container.is_verifiable(),
        ..recorded.clone()
    })
}

/// The highest resolution a DVD holds (PAL; NTSC is 480), and the cap [`served_quality`] puts on any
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

/// Whether a copy may take an episode slot from the copy serving it, each given as a quality and
/// the file it would serve: [`points::takes_slot`] of the two files at their [`served_quality`], so
/// a copy of equal rank leaves the slot where it is. `observe`'s gate for a newly verified pack
/// meeting a slot another owned release serves. [`plan_selection_repoints`] asks the same, so it
/// never moves a slot back from what this gate chose. Both ask it only where
/// [`crate::languages::takes_slot`] leaves the answer to quality.
pub(crate) fn takes_slot_from(
    new: (Option<&QualitySummary>, &str),
    cur: (Option<&QualitySummary>, &str),
    prefs: &crate::config::QualityPrefs,
) -> bool {
    let served = |(q, path): (Option<&QualitySummary>, &str)| served_quality(q, path);
    points::takes_slot(served(new).as_ref(), served(cur).as_ref(), prefs)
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
) -> Option<&'a QualitySummary> {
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

/// What [`repoint_to_better_copies`] plans over `records`, `selection` and `present`: the slots
/// [`plan_missing_episode_slots`] and [`plan_missing_film_slots`] make, and the moves of
/// [`plan_selection_repoints`]. In the day after a language setting or the points changed no slot
/// moves, and only an episode several copies hold is given one, so a mistaken setting can be put
/// back (rule 14 of the unread-files design, rule 27 of the points design).
pub(crate) fn plan_slots(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    prefs: &crate::config::QualityPrefs,
    tables: &DecidedTables,
) -> (Vec<SlotCreation>, Vec<SlotRepoint>) {
    let decided = tables.decided();
    let mut creations = plan_missing_episode_slots(records, selection, present, prefs, decided);
    if tables.settling {
        return (creations, Vec::new());
    }
    creations.extend(plan_missing_film_slots(
        records, selection, present, prefs, decided,
    ));
    let repoints = plan_selection_repoints(records, selection, present, prefs, decided);
    (creations, repoints)
}

/// The move that gives `slot`, which a live pick holds, to a better copy in another torrent, when a
/// release turned up that may replace the pick (rule 12 of the points design): the one
/// [`plan_selection_repoints`] would make if nobody had picked the copy the slot serves. The copy
/// must be checked, of no ruled-out kind, and not of a release the pick passed over. `None` when
/// there is none, when no live pick holds the slot, or in the day in which no slot moves.
pub(crate) fn better_copy_than_the_pick(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    prefs: &crate::config::QualityPrefs,
    tables: &DecidedTables,
    slot: &str,
) -> Option<SlotRepoint> {
    let key = parse_slot(slot)?;
    let of_the_slot: Vec<_> = (selection.iter())
        .filter(|(named, _)| named == slot)
        .cloned()
        .collect();
    let held = &of_the_slot.first()?.1.hash;
    let decided = tables.decided();
    let refused = decided.refuses(held, key.tmdb, key.episode);
    if tables.settling || refused || !decided.picked(slot, held) {
        return None;
    }
    let passed_over = &tables.picks.get(slot)?.passed_over;
    let kind = match key.is_movie {
        true => crate::scraper::MediaKind::Movie,
        false => crate::scraper::MediaKind::Series,
    };
    let of_the_title: Vec<_> = (records.iter())
        .filter(|(_, rec)| rec.holds(kind, key.tmdb))
        .cloned()
        .collect();
    let mut picks = tables.picks.clone();
    picks.remove(slot);
    let unpicked = Decided {
        picks: &picks,
        ..decided
    };
    let mut present: Vec<&TorrentInfo> = (present.iter().copied())
        .filter(|t| {
            t.hash.eq_ignore_ascii_case(held)
                || !passed_over.iter().any(|h| h.eq_ignore_ascii_case(&t.hash))
        })
        .collect();
    loop {
        let plan = plan_selection_repoints(&of_the_title, &of_the_slot, &present, prefs, unpicked);
        let to = plan.into_iter().next()?;
        let hash = to.to.hash.clone();
        if hash.eq_ignore_ascii_case(held) {
            return None;
        }
        let record = of_the_title
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(&hash));
        let quality = record.and_then(|(h, rec)| {
            let rec = tables.judged.as_judged(h, rec);
            let files = rec.read_files().iter();
            let file = { files }.find(|file| file.path == to.to.file_path)?;
            served_quality(file.quality.as_ref(), &file.path)
        });
        if quality.is_some_and(|q| !q.unverified && !points::is_ruled_out(&q, prefs)) {
            return Some(to);
        }
        present.retain(|t| !t.hash.eq_ignore_ascii_case(&hash));
    }
}

/// The episodes of the show `tmdb` whose slot [`plan_slots`] moves onto, or makes on, a file that
/// has not the wrong sound. The upgrade pass leaves the wrong sound of such an episode to the
/// scan's repoint and searches for no replacement of it (ruling X of the unread-files plan).
pub(crate) fn episodes_given_the_right_sound(
    records: &[(String, TorrentRecord)],
    selection: &[(String, SelectionEntry)],
    present: &[&TorrentInfo],
    prefs: &crate::config::QualityPrefs,
    tables: &DecidedTables,
    tmdb: u64,
) -> HashSet<(u32, u32)> {
    let (creations, repoints) = plan_slots(records, selection, present, prefs, tables);
    let made = creations.into_iter().map(|c| (c.slot, c.to));
    let moved = repoints.into_iter().map(|r| (r.slot, r.to));
    made.chain(moved)
        .filter(|(slot, to)| {
            tables.judged.standing(&to.hash, &to.file_path, slot) != Standing::WrongSound
        })
        .filter_map(|(slot, _)| {
            let key = parse_slot(&slot)?;
            (!key.is_movie && key.tmdb == tmdb)
                .then_some(key.episode)
                .flatten()
        })
        .collect()
}

/// Have the slots of `selection` that name a torrent whose files the debrid service has lost
/// (`lost`, by torrent id) name the copy that serves meanwhile, for the tree alone: nothing is
/// stored, so a slot serves its own choice again once the files are back, and a pick keeps its
/// mark. The copy is the one the repoint would give the film or episode a slot on, had it none
/// ([`plan_missing_episode_slots`], [`plan_missing_film_slots`]), among the whole torrents of
/// `served`, the ones the tree serves, also in the day after a changed setting. Where those plan
/// none, because one whole copy is the only one, or none may take a slot, the slot stays as it is
/// and the tree shows a whole copy before the lost one (`vfs`, `DebridVfs::build_served`). So it
/// does while a table needed here cannot be read.
pub(crate) async fn stand_in_for_lost(
    store: &Store,
    selection: &mut crate::vfs::SelectionMap,
    served: &[crate::vfs::ShownTorrent],
    lost: &HashSet<String>,
    prefs: &crate::config::QualityPrefs,
) {
    let (gone, whole): (Vec<&TorrentInfo>, Vec<&TorrentInfo>) =
        (served.iter().map(|shown| &shown.info)).partition(|info| lost.contains(&info.id));
    let gone: HashSet<String> = (gone.iter())
        .map(|info| info.hash.to_ascii_lowercase())
        .collect();
    let on_a_lost_copy: HashMap<String, SlotKey> = (selection.iter())
        .filter(|(_, entry)| gone.contains(&entry.hash.to_ascii_lowercase()))
        .filter_map(|(slot, _)| Some((slot.clone(), parse_slot(slot)?)))
        .collect();
    if on_a_lost_copy.is_empty() {
        return;
    }
    let titles: HashSet<(bool, u64)> = (on_a_lost_copy.values())
        .map(|key| (key.is_movie, key.tmdb))
        .collect();
    let of_the_titles = |record: &TorrentRecord| {
        (record.titles.iter())
            .any(|t| titles.contains(&(t.kind == crate::scraper::MediaKind::Movie, t.tmdb_id)))
    };
    let mut records = store.all_torrents().await;
    records.retain(|(_, record)| of_the_titles(record));
    let now = crate::now_unix_secs();
    let mut tables = match DecidedTables::read(store, &records, prefs, now).await {
        Ok(tables) => tables,
        Err(e) => {
            warn!("selection: what an admin decided could not be read ({e}); the tree shows any whole copy in place of a lost one");
            return;
        }
    };
    let others: Vec<(String, SelectionEntry)> = (selection.iter())
        .filter(|(slot, _)| !on_a_lost_copy.contains_key(*slot))
        .map(|(slot, entry)| (slot.clone(), entry.clone()))
        .collect();
    tables.know_slots(&others);
    tables.settling = false;
    let decided = tables.decided();
    let films = plan_missing_film_slots(&records, &others, &whole, prefs, decided);
    let episodes = plan_missing_episode_slots(&records, &others, &whole, prefs, decided);
    for SlotCreation { slot, to } in films.into_iter().chain(episodes) {
        if on_a_lost_copy.contains_key(&slot) {
            selection.insert(slot, to);
        }
    }
}

/// Plan [`plan_missing_episode_slots`], [`plan_missing_film_slots`] and [`plan_selection_repoints`]
/// over the current library ([`plan_slots`]) and, when the library is idle (a new or moved slot
/// changes which file an episode shows, so it would cut off a stream of that episode), apply them.
/// Each write is a compare-and-set: a created slot only while the slot is still absent
/// ([`Store::create_selection_if_absent`]), a repoint only while the slot still holds what was
/// planned from ([`Store::repoint_selections_unless_picked`]), so a slot the upgrade engine or
/// `observe` wrote, or dedup cleared, since the plan is left alone. Torrents hidden
/// by repair are not candidates, and a wholesale-empty listing plans nothing. Nothing moves either
/// while what an admin decided cannot be read ([`DecidedTables::read`]). In the day after a language
/// setting or the points changed only the missing episode slots are made ([`plan_slots`]).
/// `current` is what the scan tick shows, of which only each torrent's listing is read. Returns how
/// many slots were created or moved; the VFS shows the change on the next scan tick.
pub async fn repoint_to_better_copies(
    store: &Store,
    read_activity: &ReadActivity,
    idle_window: Duration,
    hidden_ids: &HashSet<String>,
    current: &[crate::vfs::ShownTorrent],
    prefs: &crate::config::QualityPrefs,
) -> usize {
    let no_corrections = HashSet::new();
    let present = servable_torrents(
        current.iter().map(|shown| &shown.info),
        hidden_ids,
        &no_corrections,
    );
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
    let present = servable_torrents(present, hidden_ids, &corrections.unreadable);
    if present.is_empty() {
        return 0;
    }
    // What an admin decided: a picked slot stays (rule 18), a turned-away copy takes no slot and
    // gives its slots up to any other copy (rules 25 and 29), and an open pick's copy is left to
    // the pick job. Without them nothing moves this tick (decision 11 of the releases plan).
    let records = store.all_torrents().await;
    let now = crate::now_unix_secs();
    let decided = match DecidedTables::read(store, &records, prefs, now).await {
        Ok(decided) => decided,
        Err(e) => {
            warn!("selection: what an admin decided could not be read ({e}); no slot is moved this tick");
            return 0;
        }
    };
    let selection = store.all_selection().await;
    if decided.settling {
        debug!("selection: {SETTLING}; no slot is moved");
    }
    let (creations, plan) = plan_slots(&records, &selection, &present, prefs, &decided);
    if plan.is_empty() && creations.is_empty() {
        return 0;
    }
    if !read_activity.all_idle(idle_window).await {
        debug!(
            "selection: {} slot(s) could serve a better copy and {} film(s) or episode(s) are due a \
             slot — library not idle, deferring",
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
                    "selection: {} now served from {} ({}) — it had no slot",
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
/// to a live pick ([`Store::repoint_selections_unless_picked`]): a pick swapped in on the entry a
/// repoint was planned from, after `decided` was read, holds its slot (rule 18 of the releases
/// design). A pick the plan saw on that entry is named as one it may replace: the plan moves off it
/// only because the copy is turned away for the slot, its file has the wrong sound, or another file
/// is kept for the slot. The slots that leave a file for another one of its torrent are written
/// together or not at all ([`FileChoice::moves_to`]). Returns how many slots moved.
async fn write_repoints(store: &Store, plan: &[SlotRepoint], decided: Decided<'_>) -> usize {
    let mut steps: Vec<Vec<&SlotRepoint>> = Vec::new();
    for r in plan {
        let of_the_file = plan.iter().filter(|other| other.from == r.from);
        let together = { of_the_file }.any(|r| r.from.hash.eq_ignore_ascii_case(&r.to.hash));
        match steps.iter_mut().find(|step| step[0].from == r.from) {
            Some(step) if together => step.push(r),
            _ => steps.push(vec![r]),
        }
    }
    let mut moved = 0usize;
    for step in steps {
        let moves = step.iter().map(|r| crate::store::SlotMove {
            slot: r.slot.clone(),
            expected: r.from.clone(),
            new: r.to.clone(),
            unless: decided
                .may_write_over_the_pick(&r.slot, &r.from.hash)
                .then(|| r.from.hash.clone()),
        });
        let written = store.repoint_selections_unless_picked(moves.collect());
        let written = written.await;
        moved += step.len() * usize::from(matches!(written, Ok(true)));
        for r in step {
            match &written {
                Ok(true) => info!(
                    "selection: {} now served from {} ({}) instead of {} — a better copy is present",
                    r.slot,
                    short_hash(&r.to.hash),
                    r.to.file_path.rsplit('/').next().unwrap_or(&r.to.file_path),
                    short_hash(&r.from.hash)
                ),
                Ok(false) => debug!(
                    "selection: {} or one that moves with it changed since planning, or a pick holds it — left alone",
                    r.slot
                ),
                Err(e) => warn!("selection: repointing {} failed: {}", r.slot, e),
            }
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
            ..Default::default()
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

    /// The default acquisition prefs: `AUDIO_LANGUAGE=original`, resolved per title. No resolution
    /// is on "Never", so each counts for its points.
    fn prefs() -> crate::config::QualityPrefs {
        let limit = crate::config::MaxResolution::P2160;
        crate::config::QualityPrefs {
            audio: crate::config::AudioReq::Original,
            subtitle: crate::config::SubReq::None,
            points: points::Points::seeded(true, false, limit),
        }
    }

    fn q(resolution: u16, source_tier: i64) -> Option<QualitySummary> {
        Some(QualitySummary {
            cached: true,
            source_tier,
            resolution,
            unverified: false,
            ..Default::default()
        })
    }

    /// What [`served_quality`] reads of a file, whatever rank that gives it.
    #[derive(Debug, PartialEq)]
    struct ServedAs {
        resolution: u16,
        source_tier: i64,
        unverified: bool,
    }

    fn read_as(resolution: u16, source_tier: i64, checked: bool) -> ServedAs {
        ServedAs {
            resolution,
            source_tier,
            unverified: !checked,
        }
    }

    /// What a copy of the recorded quality `record` is served as from the file `path`.
    fn served_as(record: Option<&QualitySummary>, path: &str) -> ServedAs {
        let served = served_quality(record, path).expect("a recorded quality");
        ServedAs {
            resolution: served.resolution,
            source_tier: served.source_tier,
            unverified: served.unverified,
        }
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
        prefs: &crate::config::QualityPrefs,
    ) -> Vec<SlotRepoint> {
        plan_selection_repoints(
            &records(owned, present),
            selection,
            present,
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
        prefs: &crate::config::QualityPrefs,
    ) -> Vec<SlotCreation> {
        plan_missing_episode_slots(
            &records(owned, present),
            selection,
            present,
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

    /// A name can only take from the quality a file is recorded with: the served quality exceeds it
    /// in neither the resolution nor the source, and counts no unchecked copy as checked.
    #[test]
    fn served_quality_never_exceeds_the_recorded_one() {
        let unverified = Some(QualitySummary {
            unverified: true,
            ..q(1080, 6_000).unwrap()
        });
        let qualities = [
            None,
            q(1080, 6_000),
            q(720, 0),
            q(0, 8_000),
            q(2160, 8_000), // over a 1080p ceiling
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
                let Some(record) = quality else {
                    assert_eq!(served_quality(None, file), None, "{file}");
                    continue;
                };
                let served = served_as(Some(record), file);
                assert!(
                    served.resolution <= record.resolution
                        && served.source_tier <= record.source_tier
                        && served.unverified >= record.unverified,
                    "{file}: {served:?} exceeds {record:?}"
                );
            }
        }
    }

    /// `observe`'s pack gate ranks like the planner (rule 20 of the points design): an HEVC pack of
    /// a worse source, whose codec earns less than the source loses, or an unchecked one of the
    /// same resolution never takes a better single's slot, so the planner never has to move the
    /// slot back.
    #[test]
    fn takes_slot_from_ranks_by_the_points() {
        let hevc = |quality: Option<QualitySummary>| {
            Some(QualitySummary {
                codec: Some(crate::points::Codec::Hevc),
                ..quality.unwrap()
            })
        };
        let single = q(1080, 8_000); // a REMUX x264 single
        let bluray_hevc_pack = hevc(q(1080, 6_000));
        assert!(!takes_slot_from(
            (
                bluray_hevc_pack.as_ref(),
                "P/Show.S01E01.1080p.BluRay.x265.mkv"
            ),
            (single.as_ref(), "Show.S01E01.1080p.REMUX.mkv"),
            &prefs(),
        ));
        let unchecked_pack = Some(QualitySummary {
            unverified: true,
            ..hevc(q(1080, 8_000)).unwrap()
        });
        assert!(!takes_slot_from(
            (unchecked_pack.as_ref(), "P/Show.S01E01.mkv"),
            (single.as_ref(), "Show.S01E01.mkv"),
            &prefs(),
        ));
        // A higher rank takes it, and at an equal one the slot stays.
        for higher in [q(2160, 3_000), hevc(q(1080, 8_000))] {
            assert!(takes_slot_from(
                (higher.as_ref(), "P/Show.S01E01.mkv"),
                (single.as_ref(), "Show.S01E01.mkv"),
                &prefs(),
            ));
        }
        assert!(!takes_slot_from(
            (q(1080, 8_000).as_ref(), "P/Show.S01E01.mkv"),
            (single.as_ref(), "Show.S01E01.mkv"),
            &prefs(),
        ));
        // The file the pack would serve counts, not its best one.
        assert!(!takes_slot_from(
            (
                hevc(q(1080, 8_000)).as_ref(),
                "P/Show.S01E01.480p.DVDRip.XviD.avi"
            ),
            (single.as_ref(), "Show.S01E01.mkv"),
            &prefs(),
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
                rec(MediaKind::Series, 7, pack_eps, q(1080, 6_000)),
            ),
            (
                "remux".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(1080, 8_000)),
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
        let plan = repoints(&owned, &selection, &[&pack, &remux], &prefs());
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
        assert!(repoints(&owned, &after, &[&pack, &remux], &prefs()).is_empty());
    }

    /// Only a STRICTLY better rank moves a slot: a copy of the same rank and a worse one leave it
    /// alone.
    #[test]
    fn equal_or_worse_copies_never_move_a_slot() {
        for other in [
            q(1080, 6_000), // same rank
            q(720, 8_000),  // lower resolution
            q(1080, 0),     // same resolution, untagged source
            None,           // no recorded quality
        ] {
            let owned = vec![
                (
                    "cur".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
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
                repoints(&owned, &selection, &[&cur, &alt], &prefs()).is_empty(),
                "{other:?} must not take the slot"
            );
        }
    }

    /// A checked copy beats an unverified one of the same resolution and tier (the rank's last axis).
    #[test]
    fn a_checked_copy_takes_a_slot_from_an_unverified_one_of_equal_quality() {
        let mut unchecked = q(1080, 3_000);
        unchecked.as_mut().unwrap().unverified = true;
        let owned = vec![
            (
                "avi".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), unchecked),
            ),
            (
                "mkv".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000)),
            ),
        ];
        let avi = info("avi", &[("Show.S01E01.avi", 1)]);
        let mkv = info("mkv", &[("Show.S01E01.mkv", 1)]);
        let selection = vec![(episode_slot(7, 1, 1), sel("avi", "Show.S01E01.avi"))];
        let plan = repoints(&owned, &selection, &[&avi, &mkv], &prefs());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].to, sel("mkv", "Show.S01E01.mkv"));
    }

    /// The best of several better copies wins: highest rank, then the smallest hash.
    #[test]
    fn the_best_better_copy_wins() {
        let owned = vec![
            (
                "cur".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
            ),
            (
                "zremux".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000)),
            ),
            (
                "aremux".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000)),
            ),
        ];
        let infos: Vec<TorrentInfo> = ["cur", "bluray", "zremux", "aremux"]
            .iter()
            .map(|h| info(h, &[(&format!("{h}/Show.S01E01.mkv"), 1)]))
            .collect();
        let refs: Vec<&TorrentInfo> = infos.iter().collect();
        let selection = vec![(episode_slot(7, 1, 1), sel("cur", "cur/Show.S01E01.mkv"))];
        let plan = repoints(&owned, &selection, &refs, &prefs());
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
                    rec(MediaKind::Series, 7, eps(1, 2), q(720, 3_000)),
                ),
                (
                    "better".to_string(),
                    rec(MediaKind::Series, 7, eps(1, 2), q(1080, 8_000)),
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
            repoints(&base(), &selection, &[&cur, &better], &prefs()).len(),
            1,
            "control: the better copy takes the slot"
        );

        let mut pending = base();
        pending[1].1.status = OwnedStatus::Pending;
        assert!(repoints(&pending, &selection, &[&cur, &better], &prefs()).is_empty());

        assert!(
            repoints(&base(), &selection, &[&cur], &prefs()).is_empty(),
            "an absent copy can't serve"
        );

        let mut other_title = base();
        other_title[1].1.request.tmdb_id = 8;
        assert!(repoints(&other_title, &selection, &[&cur, &better], &prefs()).is_empty());

        let no_file = info("better", &[("B/Show.S01E02.mkv", 5)]);
        assert!(
            repoints(&base(), &selection, &[&cur, &no_file], &prefs()).is_empty(),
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
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a file of it named S01E01 is no copy of E01 unless it is placed on E01"
        );

        let mut unread = placed_from_better.clone();
        unread[1].1 = TorrentRecord::single_title(&base()[1].1);
        assert!(
            plan_selection_repoints(&unread, &selection, &[&cur, &better], &prefs(), undecided())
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
                &prefs(),
                undecided()
            )
            .is_empty(),
            "a slot serving a copy whose files are unread is left alone"
        );

        let mut cur_pending = base();
        cur_pending[0].1.status = OwnedStatus::Pending;
        assert!(
            repoints(&cur_pending, &selection, &[&cur, &better], &prefs()).is_empty(),
            "a slot serving an unsettled copy is left to observe"
        );
        assert!(
            repoints(&base(), &selection, &[&better], &prefs()).is_empty(),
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
                rec(MediaKind::Series, 7, avi_eps, q(0, 0)),
            ),
            (
                "web".to_string(),
                rec(MediaKind::Series, 7, eps(1, 3), q(0, 3_000)),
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
        let plan = creations(&owned, &selection, &[&avi, &web], &prefs());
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
        assert!(creations(&owned, &after, &[&avi, &web], &prefs()).is_empty());
        assert!(repoints(&owned, &after, &[&avi, &web], &prefs()).is_empty());
    }

    /// A double-episode file serves both its episodes, so the slot created for its first episode
    /// comes with one for the second, as `observe` slots every episode a file carries. Otherwise the
    /// VFS would keep the other copy's double file for the second episode.
    #[test]
    fn a_created_slot_covers_every_episode_of_a_multi_episode_file() {
        let owned = vec![
            (
                "good".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(1080, 6_000)),
            ),
            (
                "poor".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(480, 3_000)),
            ),
        ];
        let good = info("good", &[("G/Show.S01E01E02.1080p.BluRay.mkv", 2)]);
        let poor = info("poor", &[("P/Show.S01E01E02.480p.WEB.mkv", 9)]);
        let plan = creations(&owned, &[], &[&good, &poor], &prefs());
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
                rated(episode_file(seven, 2_000, 7, &[(1, 1)]), q(1080, 6_000)),
                rated(episode_file(eight, 9_000, 8, &[(1, 1)]), q(2160, 8_000)),
            ],
        );
        let (web_record, web) = read_torrent(
            "web",
            vec![show(7, "Seven", "2010")],
            vec![rated(
                episode_file(web_path, 3_000, 7, &[(1, 1)]),
                q(720, 3_000),
            )],
        );
        let records = vec![two_record, web_record];
        assert_eq!(
            plan_missing_episode_slots(&records, &[], &[&two, &web], &prefs(), undecided()),
            vec![SlotCreation {
                slot: episode_slot(7, 1, 1),
                to: sel("two", seven),
            }],
            "show 8 has one copy and gets no slot"
        );
        let on_web = vec![(episode_slot(7, 1, 1), sel("web", web_path))];
        assert_eq!(
            plan_selection_repoints(&records, &on_web, &[&two, &web], &prefs(), undecided()),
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
                rated(episode_file(pilot, 2_000, 7, &[(1, 1)]), q(1080, 6_000)),
                rated(
                    episode_file(
                        "Pack/Season 01/E02 - Two.1080p.BluRay.mkv",
                        2_000,
                        7,
                        &[(1, 2)],
                    ),
                    q(1080, 6_000),
                ),
            ],
        );
        assert!(crate::vfs::parse_se_all("E01 - Pilot.1080p.BluRay.mkv").is_empty());
        let (web_record, web) = read_torrent(
            "web",
            vec![show(7, "Seven", "2010")],
            vec![rated(
                episode_file(web_path, 3_000, 7, &[(1, 1)]),
                q(720, 3_000),
            )],
        );
        let records = vec![pack_record, web_record];
        assert_eq!(
            plan_missing_episode_slots(&records, &[], &[&pack, &web], &prefs(), undecided()),
            vec![SlotCreation {
                slot: episode_slot(7, 1, 1),
                to: sel("pack", pilot),
            }],
            "E02 has one copy and gets no slot"
        );
        let on_web = vec![(episode_slot(7, 1, 1), sel("web", web_path))];
        assert_eq!(
            plan_selection_repoints(&records, &on_web, &[&pack, &web], &prefs(), undecided()),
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
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, tier)),
            )
        };
        let a = info("a", &[("A/Show.S01E01.1080p.WEB.mkv", 2)]);
        let b = info("b", &[("B/Show.S01E01.1080p.BluRay.mkv", 2)]);
        assert!(creations(&[show("a", 3_000)], &[], &[&a], &prefs()).is_empty());
        let mut pending = show("b", 6_000);
        pending.1.status = OwnedStatus::Pending;
        assert!(creations(&[show("a", 3_000), pending], &[], &[&a, &b], &prefs()).is_empty());
        assert!(creations(&[show("a", 3_000), show("b", 6_000)], &[], &[&a], &prefs()).is_empty());
        let film = |h: &str| {
            (
                h.to_string(),
                rec(MediaKind::Movie, 9, vec![], q(1080, 3_000)),
            )
        };
        let fa = info("fa", &[("Film.2020.1080p.WEB.mkv", 2)]);
        let fb = info("fb", &[("Film.2020.1080p.BluRay.mkv", 2)]);
        assert!(creations(&[film("fa"), film("fb")], &[], &[&fa, &fb], &prefs()).is_empty());
        // Both settled and present: the BluRay copy gets the slot.
        let plan = creations(
            &[show("a", 3_000), show("b", 6_000)],
            &[],
            &[&a, &b],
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
    /// language. When only one copy qualifies it still gets the slot, which hides the other copy's
    /// file.
    #[test]
    fn a_created_slot_skips_a_copy_in_the_wrong_language() {
        let english = |mut r: TitleCopy| {
            r.request.original_language = Some("en".into());
            r
        };
        let owned = vec![
            (
                "web".to_string(),
                english(rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000))),
            ),
            (
                "rus".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
            ),
        ];
        let web = info("web", &[("W/Show.S01E01.1080p.WEB.mkv", 4)]);
        let mut rus = info("rus", &[("R/Show.S01E01.1080p.BluRay.mkv", 8)]);
        rus.filename = "Show.S01.1080p.BluRay.RUS".into();
        let plan = creations(&owned, &[], &[&web, &rus], &prefs());
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0].to.hash, "web",
            "the English copy serves the English show"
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
            repoint_to_better_copies(&store, &busy, window, &HashSet::new(), &current, &prefs())
                .await,
            0
        );
        assert_eq!(store.get_selection(episode_slot(7, 1, 1)).await, None);
        let idle = ReadActivity::without_startup_grace();
        assert_eq!(
            repoint_to_better_copies(&store, &idle, window, &HashSet::new(), &current, &prefs())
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
                    &rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
                    Some(&pack),
                ),
            )
            .await
            .unwrap();
        store
            .put_torrent(
                "remux".into(),
                placed(
                    &rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000)),
                    Some(&remux),
                ),
            )
            .await
            .unwrap();
        store
            .put_selection(episode_slot(7, 1, 1), sel("pack", "Show.S01E01.BluRay.mkv"))
            .await
            .unwrap();
        crate::languages::fixtures::read_every_file(&store).await;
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
            repoint_to_better_copies(&store, &busy, window, &HashSet::new(), &current, &prefs())
                .await,
            0
        );
        let idle = ReadActivity::without_startup_grace();
        let hidden: HashSet<String> = ["id-remux".to_string()].into_iter().collect();
        assert_eq!(
            repoint_to_better_copies(&store, &idle, window, &hidden, &current, &prefs()).await,
            0
        );
        assert_eq!(
            repoint_to_better_copies(&store, &idle, window, &HashSet::new(), &[], &prefs()).await,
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
            repoint_to_better_copies(&store, &idle, window, &HashSet::new(), &current, &prefs())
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
                    &rec(MediaKind::Series, 7, eps(1, 1), q(1080, 8_000)),
                    Some(&other),
                ),
            )
            .await
            .unwrap();
        crate::languages::fixtures::read_every_file(&store).await;
        current.extend(crate::tasks::test_support::shown_as_identified(vec![(
            other, meta,
        )]));
        assert_eq!(
            repoint_to_better_copies(&store, &idle, window, &HashSet::new(), &current, &prefs())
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
                rec(MediaKind::Movie, 5, vec![], q(1080, 3_000)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(1080, 6_000)),
            ),
        ];
        let web = info("web", &[("Film.1080p.WEB.mkv", 3)]);
        let bluray = info(
            "bluray",
            &[("Film/sample.mkv", 1), ("Film/Film.1080p.BluRay.mkv", 8)],
        );
        let selection = vec![(movie_slot(5), sel("web", "Film.1080p.WEB.mkv"))];
        let plan = repoints(&owned, &selection, &[&web, &bluray], &prefs());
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
    /// per-plan file index: of files of one rank the largest listed file whose FIRST placed episode is
    /// the slot's episode (the first of equally large ones, as the tree shows), or for a movie the film's
    /// copy, which placing makes the last of its equally large video files. An episode the pack has
    /// no listed file for (only a sample) is not repointed.
    #[test]
    fn a_pack_serving_several_slots_serves_each_its_own_largest_file() {
        let owned = vec![
            (
                "cur".to_string(),
                rec(MediaKind::Series, 7, eps(1, 4), q(720, 3_000)),
            ),
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, eps(1, 4), q(1080, 8_000)),
            ),
            (
                "web".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(720, 3_000)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(1080, 6_000)),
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
        let plan = repoints(&owned, &selection, &[&cur, &pack, &web, &bluray], &prefs());
        let to: Vec<_> = plan
            .iter()
            .map(|r| (r.slot.clone(), r.to.clone()))
            .collect();
        let mut expected = vec![
            (episode_slot(7, 1, 1), sel("pack", "P/a/Show.S01E01.mkv")),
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
            let mut quality = q(resolution, 6_000);
            quality.as_mut().unwrap().unverified = true;
            rec(MediaKind::Series, 7, eps(1, 2), quality)
        };
        let single = rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000));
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
            repoints(&owned, &selection, &[&pack, &web], &prefs()).is_empty(),
            "a checked 1080p copy keeps its slot against an unchecked 1080p pack of a higher tier"
        );

        let owned = vec![
            ("pack".to_string(), unchecked_pack(2160)),
            ("web".to_string(), single),
        ];
        let plan = repoints(&owned, &selection, &[&pack, &web], &prefs());
        assert_eq!(plan.len(), 1, "a higher resolution still takes the slot");
        assert_eq!(plan[0].to, sel("pack", "P/Show.S01E01.avi"));
    }

    /// Rules 20 and 26 of the points design, for an episode at 2160p and at 1080p: its slot goes to
    /// the one with more points, from either of them, and so does a slot that is made for it. With
    /// 2160p on "Never" both go to the 1080p one.
    #[test]
    fn a_2160p_copy_takes_and_gives_a_slot_by_its_points_unless_2160p_is_on_never() {
        let owned = vec![
            (
                "uhd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(2160, 6_000)),
            ),
            (
                "hd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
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
        let on_hd = sel("hd", "Show.S01E01.1080p.mkv");
        let on_uhd = sel("uhd", "U/Show.S01E01.2160p.mkv");
        let slot = || episode_slot(7, 1, 1);
        type Change = fn(&mut points::Points);
        let cases: [(&str, Change, &SelectionEntry); 3] = [
            ("allowed", |_| {}, &on_uhd),
            ("Never", |p| p.p2160.never = true, &on_hd),
            ("fewer points", |p| p.p2160.points = 900, &on_hd),
        ];
        for (case, change, best) in cases {
            let mut prefs = prefs();
            change(&mut prefs.points);
            for from in [&on_hd, &on_uhd] {
                let selection = vec![(slot(), from.clone())];
                let plan = repoints(&owned, &selection, &[&uhd, &hd], &prefs);
                let to: Vec<&SelectionEntry> = plan.iter().map(|r| &r.to).collect();
                let moves = (from != best).then_some(best);
                assert_eq!(to, Vec::from_iter(moves), "{case}, from {}", from.hash);
            }
            // The first episode without its slot gets one on the same copy.
            let plan = creations(&owned, &[], &[&uhd, &hd], &prefs);
            assert_eq!(plan.len(), 1, "{case}");
            assert_eq!(&plan[0].to, best, "{case}");
        }
    }

    /// A copy tagged only with another audio language never takes a slot from the copy it serves,
    /// exactly as the upgrade engine never stages one (`release::wrong_audio_language` under the
    /// title's resolved `AUDIO_LANGUAGE`).
    /// A copy that also carries the title's language, or no language tag, still takes the slot, and
    /// under the default `AUDIO_LANGUAGE=original` with no language recorded for the title the check
    /// is inert.
    #[test]
    fn a_wrong_language_copy_takes_no_slot() {
        let english = |mut r: TitleCopy| {
            r.request.original_language = Some("en".into());
            r
        };
        let served = english(rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000)));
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
                    rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
                ),
            ]
        };

        let rus = bluray("Show.S01.1080p.BluRay.RUS");
        assert!(
            repoints(&owned(served.clone()), &selection, &[&web, &rus], &prefs()).is_empty(),
            "a Russian-only copy must not serve an English show"
        );

        for name in ["Show.S01.1080p.BluRay.RUS.ENG", "Show.S01.1080p.BluRay"] {
            let t = bluray(name);
            let plan = repoints(&owned(served.clone()), &selection, &[&web, &t], &prefs());
            assert_eq!(plan.len(), 1, "{name}: the better copy takes the slot");
            assert_eq!(plan[0].to.hash, "bluray");
        }

        // No language recorded anywhere for the title: inert, as for acquisition.
        let unknown = rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000));
        assert_eq!(
            repoints(&owned(unknown), &selection, &[&web, &rus], &prefs()).len(),
            1
        );

        // The served record lacks a language but another record of the title has one.
        let mut group = owned(rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000)));
        group.push((
            "other".to_string(),
            english(rec(MediaKind::Series, 7, vec![(1, 2)], q(1080, 3_000))),
        ));
        assert!(
            repoints(&group, &selection, &[&web, &rus], &prefs()).is_empty(),
            "the title's language is taken from any record of the group"
        );
    }

    /// A pack may tag a season's audio language on its folder only (`Season 2 [German]/`), so the
    /// language test reads the file's directories as well as its torrent and file names. A
    /// subtitle language on a folder is no audio language.
    #[test]
    fn a_language_tagged_on_a_folder_counts_for_the_files_under_it() {
        let mut served = rec(MediaKind::Series, 7, vec![(2, 1)], q(1080, 3_000));
        served.request.original_language = Some("en".into());
        let owned = vec![
            ("web".to_string(), served),
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, vec![(1, 1), (2, 1)], q(1080, 6_000)),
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
            repoints(&owned, &selection, &[&web, &german], &prefs()).is_empty(),
            "a German-only season must not serve an English show"
        );
        for folder in ["Season 2", "Season 2 [German Subs]"] {
            let t = pack(folder);
            assert_eq!(
                repoints(&owned, &selection, &[&web, &t], &prefs()).len(),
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
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000)),
            ),
            (
                "bluray".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 6_000)),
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
            repoints(&owned, &selection, &[&web, &rus], &english).is_empty(),
            "AUDIO_LANGUAGE=en keeps a Russian-only copy off the slot"
        );
        assert_eq!(
            repoints(&owned, &selection, &[&web, &rus], &prefs()).len(),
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
                rec(MediaKind::Series, 7, eps(1, 1), q(1080, 3_000)),
            ),
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, vec![(1, 1), (5, 10)], q(1080, 6_000)),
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
            repoints(&owned, &selection, &[&single, &good], &prefs()).len(),
            1,
            "control: a BluRay MKV episode file beats the WEB single"
        );

        let dvd = pack_with("Show.S01E01.480p.DVDRip.XviD.avi");
        assert!(
            repoints(&owned, &selection, &[&single, &dvd], &prefs()).is_empty(),
            "the pack's 480p .avi must not take the slot from a 1080p single"
        );

        let avi = pack_with("Show.S01E01.1080p.BluRay.avi");
        assert!(
            repoints(&owned, &selection, &[&single, &avi], &prefs()).is_empty(),
            "an unchecked .avi at the same resolution must not take a checked slot"
        );

        // A slot already serving the pack's 480p file moves to the 1080p single.
        let on_dvd = vec![(
            episode_slot(7, 1, 1),
            sel("pack", "Pack/Show.S01E01.480p.DVDRip.XviD.avi"),
        )];
        let plan = repoints(&owned, &on_dvd, &[&single, &dvd], &prefs());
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
        assert!(repoints(&owned, &moved, &[&single, &dvd], &prefs()).is_empty());
    }

    /// A repackaged "complete series" tags its quality on the season folders and leaves the episode
    /// files untagged. A file name's untagged axis comes from the nearest directory that tags it
    /// (still capped by the record), and only then from the record; a tag in the file name itself
    /// wins over any directory, and the container still comes from the file name alone.
    #[test]
    fn served_quality_reads_an_untagged_axis_from_the_nearest_directory_that_tags_it() {
        let bluray = q(1080, 6_000);
        // A DVD source is the lowest tier (see the DVD test below), so the torrent folder's BluRay
        // never reaches a file in the DVDRip season folder.
        assert_eq!(
            served_as(bluray.as_ref(), FOLDER_TAGGED_S05E01),
            read_as(480, 0, false)
        );
        // Real-Debrid paths start with a `/`.
        assert_eq!(
            served_as(
                bluray.as_ref(),
                "/Show.Complete.1080p.BluRay/Season 5 [480p DVDRip]/Show - S05E01 - Title.mkv"
            ),
            read_as(480, 0, true)
        );
        // The nearest tagging directory wins over an outer one.
        assert_eq!(
            served_as(
                q(2160, 8_000).as_ref(),
                "Show.2160p.REMUX/Season 1 [720p WEB-DL]/Show - S01E01.mkv"
            ),
            read_as(720, 3_000, true)
        );
        // A tag in the file name wins over any directory.
        assert_eq!(
            served_as(
                bluray.as_ref(),
                "Season 1 [480p HDTV]/Show.S01E01.1080p.WEB.mkv"
            ),
            read_as(1080, 3_000, true)
        );
        // A directory never raises an axis above the record's.
        assert_eq!(
            served_as(
                q(720, 3_000).as_ref(),
                "Show.S01.2160p.REMUX/Show - S01E01.mkv"
            ),
            read_as(720, 3_000, true)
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
            served_as(bluray.as_ref(), "Body Cam/Season 1/Body Cam - S01E01.mkv"),
            read_as(1080, 6_000, true)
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
            served_as(
                bluray.as_ref(),
                "Web of Lies/Season 1/Web of Lies - S01E01.mkv"
            ),
            read_as(1080, 6_000, true)
        );
        for path in [
            "Show.Complete.1080p.WEB/Season 1/Show - S01E01.mkv",
            "Show.Complete.WEB-DL/Show - S01E01.mkv",
            "Show.Complete.WEB.x264-GRP/Show - S01E01.mkv",
        ] {
            assert_eq!(
                served_as(bluray.as_ref(), path),
                read_as(1080, 3_000, true),
                "{path}"
            );
        }
        // No directory tags anything: the record's axes, as before.
        assert_eq!(
            served_as(bluray.as_ref(), "Show/Season 1/Show - S01E01.mkv"),
            read_as(1080, 6_000, true)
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
        let bluray = q(1080, 6_000);
        for (name, expected) in [
            ("show.s01e01.hdtv.xvid-lol.avi", read_as(576, 1_000, false)),
            ("Show.S01E01.HDTVRip.mkv", read_as(576, 1_000, true)),
            ("show.s01e01.pdtv.xvid.avi", read_as(576, 0, false)),
            ("show.s01e01.dsr.xvid.avi", read_as(576, 0, false)),
            ("Show.S01E01.DSRip.mkv", read_as(576, 0, true)),
            ("Show.S01E01.SDTV.mkv", read_as(576, 0, true)),
            ("Show.S01E01.TVRip.mkv", read_as(576, 0, true)),
            ("Show.S01E01.TV-Rip.mkv", read_as(576, 0, true)),
            ("Show.S01E01.VHSRip.avi", read_as(576, 0, false)),
            ("Show.S01E01.DVDRemux.mkv", read_as(576, 0, true)),
            ("Show.S01E01.DVD.REMUX.mkv", read_as(576, 0, true)),
            ("show.s01e01.xvid-grp.avi", read_as(576, 6_000, false)),
            ("Show.S01E01.DivX.avi", read_as(576, 6_000, false)),
            // An explicit resolution wins.
            (
                "show.s01e01.720p.hdtv.x264-grp.mkv",
                read_as(720, 1_000, true),
            ),
            ("Show.S01E01.720p.XviD.avi", read_as(720, 6_000, false)),
            // A folder's SD tag counts for a file that tags nothing.
            (
                "Show.S01.HDTV.XviD/Show - S01E01.avi",
                read_as(576, 1_000, false),
            ),
        ] {
            assert_eq!(served_as(bluray.as_ref(), name), expected, "{name}");
        }
    }

    /// A DVD is standard definition, and `release::parse` reads `DVDRip` as no source at all, so a
    /// scene `DVDRip.XviD` episode that tags no resolution would serve at its pack record's 1080p
    /// BluRay. A name (the file's, or failing that the nearest folder's) that tags a DVD source is
    /// read as at most 576p when it tags no resolution, at the lowest source tier, still capped by
    /// the record. `HD-DVD` is high definition and no DVD.
    #[test]
    fn a_dvd_source_with_no_resolution_tag_serves_as_standard_definition() {
        let bluray = q(1080, 6_000);
        assert_eq!(
            served_as(bluray.as_ref(), SCENE_DVDRIP_S05E01),
            read_as(576, 0, false)
        );
        // A folder's DVD tag counts for a file that tags nothing.
        assert_eq!(
            served_as(
                bluray.as_ref(),
                "Show.Complete.1080p.BluRay/Season 5 [DVDRip]/Show - S05E01 - Title.mkv"
            ),
            read_as(576, 0, true)
        );
        for name in [
            "Show.S05E01.DVD-Rip.mkv",
            "Show S05E01 DVD.mkv",
            "Show_S05E01_DVD9.mkv",
            "Show.S05E01.DVD5.mkv",
            "Show.S05E01.DVDR.mkv",
        ] {
            assert_eq!(
                served_as(bluray.as_ref(), name),
                read_as(576, 0, true),
                "{name}"
            );
        }
        // An explicit resolution wins over the DVD tag (an upscaled DVDRip), in the file name or
        // in a folder.
        assert_eq!(
            served_as(bluray.as_ref(), "Show.S05E01.720p.DVDRip.mkv"),
            read_as(720, 0, true)
        );
        assert_eq!(
            served_as(bluray.as_ref(), "Season 5 [480p]/Show.S05E01.DVDRip.mkv"),
            read_as(576, 0, true),
            "the file's own DVD tag is nearer than the folder's resolution"
        );
        // The record still caps, and an unknown record stays unknown.
        assert_eq!(
            served_as(q(480, 1_000).as_ref(), SCENE_DVDRIP_S05E01),
            read_as(480, 0, false)
        );
        assert_eq!(
            served_as(q(0, 0).as_ref(), SCENE_DVDRIP_S05E01),
            read_as(0, 0, false)
        );
        // HD DVD is high definition, and a word merely containing `dvd` tags nothing.
        for name in [
            "Movie.2006.HD-DVD.x264.mkv",
            "Movie.2006.HDDVD.x264.mkv",
            "Movie.2006.HD.DVD.x264.mkv",
            "Show/MyDVDCollection/Show - S01E01.mkv",
        ] {
            assert_eq!(
                served_as(bluray.as_ref(), name),
                read_as(1080, 6_000, true),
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
                rec(MediaKind::Series, 7, vec![(5, 1)], q(720, 3_000)),
            ),
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, vec![(1, 1), (5, 1)], q(1080, 6_000)),
            ),
        ];
        let pack = info("pack", &[(FOLDER_TAGGED_S01E01, 9), (s05e01, 2)]);
        let single = info("single", &[("Show.S05E01.720p.WEB.mkv", 4)]);
        let on_single = vec![(
            episode_slot(7, 5, 1),
            sel("single", "Show.S05E01.720p.WEB.mkv"),
        )];
        assert!(
            repoints(&owned, &on_single, &[&single, &pack], &prefs()).is_empty(),
            "the pack's SD {s05e01} must not take the slot from a 720p single"
        );
        let on_pack = vec![(episode_slot(7, 5, 1), sel("pack", s05e01))];
        assert_eq!(
            repoints(&owned, &on_pack, &[&single, &pack], &prefs()),
            vec![SlotRepoint {
                slot: episode_slot(7, 5, 1),
                from: sel("pack", s05e01),
                to: sel("single", "Show.S05E01.720p.WEB.mkv"),
            }]
        );
        // `observe`'s pack gate ranks the same way.
        assert!(!takes_slot_from(
            (q(1080, 6_000).as_ref(), s05e01),
            (q(720, 3_000).as_ref(), "Show.S05E01.720p.WEB.mkv"),
            &prefs(),
        ));
    }

    /// Dedup ranks a copy's coverage of an episode at its [`served_quality`] too: the folder-tagged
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
                rec(MediaKind::Series, 7, vec![(5, 1)], q(720, 3_000)),
            ),
            (
                "pack".to_string(),
                rec(MediaKind::Series, 7, vec![(1, 1), (5, 1)], q(1080, 6_000)),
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
                q(1080, 3_000),
            )],
        );
        let pack = |e02| {
            read_torrent(
                "pack",
                vec![show_7.clone()],
                vec![
                    rated(
                        episode_file("Pack/Show.S01E01.mkv", 4_000, 7, &[(1, 1)]),
                        q(1080, 6_000),
                    ),
                    rated(
                        episode_file("Pack/Show.S01E02.mkv", 2_000, 7, &[(1, 2)]),
                        e02,
                    ),
                ],
            )
        };
        let selection = vec![(episode_slot(7, 1, 2), sel("single", "Show.S01E02.mkv"))];
        for (e02, moves) in [(q(720, 3_000), false), (q(1080, 6_000), true)] {
            let (single_record, single_info) = single.clone();
            let (pack_record, pack_info) = pack(e02);
            let records = vec![single_record, pack_record];
            let repoints = plan_selection_repoints(
                &records,
                &selection,
                &[&single_info, &pack_info],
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
                q(1080, 3_000),
            )],
        );
        let pack = read_torrent(
            "pack",
            vec![show_7],
            vec![
                rated(
                    episode_file("Pack/Show.S01E01.mkv", 4_000, 7, &[(1, 1)]),
                    q(1080, 6_000),
                ),
                rated(
                    episode_file("Pack/Show.S01E02.mkv", 2_000, 7, &[(1, 2)]),
                    q(720, 3_000),
                ),
            ],
        );
        assert_eq!(
            pack.0 .1.quality_of(MediaKind::Series, 7),
            q(1080, 6_000).as_ref()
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
            plan_selection_repoints(&records, &on_pack, &[&single, &pack], &prefs(), undecided()),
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
            plan_missing_episode_slots(&records, &[], &[&single, &pack], &prefs(), undecided()),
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
                rated(film_file(SET_SKYFALL, FEATURE + 1, SKYFALL), q(1080, 6_000)),
                rated(film_file(SET_QUANTUM, FEATURE, QUANTUM), q(1080, 6_000)),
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
        let (web_record, web) = quantum("web", web_path, q(1080, 3_000));
        let records = vec![set_record, web_record];
        let on_web = vec![(movie_slot(QUANTUM), sel("web", web_path))];
        let plan = plan_selection_repoints(&records, &on_web, &[&set, &web], &prefs(), undecided());
        assert_eq!(
            plan,
            vec![SlotRepoint {
                slot: movie_slot(QUANTUM),
                from: sel("web", web_path),
                to: sel("bond", SET_QUANTUM),
            }]
        );
        let moved = vec![(movie_slot(QUANTUM), plan[0].to.clone())];
        assert!(
            plan_selection_repoints(&records, &moved, &[&set, &web], &prefs(), undecided())
                .is_empty()
        );
    }

    /// Rule 41: a film's slot on its copy inside a set moves off it onto a better single-film copy.
    /// Only that film's slot moves: the set's other film keeps its slot on the set.
    #[test]
    fn off_a_set_onto_a_better_single_copy() {
        let remux_path = "Quantum.of.Solace.2008.1080p.REMUX.mkv";
        let (set_record, set) = bond_set();
        let (remux_record, remux) = quantum("remux", remux_path, q(1080, 8_000));
        let records = vec![set_record, remux_record];
        let on_set = vec![
            (movie_slot(QUANTUM), sel("bond", SET_QUANTUM)),
            (movie_slot(SKYFALL), sel("bond", SET_SKYFALL)),
        ];
        let plan =
            plan_selection_repoints(&records, &on_set, &[&set, &remux], &prefs(), undecided());
        assert_eq!(
            plan,
            vec![SlotRepoint {
                slot: movie_slot(QUANTUM),
                from: sel("bond", SET_QUANTUM),
                to: sel("remux", remux_path),
            }]
        );
        let moved = vec![(movie_slot(QUANTUM), plan[0].to.clone()), on_set[1].clone()];
        assert!(
            plan_selection_repoints(&records, &moved, &[&set, &remux], &prefs(), undecided())
                .is_empty()
        );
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
                    rated(film_file(SET_SKYFALL, 9_000, SKYFALL), q(1080, 6_000)),
                    rated(film_file(SET_QUANTUM, 7_000, QUANTUM), q(1080, 6_000)),
                ],
            );
            set.files[1].selected = selected;
            (record, set)
        };
        let (web_record, web) = quantum("web", web_path, q(1080, 3_000));
        let on_web = vec![(movie_slot(QUANTUM), sel("web", web_path))];

        let (set_record, set) = set_listing_quantum(1);
        let records = vec![set_record, web_record.clone()];
        let to: Vec<SelectionEntry> =
            plan_selection_repoints(&records, &on_web, &[&set, &web], &prefs(), undecided())
                .into_iter()
                .map(|r| r.to)
                .collect();
        assert_eq!(to, vec![sel("bond", SET_QUANTUM)]);

        let (set_record, unlisted) = set_listing_quantum(0);
        let records = vec![set_record, web_record];
        assert!(
            plan_selection_repoints(&records, &on_web, &[&unlisted, &web], &prefs(), undecided())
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
        let (bluray_record, bluray) = quantum("bluray", bluray_path, q(1080, 6_000));
        let on_bluray = vec![(movie_slot(QUANTUM), sel("bluray", bluray_path))];

        // Skyfall's larger file is a 720p WEB copy, Quantum of Solace's a 2160p REMUX.
        let (set_record, set) = read_torrent(
            "bond",
            bond_films(),
            vec![
                rated(film_file(web_skyfall, 9_000, SKYFALL), q(720, 3_000)),
                rated(film_file(uhd_quantum, 7_000, QUANTUM), q(2160, 8_000)),
            ],
        );
        let records = vec![set_record, bluray_record.clone()];
        let to: Vec<SelectionEntry> = plan_selection_repoints(
            &records,
            &on_bluray,
            &[&set, &bluray],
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
                    q(2160, 8_000),
                ),
                rated(
                    film_file("Bond/Quantum.of.Solace.2008.720p.WEB.mkv", 7_000, QUANTUM),
                    q(720, 3_000),
                ),
            ],
        );
        let records = vec![set_record, bluray_record];
        assert!(plan_selection_repoints(
            &records,
            &on_bluray,
            &[&set, &bluray],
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
                rec(MediaKind::Movie, 5, vec![], q(720, 3_000)),
            ),
            (
                "uhd".to_string(),
                rec(MediaKind::Movie, 5, vec![], q(2160, 8_000)),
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
                rec(MediaKind::Series, 7, eps(1, 2), q(720, 3_000)),
            ),
            (
                "uhd".to_string(),
                rec(MediaKind::Series, 7, eps(1, 2), q(2160, 8_000)),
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
            plan_missing_episode_slots(&records, &[], &[&web, &uhd], &prefs(), turned.decided()),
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
        assert!(
            plan_missing_episode_slots(&records, &[], &[&web, &uhd], &prefs(), both.decided())
                .is_empty()
        );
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
                rec(MediaKind::Series, 7, eps(1, 2), q(2160, 8_000)),
            ),
            (
                "single".to_string(),
                rec(MediaKind::Series, 7, eps(1, 1), q(720, 3_000)),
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
            rec(MediaKind::Movie, 5, vec![], q(2160, 8_000)),
        )];
        let uhd = info("uhd", &[("Film.2160p.REMUX.mkv", 9)]);
        let selection = vec![(movie_slot(5), sel("uhd", "Film.2160p.REMUX.mkv"))];
        let turned = decided(vec![whole("uhd")], vec![], &[]);
        assert!(plan_selection_repoints(
            &records(&owned, &[&uhd]),
            &selection,
            &[&uhd],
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
            &prefs(),
        )
        .await;
        assert_eq!(moved, 0);
        assert_eq!(
            store.get_selection(episode_slot(7, 1, 1)).await,
            Some(sel("pack", "Show.S01E01.BluRay.mkv"))
        );
    }

    /// Rule 12 of the points design: a pick marked by the build before "Never" replaced the highest
    /// resolution keeps its slot like any other, though a better copy is present.
    #[tokio::test]
    async fn the_repoint_keeps_a_pick_of_the_build_before_in_its_slot() {
        let (store, current) = better_copy_fixture().await;
        let row = crate::picking::fixtures::above_the_limit(&mark("pack"));
        store.put_raw_row("slot_picks", &episode_slot(7, 1, 1), &row);
        let idle = ReadActivity::without_startup_grace();
        let moved = repoint_to_better_copies(
            &store,
            &idle,
            Duration::from_secs(300),
            &HashSet::new(),
            &current,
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

    // ── what the sound of a file says of its slot ─────────────────────────────────────────────

    use crate::languages::fixtures::{in_english, kept, reading, readings};
    use crate::languages::{Keeps, Reading, Readings};

    const FILM: u64 = 37724;

    /// The name of the file of the film's copy in the torrent `hash`.
    fn path_of(hash: &str) -> String {
        format!("{hash}/Film.mkv")
    }

    /// A film's copy in a torrent added directly, at `resolution`, its file at `path`, in English.
    fn film_copy_at(
        hash: &str,
        path: &str,
        resolution: u16,
    ) -> ((String, TorrentRecord), TorrentInfo) {
        let title = in_english(film(FILM, "Skyfall", "2012"));
        let bytes = u64::from(resolution);
        let file = rated(film_file(path, bytes, FILM), q(resolution, 6_000));
        let (record, torrent) = read_torrent(hash, vec![title], vec![file]);
        (record, TorrentInfo { bytes, ..torrent })
    }

    /// The film held as each of `copies`, a hash and a resolution, each file at [`path_of`].
    fn film_held(copies: &[(&str, u16)]) -> (Vec<(String, TorrentRecord)>, Vec<TorrentInfo>) {
        copies
            .iter()
            .map(|(hash, resolution)| film_copy_at(hash, &path_of(hash), *resolution))
            .unzip()
    }

    /// The film's file in each torrent of `rows`, read.
    fn film_readings(rows: Vec<(&str, Reading)>) -> Readings {
        let mut out = Readings::new();
        for (hash, reading) in rows {
            out.entry(hash.into())
                .or_default()
                .insert(path_of(hash), Some(reading));
        }
        out
    }

    /// `tables` with the files of `records` judged by `readings` and `keeps`, under the default
    /// settings.
    fn judged_in(
        tables: DecidedTables,
        records: &[(String, TorrentRecord)],
        readings: &Readings,
        keeps: &Keeps,
    ) -> DecidedTables {
        let prefs = crate::languages::fixtures::prefs();
        DecidedTables {
            judged: Judged::of(records, readings, keeps, &prefs),
            ..tables
        }
    }

    /// Where the film's slot moves from `on`, with the copies `copies`.
    fn film_moves(
        copies: &[(&str, u16)],
        on: &str,
        rows: Vec<(&str, Reading)>,
        keeps: &Keeps,
        tables: DecidedTables,
    ) -> Option<String> {
        let (records, listing) = film_held(copies);
        let tables = judged_in(tables, &records, &film_readings(rows), keeps);
        moved_to(&records, &listing, on, &path_of(on), &tables)
    }

    /// Where the film's slot, serving the file `path` of the torrent `on`, moves.
    fn moved_to(
        records: &[(String, TorrentRecord)],
        listing: &[TorrentInfo],
        on: &str,
        path: &str,
        tables: &DecidedTables,
    ) -> Option<String> {
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let prefs = crate::languages::fixtures::prefs();
        let selection = [(movie_slot(FILM), sel(on, path))];
        let plan = plan_selection_repoints(records, &selection, &present, &prefs, tables.decided());
        assert!(plan.len() < 2, "{plan:?}");
        plan.into_iter().next().map(|r| r.to.hash)
    }

    fn russian() -> Reading {
        reading(&["rus"], &["eng"])
    }

    fn english() -> Reading {
        reading(&["eng"], &["eng"])
    }

    /// Read, with the wanted sound and without the wanted subtitles.
    fn no_subtitles() -> Reading {
        reading(&["eng"], &[])
    }

    #[test]
    fn a_1080p_russian_copy_gives_its_slot_to_a_720p_english_one() {
        let copies = [("big", 1080), ("small", 720)];
        let rows = || vec![("big", russian()), ("small", english())];
        let none = Keeps::new();
        let to = film_moves(&copies, "big", rows(), &none, DecidedTables::default());
        assert_eq!(to.as_deref(), Some("small"));
        // And it takes no slot back.
        let to = film_moves(&copies, "small", rows(), &none, DecidedTables::default());
        assert_eq!(to, None);
    }

    #[test]
    fn an_unchecked_copy_takes_the_slot_of_a_wrong_sound_one() {
        let copies = [("big", 1080), ("small", 720)];
        let none = Keeps::new();
        for rows in [
            vec![("big", russian()), ("small", no_subtitles())],
            vec![("big", russian())], // `small` is due
        ] {
            let to = film_moves(&copies, "big", rows, &none, DecidedTables::default());
            assert_eq!(to.as_deref(), Some("small"));
        }
        // Between a checked copy and an unchecked one the slot goes by rank as before.
        let rows = vec![("big", no_subtitles()), ("small", english())];
        let to = film_moves(&copies, "small", rows, &none, DecidedTables::default());
        assert_eq!(to.as_deref(), Some("big"));
    }

    #[test]
    fn only_a_wrong_sound_and_a_turned_away_copy_the_wrong_sound_one_serves() {
        let copies = [("turned", 1080), ("wrong", 720)];
        let turned = || decided(vec![whole("turned")], vec![], &[]);
        let rows = || vec![("turned", english()), ("wrong", russian())];
        let none = Keeps::new();
        let to = film_moves(&copies, "turned", rows(), &none, turned());
        assert_eq!(to.as_deref(), Some("wrong"));
        let to = film_moves(&copies, "wrong", rows(), &none, turned());
        assert_eq!(to, None);
        // Any copy that has not the wrong sound goes before it.
        let copies = [("turned", 1080), ("wrong", 720), ("low", 480)];
        let to = film_moves(&copies, "turned", rows(), &none, turned());
        assert_eq!(to.as_deref(), Some("low"));
    }

    #[test]
    fn a_kept_file_takes_its_slot_back_and_leaves_it_for_nothing() {
        let copies = [("kept", 720), ("other", 1080)];
        let rows = || vec![("kept", russian()), ("other", english())];
        let keeps = kept(&[("kept", &path_of("kept"))]);
        let to = film_moves(&copies, "other", rows(), &keeps, DecidedTables::default());
        assert_eq!(to.as_deref(), Some("kept"));
        let to = film_moves(&copies, "kept", rows(), &keeps, DecidedTables::default());
        assert_eq!(to, None);
        // From a pick too, but a kept copy that is turned away takes nothing.
        let picked = decided(vec![], vec![(movie_slot(FILM), "other")], &[]);
        let to = film_moves(&copies, "other", rows(), &keeps, picked);
        assert_eq!(to.as_deref(), Some("kept"));
        let turned = decided(vec![whole("kept")], vec![], &[]);
        assert_eq!(film_moves(&copies, "other", rows(), &keeps, turned), None);
    }

    /// The show 7's first episode held by the 720p `single`, which passed, and by the 1080p `pack`.
    fn single_and_pack() -> (Vec<(String, TorrentRecord)>, Vec<TorrentInfo>) {
        let title = in_english(show(7, "A Show", "2020"));
        let episode = |path: &str, e: u32, resolution: u16| {
            rated(episode_file(path, 1, 7, &[(1, e)]), q(resolution, 6_000))
        };
        let (single, single_info) = read_torrent(
            "single",
            vec![title.clone()],
            vec![episode("S01E01.mkv", 1, 720)],
        );
        let (pack, pack_info) = read_torrent(
            "pack",
            vec![title],
            vec![
                episode("P/S01E01.mkv", 1, 1080),
                episode("P/S01E02.mkv", 2, 1080),
            ],
        );
        (vec![single, pack], vec![single_info, pack_info])
    }

    #[test]
    fn an_unread_1080p_pack_takes_no_slot_from_a_checked_720p_copy() {
        let (records, listing) = single_and_pack();
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let selection = [(episode_slot(7, 1, 1), sel("single", "S01E01.mkv"))];
        let moved = |rows| {
            let read = readings(rows);
            let tables = judged_in(DecidedTables::default(), &records, &read, &Keeps::new());
            let plan = plan_selection_repoints(
                &records,
                &selection,
                &present,
                &crate::languages::fixtures::prefs(),
                tables.decided(),
            );
            plan.into_iter().map(|r| r.to.hash).collect::<Vec<_>>()
        };
        let single = ("single", "S01E01.mkv", english());
        assert!(moved(vec![single.clone()]).is_empty());
        let read = vec![single, ("pack", "P/S01E01.mkv", english())];
        assert_eq!(moved(read), ["pack"]);
        // Neither read: the slot stays (rule 20 of the points design).
        assert!(moved(vec![]).is_empty());
    }

    /// Planning decision 10: a file whose tracks state the wanted language is no dub, whatever its
    /// name says. One that states none still is, by its name.
    #[test]
    fn tracks_that_state_the_language_outweigh_a_name_that_says_rus() {
        let named = "tagged/Film.RUS.1080p.mkv";
        let (tagged, tagged_info) = film_copy_at("tagged", named, 1080);
        let (plain, plain_info) = film_copy_at("plain", &path_of("plain"), 720);
        let (records, listing) = (vec![tagged, plain], vec![tagged_info, plain_info]);
        for (sound, to) in [("eng", Some("tagged")), ("?", None)] {
            let read = readings(vec![
                ("tagged", named, reading(&[sound], &["eng"])),
                ("plain", &path_of("plain"), english()),
            ]);
            let tables = judged_in(DecidedTables::default(), &records, &read, &Keeps::new());
            let moved = moved_to(&records, &listing, "plain", &path_of("plain"), &tables);
            assert_eq!(moved.as_deref(), to, "{sound}");
        }
    }

    /// The copy a slot made for the film without one serves.
    fn film_slot_on(
        copies: &[(&str, u16)],
        rows: Vec<(&str, Reading)>,
        keeps: &Keeps,
        tables: DecidedTables,
    ) -> Option<String> {
        let (records, listing) = film_held(copies);
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let tables = judged_in(tables, &records, &film_readings(rows), keeps);
        let plan = plan_missing_film_slots(
            &records,
            &[],
            &present,
            &crate::languages::fixtures::prefs(),
            tables.decided(),
        );
        assert!(plan.len() < 2, "{plan:?}");
        plan.into_iter().next().map(|c| {
            assert_eq!(c.slot, movie_slot(FILM));
            assert_eq!(c.to.file_path, path_of(&c.to.hash));
            c.to.hash
        })
    }

    /// Rule 23: without a slot the tree shows a film's copy with the most bytes.
    #[test]
    fn a_film_with_no_slot_gets_one_when_its_largest_copy_has_the_wrong_sound() {
        let none = Keeps::new();
        let copies = [("big", 1080), ("mid", 720), ("low", 480)];
        let rows = || {
            vec![
                ("big", russian()),
                ("mid", no_subtitles()),
                ("low", english()),
            ]
        };
        let on = film_slot_on(&copies, rows(), &none, DecidedTables::default());
        assert_eq!(on.as_deref(), Some("mid"), "the best that has not");
        // A copy turned away, or one of an open pick, gets no slot.
        let tables = decided(vec![whole("mid")], vec![], &[]);
        let on = film_slot_on(&copies, rows(), &none, tables);
        assert_eq!(on.as_deref(), Some("low"));
        let tables = decided(vec![], vec![], &["mid"]);
        let on = film_slot_on(&copies, rows(), &none, tables);
        assert_eq!(on.as_deref(), Some("low"));
        // With no other copy to serve it, it gets none.
        let rows = vec![("big", russian()), ("mid", russian()), ("low", russian())];
        let on = film_slot_on(&copies, rows, &none, DecidedTables::default());
        assert_eq!(on, None);
    }

    /// Ruling 45 of the points plan: a copy an admin turned away ranks below any other, so a film
    /// that would show one gets a slot on the best of the others, with the wrong sound too when none
    /// has another, and none while an open pick holds the film.
    #[test]
    fn a_film_with_no_slot_gets_one_off_its_largest_copy_when_that_was_turned_away() {
        let copies = [("big", 1080), ("mid", 720), ("low", 480)];
        let rows =
            |sound: fn() -> Reading| vec![("big", english()), ("mid", sound()), ("low", sound())];
        for (turned, open, sound, to) in [
            (vec![], vec![], english as fn() -> Reading, None),
            (vec!["big"], vec![], english, Some("mid")),
            (vec!["big", "mid"], vec![], english, Some("low")),
            (vec!["big"], vec![], russian, Some("mid")),
            (vec!["big", "mid", "low"], vec![], english, None),
            (vec!["big"], vec!["big"], english, None),
        ] {
            let tables = decided(turned.iter().map(|h| whole(h)).collect(), vec![], &open);
            let on = film_slot_on(&copies, rows(sound), &Keeps::new(), tables);
            assert_eq!(on.as_deref(), to, "{turned:?} {open:?}");
        }
    }

    /// Rule 22 of the points design: a copy of a kind an admin ruled out serves only when no other
    /// can, one with the wrong sound apart. It gives its slot to a copy with fewer points and takes
    /// none, and a film without a slot gets one on the best other copy.
    #[test]
    fn a_ruled_out_copy_serves_only_when_no_other_can() {
        let copies = [("big", 1080), ("mid", 720), ("low", 480)];
        let passed = || vec![("big", english()), ("mid", english()), ("low", english())];
        let the_rest_russian = vec![("big", english()), ("mid", russian()), ("low", russian())];
        type Never = fn(&mut crate::points::Points);
        let big: Never = |points| points.p1080.never = true;
        let every: Never = |points| {
            for kind in [&mut points.p1080, &mut points.p720, &mut points.p480] {
                kind.never = true;
            }
        };
        let none: Never = |_| {};
        for (never, rows, on, to) in [
            (none, passed(), "big", None),
            (big, passed(), "big", Some("mid")),
            (big, passed(), "mid", None),
            (big, passed(), "low", Some("mid")),
            (big, the_rest_russian, "big", None),
            (every, passed(), "big", None),
        ] {
            let mut prefs = crate::languages::fixtures::prefs();
            never(&mut prefs.points);
            let (records, listing) = film_held(&copies);
            let present: Vec<&TorrentInfo> = listing.iter().collect();
            let readings = film_readings(rows);
            let judged = Judged::of(&records, &readings, &Keeps::new(), &prefs);
            let tables = DecidedTables {
                judged,
                ..Default::default()
            };
            let decided = tables.decided();
            let selection = [(movie_slot(FILM), sel(on, &path_of(on)))];
            let plan = plan_selection_repoints(&records, &selection, &present, &prefs, decided);
            let moved: Vec<&str> = plan.iter().map(|r| r.to.hash.as_str()).collect();
            assert_eq!(moved, Vec::from_iter(to), "from {on}");
            // The tree shows the copy with the most bytes, `big`, without a slot.
            if on == "big" {
                let plan = plan_missing_film_slots(&records, &[], &present, &prefs, decided);
                let made: Vec<&str> = plan.iter().map(|c| c.to.hash.as_str()).collect();
                assert_eq!(made, Vec::from_iter(to), "without a slot");
            }
        }
    }

    /// What was read of a file with one sound track in English of this format and these channels.
    fn heard(format: crate::points::Sound, channels: u32) -> Reading {
        let mut read = english();
        (read.tracks[0].format, read.tracks[0].channels) = (Some(format), Some(channels));
        read
    }

    /// Where the film's slot on the first of `copies` moves under `prefs`. Each copy has its path,
    /// the kinds its names give and what was read of it.
    fn slot_moves_to(
        copies: &[(&str, String, QualitySummary, Option<Reading>)],
        prefs: &crate::config::QualityPrefs,
    ) -> Option<String> {
        let (mut records, mut listing) = (Vec::new(), Vec::new());
        let mut read = Readings::new();
        for (hash, path, quality, reading) in copies {
            let title = in_english(film(FILM, "Skyfall", "2012"));
            let file = rated(film_file(path, 9, FILM), Some(quality.clone()));
            let (record, torrent) = read_torrent(hash, vec![title], vec![file]);
            records.push(record);
            listing.push(torrent);
            if let Some(reading) = reading {
                let rows = read.entry(hash.to_string()).or_default();
                rows.insert(path.clone(), Some(reading.clone()));
            }
        }
        let tables = DecidedTables {
            judged: Judged::of(&records, &read, &Keeps::new(), prefs),
            ..Default::default()
        };
        let plan = plan_selection_repoints(
            &records,
            &[(movie_slot(FILM), sel(copies[0].0, &copies[0].1))],
            &listing.iter().collect::<Vec<_>>(),
            prefs,
            tables.decided(),
        );
        plan.into_iter().next().map(|repoint| repoint.to.hash)
    }

    /// Rules 38 and 40 of the points design, as a slot moves by them: to the copy whose wanted track
    /// has more points, once both files were read for their sound, and off a copy whose every wanted
    /// track is on "Never".
    #[test]
    fn a_slot_moves_for_the_sound_that_was_read() {
        use crate::points::Sound::{Dd, Dts, TrueHd};
        let with = |set: &dyn Fn(&mut crate::points::Points)| {
            let mut prefs = crate::languages::fixtures::prefs();
            set(&mut prefs.points);
            prefs
        };
        let truehd = with(&|p| p.truehd.points = 5);
        let no_dts = with(&|p| p.dts.never = true);
        let at_0 = with(&|_| {});
        let copy = |hash: &'static str, name: &str, read: Option<Reading>| {
            (
                hash,
                format!("{hash}/{name}"),
                q(1080, 6_000).unwrap(),
                read,
            )
        };
        let by_99f926c = || Reading {
            sound_read: false,
            ..english()
        };
        let mut dubbed = heard(Dd, 2);
        dubbed.tracks.push(crate::probe::Track {
            language: Some("rus".into()),
            ..heard(TrueHd, 8).tracks[0].clone()
        });
        let on = || copy("on", "Film.mkv", Some(heard(Dd, 2)));
        for (case, first, other, prefs, moves) in [
            (
                "better",
                on(),
                copy("to", "F.mkv", Some(heard(TrueHd, 8))),
                &truehd,
                true,
            ),
            (
                "at 0",
                on(),
                copy("to", "F.mkv", Some(heard(TrueHd, 8))),
                &at_0,
                false,
            ),
            (
                "a dub",
                on(),
                copy("to", "F.mkv", Some(dubbed)),
                &truehd,
                false,
            ),
            (
                "by its name",
                on(),
                copy("to", "F.TrueHD.7.1.mkv", None),
                &truehd,
                false,
            ),
            (
                "read by 99f926c",
                on(),
                copy("to", "F.TrueHD.7.1.mkv", Some(by_99f926c())),
                &truehd,
                false,
            ),
            (
                "off one read by 99f926c",
                copy("on", "Film.mkv", Some(by_99f926c())),
                copy("to", "F.mkv", Some(heard(TrueHd, 8))),
                &truehd,
                false,
            ),
            (
                "off one ruled out",
                copy("on", "Film.mkv", Some(heard(Dts, 6))),
                copy("to", "F.mkv", Some(heard(Dd, 1))),
                &no_dts,
                true,
            ),
            (
                "onto one ruled out",
                on(),
                copy("to", "F.mkv", Some(heard(Dts, 6))),
                &no_dts,
                false,
            ),
        ] {
            let to = slot_moves_to(&[first, other], prefs);
            assert_eq!(to.as_deref(), moves.then_some("to"), "{case}");
        }
    }

    /// The third global constraint of the plan for sound and channels, at the slot's planner: with
    /// every new kind at 0 a slot moves as it did, whatever is known of the sound of either copy, for
    /// the kinds that existed before.
    #[test]
    fn a_sound_at_0_moves_no_slot() {
        use crate::points::{Codec, Picture, Points, Resolution, Sound, Source};
        let mut prefs = crate::languages::fixtures::prefs();
        prefs.points = Points::seeded(true, true, crate::config::MaxResolution::P2160);
        prefs.points.av1.never = true;
        prefs.points.hlg.points = -60;
        let mut kinds = Vec::new();
        for resolution in Resolution::ALL {
            for source in Source::ALL {
                for codec in Codec::ALL {
                    for picture in Picture::ALL {
                        kinds.push((resolution, source, codec, picture));
                    }
                }
            }
        }
        let mut moved = 0;
        for (i, held) in kinds.iter().enumerate() {
            for other in kinds.iter().skip(i % 57).step_by(57) {
                // What the name and the file of each copy say of its sound.
                let plan = |sounds: [(&str, Option<Sound>); 2]| {
                    let copies = [("on", held), ("to", other)].into_iter().zip(sounds);
                    let copies: Vec<_> = copies
                        .map(
                            |((hash, (resolution, source, codec, picture)), (name, sound))| {
                                let quality = q(resolution.height(), source.tier()).unwrap();
                                let reading = Reading {
                                    video: Some(crate::probe::Video {
                                        codec: Some(*codec),
                                        picture: Some(*picture),
                                        ..Default::default()
                                    }),
                                    sound_read: sound.is_some(),
                                    ..sound.map_or_else(english, |sound| heard(sound, 8))
                                };
                                (hash, format!("{hash}/F.{name}mkv"), quality, Some(reading))
                            },
                        )
                        .collect();
                    slot_moves_to(&copies, &prefs)
                };
                let before = plan([("", None); 2]);
                moved += usize::from(before.is_some());
                let (dts, aac) = (("", Some(Sound::Dts)), ("", Some(Sound::Aac)));
                for sounds in [
                    [("DTS.5.1.", None), ("", None)],
                    [dts, aac],
                    [("", None), dts],
                ] {
                    assert_eq!(plan(sounds), before, "{held:?} {other:?} {sounds:?}");
                }
            }
        }
        assert!(moved > 1_500, "{moved}");
    }

    /// With 1080p worth more than 2160p, a slot on a 2160p copy moves onto a 1080p file of a pack
    /// recorded at 2160p, whose name shows less than the pack's own quality. No comparison of the
    /// recorded qualities may leave such a pack out, since the recorded one ranks below its file.
    #[test]
    fn a_file_that_shows_less_than_its_pack_takes_a_slot_when_the_points_say_so() {
        let title = in_english(show(7, "A Show", "2020"));
        let episode = |path: &str| rated(episode_file(path, 1, 7, &[(1, 1)]), q(2160, 6_000));
        let (single_path, pack_path) = ("S01E01.2160p.mkv", "P/S01E01.1080p.mkv");
        let (single, single_info) =
            read_torrent("single", vec![title.clone()], vec![episode(single_path)]);
        let (pack, pack_info) = read_torrent("pack", vec![title], vec![episode(pack_path)]);
        let records = vec![single, pack];
        let rows = vec![
            ("single", single_path, english()),
            ("pack", pack_path, english()),
        ];
        let readings = readings(rows);
        for (p1080, on, path, to) in [
            (1_080, "single", single_path, None),
            (1_080, "pack", pack_path, Some("single")),
            (3_000, "single", single_path, Some("pack")),
            (3_000, "pack", pack_path, None),
        ] {
            let mut prefs = crate::languages::fixtures::prefs();
            (prefs.points).turn_limit(crate::config::MaxResolution::P2160);
            prefs.points.p1080.points = p1080;
            let tables = DecidedTables {
                judged: Judged::of(&records, &readings, &Keeps::new(), &prefs),
                ..Default::default()
            };
            let plan = plan_selection_repoints(
                &records,
                &[(episode_slot(7, 1, 1), sel(on, path))],
                &[&single_info, &pack_info],
                &prefs,
                tables.decided(),
            );
            let moved: Vec<&str> = plan.iter().map(|r| r.to.hash.as_str()).collect();
            assert_eq!(moved, Vec::from_iter(to), "1080p at {p1080}, on {on}");
        }
    }

    /// Ruling 39 of the points plan: a film no slot names is served by its points too, so it gets a
    /// slot where one on the largest copy, the one shown, would move. Dedup and the repoint then
    /// leave the new slot where it is.
    #[test]
    fn a_film_with_no_slot_gets_one_on_the_copy_with_more_points() {
        let (web, bluray, remux) = (3_000, 6_000, 8_000);
        let (mkv, avi) = ("Film.mkv", "Film.avi");
        // The larger copy and the smaller one: the file's name, its quality and whether it was read.
        for (case, large, small, slot) in [
            (
                "more points",
                (mkv, 720, remux, true),
                (mkv, 1080, web, true),
                true,
            ),
            (
                "fewer points",
                (mkv, 1080, web, true),
                (mkv, 720, remux, true),
                false,
            ),
            (
                "the same rank",
                (mkv, 1080, web, true),
                (mkv, 1080, web, true),
                false,
            ),
            (
                "the smaller one is still to be read",
                (mkv, 720, remux, true),
                (mkv, 1080, web, false),
                false,
            ),
            (
                "the larger one is still to be read",
                (mkv, 720, remux, false),
                (mkv, 1080, web, true),
                false,
            ),
            (
                "a check at equal points",
                (avi, 1080, web, false),
                (mkv, 1080, web, true),
                true,
            ),
            (
                "an unchecked one of the same resolution",
                (mkv, 1080, web, true),
                (avi, 1080, bluray, false),
                false,
            ),
            (
                "an unchecked one of a higher resolution",
                (mkv, 1080, web, true),
                (avi, 2160, web, false),
                true,
            ),
        ] {
            let (mut records, mut listing) = (Vec::new(), Vec::new());
            let mut rows = Vec::new();
            for (hash, bytes, (path, resolution, tier, read)) in
                [("large", 9_000, large), ("small", 1_000, small)]
            {
                let title = in_english(film(FILM, "Skyfall", "2012"));
                let file = rated(film_file(path, bytes, FILM), q(resolution, tier));
                let (record, torrent) = read_torrent(hash, vec![title], vec![file]);
                records.push(record);
                listing.push(TorrentInfo { bytes, ..torrent });
                if read {
                    rows.push((hash, path, english()));
                }
            }
            let tables = judged_in(
                DecidedTables::default(),
                &records,
                &readings(rows),
                &Keeps::new(),
            );
            let present: Vec<&TorrentInfo> = listing.iter().collect();
            let prefs = prefs();
            let plan = |slots: &[_]| plan_slots(&records, slots, &present, &prefs, &tables);
            let (made, moved) = plan(&[]);
            assert!(moved.is_empty(), "{case}");
            let on: Vec<&str> = made.iter().map(|c| c.to.hash.as_str()).collect();
            assert_eq!(on, Vec::from_iter(slot.then_some("small")), "{case}");

            // On the next scan.
            let slots: Vec<_> = made.into_iter().map(|c| (c.slot, c.to)).collect();
            if slots.is_empty() {
                continue;
            }
            assert_eq!(plan(&slots), (vec![], vec![]), "{case}");
            let files = listing.iter().map(|t| (t.hash.clone(), t)).collect();
            let dedup = crate::tasks::plan_dedup(
                &records,
                &HashSet::from([(crate::vfs::MediaType::Movie, FILM)]),
                &slots,
                &files,
                &prefs,
                &Default::default(),
                tables.decided(),
            );
            assert!(!dedup.remove.contains(&"small".to_string()), "{case}");
        }
    }

    #[test]
    fn a_film_with_no_slot_gets_none_when_the_largest_is_fine() {
        let none = Keeps::new();
        let copies = [("big", 1080), ("low", 480)];
        for rows in [
            vec![("big", english()), ("low", russian())],
            vec![("big", no_subtitles()), ("low", english())],
            vec![("low", english())],
        ] {
            let on = film_slot_on(&copies, rows, &none, DecidedTables::default());
            assert_eq!(on, None);
        }
        // A slot that exists is another planner's business, one on a copy that is gone too.
        let (records, listing) = film_held(&copies);
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let read = film_readings(vec![("big", russian()), ("low", english())]);
        let tables = judged_in(DecidedTables::default(), &records, &read, &none);
        let created_beside = |selection: &[(String, SelectionEntry)]| {
            let prefs = crate::languages::fixtures::prefs();
            let decided = tables.decided();
            let plan = plan_missing_film_slots(&records, selection, &present, &prefs, decided);
            plan.into_iter().map(|c| c.to.hash).collect::<Vec<_>>()
        };
        assert_eq!(created_beside(&[]), ["low"], "without a slot it gets one");
        let gone = [(movie_slot(FILM), sel("gone", "Film.mkv"))];
        assert!(created_beside(&gone).is_empty());
    }

    /// Rules 22 and 26 of the points design: a copy gets the slot of a film that has none by its
    /// points, and none beside an allowed copy where its resolution is on "Never".
    #[test]
    fn a_film_with_no_slot_gets_one_on_no_copy_of_a_resolution_on_never() {
        let (records, listing) = film_held(&[("big", 1440), ("mid", 1080), ("low", 720)]);
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let rows = vec![("big", russian()), ("mid", english()), ("low", english())];
        let read = film_readings(rows);
        for (never, to) in [(false, "mid"), (true, "low")] {
            let mut prefs = crate::languages::fixtures::prefs();
            prefs.points.p1080.never = never;
            let tables = DecidedTables {
                judged: Judged::of(&records, &read, &Keeps::new(), &prefs),
                ..Default::default()
            };
            let decided = tables.decided();
            let plan = plan_missing_film_slots(&records, &[], &present, &prefs, decided);
            let on: Vec<String> = plan.into_iter().map(|c| c.to.hash).collect();
            assert_eq!(on, [to], "never 1080p: {never}");
        }
    }

    /// Rule 34: a kept file is the one the library plays, so a film without a slot that would show
    /// a larger copy gets a slot on it.
    #[test]
    fn a_film_with_no_slot_gets_one_on_its_kept_copy() {
        let copies = [("big", 1080), ("small", 720)];
        let rows = || vec![("big", english()), ("small", russian())];
        let small = kept(&[("small", &path_of("small"))]);
        let on = film_slot_on(&copies, rows(), &small, DecidedTables::default());
        assert_eq!(on.as_deref(), Some("small"));
        let big = kept(&[("big", &path_of("big"))]);
        let on = film_slot_on(&copies, rows(), &big, DecidedTables::default());
        assert_eq!(on, None, "the tree shows it as it is");
    }

    /// An episode without a slot gets one on a copy with the wrong sound only when no other
    /// supplies it, and a file chosen so takes none of its later episodes from another copy.
    #[test]
    fn a_wrong_sound_file_gets_a_missing_episode_slot_only_when_no_other_supplies_it() {
        let (records, listing) = single_and_pack();
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let created = |rows| {
            let read = readings(rows);
            let tables = judged_in(DecidedTables::default(), &records, &read, &Keeps::new());
            plan_missing_episode_slots(
                &records,
                &[],
                &present,
                &crate::languages::fixtures::prefs(),
                tables.decided(),
            )
            .into_iter()
            .map(|c| c.to.hash)
            .collect::<Vec<_>>()
        };
        let pack = ("pack", "P/S01E01.mkv", russian());
        let single = |reading| ("single", "S01E01.mkv", reading);
        assert_eq!(created(vec![pack.clone(), single(english())]), ["single"]);
        assert_eq!(created(vec![pack, single(russian())]), ["pack"]);

        // Both suppliers of the first episode have the wrong sound. The chosen file carries the
        // second episode too, which another copy holds with the wanted sound.
        let title = in_english(show(7, "A Show", "2020"));
        let torrents = [
            ("double", "S01E01E02.mkv", vec![(1, 1), (1, 2)], 1080),
            ("low", "S01E01.mkv", vec![(1, 1)], 720),
            ("second", "S01E02.mkv", vec![(1, 2)], 720),
        ];
        let (records, listing): (Vec<_>, Vec<_>) = torrents
            .iter()
            .map(|(hash, path, episodes, resolution)| {
                let file = episode_file(path, 1, 7, episodes);
                let file = rated(file, q(*resolution, 6_000));
                read_torrent(hash, vec![title.clone()], vec![file])
            })
            .unzip();
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        for (second, slots) in [(english(), 1), (russian(), 2)] {
            let read = readings(vec![
                ("double", "S01E01E02.mkv", russian()),
                ("low", "S01E01.mkv", russian()),
                ("second", "S01E02.mkv", second),
            ]);
            let tables = judged_in(DecidedTables::default(), &records, &read, &Keeps::new());
            let plan = plan_missing_episode_slots(
                &records,
                &[],
                &present,
                &crate::languages::fixtures::prefs(),
                tables.decided(),
            );
            assert_eq!(plan.len(), slots, "{plan:?}");
            assert!(plan.iter().all(|c| c.to.hash == "double"), "{plan:?}");
        }
    }

    /// A pack serves its two episodes, and another torrent holds one file of both at a lower
    /// resolution, with the read sound of each file as `pack_second` and `double` say.
    fn pack_beside_a_double(
        pack_second: Reading,
        double: Reading,
    ) -> (
        Vec<(String, TorrentRecord)>,
        Vec<TorrentInfo>,
        DecidedTables,
    ) {
        let title = in_english(show(7, "A Show", "2020"));
        let file = |path: &str, episodes: &[(u32, u32)], resolution: u16| {
            rated(episode_file(path, 1, 7, episodes), q(resolution, 6_000))
        };
        let (pack, pack_info) = read_torrent(
            "pack",
            vec![title.clone()],
            vec![
                file("P/S01E01.mkv", &[(1, 1)], 1080),
                file("P/S01E02.mkv", &[(1, 2)], 1080),
            ],
        );
        let (double_rec, double_info) = read_torrent(
            "double",
            vec![title],
            vec![file("S01E01E02.mkv", &[(1, 1), (1, 2)], 720)],
        );
        let records = vec![pack, double_rec];
        let read = readings(vec![
            ("pack", "P/S01E01.mkv", english()),
            ("pack", "P/S01E02.mkv", pack_second),
            ("double", "S01E01E02.mkv", double),
        ]);
        let tables = judged_in(DecidedTables::default(), &records, &read, &Keeps::new());
        (records, vec![pack_info, double_info], tables)
    }

    /// Ruling Y of the unread-files plan: a file of two episodes takes the slot of its second one
    /// when the file that serves it has the wrong sound, and only then.
    #[test]
    fn a_file_of_two_episodes_takes_its_second_one_s_slot_off_the_wrong_sound() {
        let slot = episode_slot(7, 1, 2);
        for (second, double, moves) in [
            (russian(), english(), true),
            (english(), english(), false),
            (russian(), russian(), false),
        ] {
            let case = format!("{:?}, {:?}", second.tracks, double.tracks);
            let (records, listing, tables) = pack_beside_a_double(second, double);
            let present: Vec<&TorrentInfo> = listing.iter().collect();
            let selection = [
                (episode_slot(7, 1, 1), sel("pack", "P/S01E01.mkv")),
                (slot.clone(), sel("pack", "P/S01E02.mkv")),
            ];
            let prefs = crate::languages::fixtures::prefs();
            let plan =
                plan_selection_repoints(&records, &selection, &present, &prefs, tables.decided());
            let expected = moves.then(|| SlotRepoint {
                slot: slot.clone(),
                from: sel("pack", "P/S01E02.mkv"),
                to: sel("double", "S01E01E02.mkv"),
            });
            assert_eq!(plan, Vec::from_iter(expected), "{case}");
        }
    }

    /// The same for the second episode without a slot: the slot is made on the file of two
    /// episodes. The first episode's slot goes by rank, as ever.
    #[test]
    fn a_file_of_two_episodes_gets_its_second_one_s_missing_slot_off_the_wrong_sound() {
        for (second, double, made) in [
            (russian(), english(), Some("double")),
            (english(), english(), None),
            (russian(), russian(), None),
        ] {
            let case = format!("{:?}, {:?}", second.tracks, double.tracks);
            let (records, listing, tables) = pack_beside_a_double(second, double);
            let present: Vec<&TorrentInfo> = listing.iter().collect();
            let prefs = crate::languages::fixtures::prefs();
            let plan =
                plan_missing_episode_slots(&records, &[], &present, &prefs, tables.decided());
            let on = |e: u32| {
                let slot = episode_slot(7, 1, e);
                plan.iter()
                    .find(|c| c.slot == slot)
                    .map(|c| c.to.hash.as_str())
            };
            assert_eq!(on(1), Some("pack"), "{case}");
            assert_eq!(on(2), made, "{case}");
        }
    }

    /// `records` and the film's slot on `on`, stored, with the film's files read as `rows` say.
    async fn stored(
        records: &[(String, TorrentRecord)],
        on: &str,
        rows: Vec<(&str, Reading)>,
    ) -> Store {
        let store = Store::in_memory();
        for (hash, record) in records {
            store
                .put_torrent(hash.clone(), record.clone())
                .await
                .unwrap();
        }
        store
            .put_selection(movie_slot(FILM), sel(on, &path_of(on)))
            .await
            .unwrap();
        for (hash, reading) in rows {
            store
                .put_reading(
                    hash.into(),
                    path_of(hash),
                    reading.bytes,
                    reading.tracks.into(),
                    reading.at,
                )
                .await
                .unwrap();
        }
        store
    }

    /// Run the executor over `listing` with the library idle, and give the hash the film's slot
    /// then names.
    async fn served_after(
        store: &Store,
        listing: &[TorrentInfo],
        prefs: &crate::config::QualityPrefs,
    ) -> String {
        let meta = film(FILM, "Skyfall", "2012").metadata();
        let current = crate::tasks::test_support::shown_as_identified(
            listing
                .iter()
                .map(|info| (info.clone(), meta.clone()))
                .collect(),
        );
        let _ = repoint_to_better_copies(
            store,
            &ReadActivity::without_startup_grace(),
            Duration::from_secs(300),
            &HashSet::new(),
            &current,
            prefs,
        )
        .await;
        store.get_selection(movie_slot(FILM)).await.unwrap().hash
    }

    /// Rule 22: the mark of a pick whose file has the wrong sound holds nothing, once that file is
    /// read.
    #[tokio::test]
    async fn a_pick_does_not_hold_a_slot_with_the_wrong_sound() {
        let prefs = crate::languages::fixtures::prefs();
        let (records, listing) = film_held(&[("big", 1080), ("small", 720)]);
        for (picked, serves) in [
            (Some(russian()), "small"),
            (Some(no_subtitles()), "big"),
            (None, "big"),
        ] {
            let mut rows = vec![("small", english())];
            rows.extend(picked.clone().map(|reading| ("big", reading)));
            let store = stored(&records, "big", rows).await;
            store
                .put_slot_picks(vec![(movie_slot(FILM), mark("big"))])
                .await
                .unwrap();
            let read = DecidedTables::read(&store, &records, &prefs, 1).await;
            assert_eq!(
                read.unwrap().decided().picked(&movie_slot(FILM), "big"),
                serves == "big",
                "{picked:?}"
            );
            assert_eq!(served_after(&store, &listing, &prefs).await, serves);
        }
    }

    /// Without the decisions to keep a file, or the time a language setting changed, nothing moves.
    #[tokio::test]
    async fn keeps_that_cannot_be_read_move_nothing() {
        let prefs = crate::languages::fixtures::prefs();
        let (records, listing) = film_held(&[("big", 1080), ("small", 720)]);
        for unreadable in [None, Some("kept_files"), Some("ui_settings")] {
            let rows = vec![("big", russian()), ("small", english())];
            let store = stored(&records, "big", rows).await;
            if let Some(table) = unreadable {
                store.make_json_table_unreadable(table);
            }
            let read = DecidedTables::read(&store, &records, &prefs, 1).await;
            assert_eq!(read.is_err(), unreadable.is_some(), "{unreadable:?}");
            // With every table readable the slot moves off the wrong sound.
            let serves = if unreadable.is_some() { "big" } else { "small" };
            let served = served_after(&store, &listing, &prefs).await;
            assert_eq!(served, serves, "{unreadable:?}");
        }
    }

    /// Rule 11 and ruling T: a reading that cannot be read is no pass. DMM fetched the Russian 1080p
    /// copy, and somebody added the English 720p one, which serves. While the readings table cannot
    /// be read no table is, so no slot moves. A row that does not decode makes its own file due,
    /// though the check of its fetch passed, and a due file takes no slot from a checked one.
    #[tokio::test]
    async fn a_reading_that_cannot_be_read_moves_no_slot() {
        let prefs = crate::languages::fixtures::prefs();
        let (mut records, listing) = film_held(&[("big", 1080), ("small", 720)]);
        records[0].1.origin = Origin::Fetched;
        let slot = movie_slot(FILM);
        for damaged in ["nothing", "a row", "the table"] {
            let rows = vec![("big", russian()), ("small", english())];
            let store = stored(&records, "small", rows).await;
            match damaged {
                "a row" => {
                    let key = format!("big|{}", path_of("big"));
                    store.put_raw_row("file_languages", &key, b"not a reading");
                }
                "the table" => store.make_json_table_unreadable("file_languages"),
                _ => {}
            }
            let read = DecidedTables::read(&store, &records, &prefs, 1).await;
            assert_eq!(read.is_err(), damaged == "the table", "{damaged}");
            if let Ok(tables) = read {
                let of = |hash: &str| tables.judged.standing(hash, &path_of(hash), &slot);
                let big = match damaged {
                    "a row" => Standing::Due,
                    _ => Standing::WrongSound,
                };
                assert_eq!(of("big"), big, "{damaged}");
                assert_eq!(of("small"), Standing::Passed { stated: true });
            }
            let served = served_after(&store, &listing, &prefs).await;
            assert_eq!(served, "small", "{damaged}");
        }
    }

    /// Rule 14: for the day after a language setting changed no slot moves, and a missing episode
    /// slot is still made.
    #[tokio::test]
    async fn no_slot_moves_for_a_day_after_a_language_setting_changed() {
        no_slot_moves_for_a_day_after("languages_changed_at").await;
    }

    /// Rule 27 of the points design: nor for the day after the points changed.
    #[tokio::test]
    async fn for_a_day_after_the_points_changed_nothing_moves_and_nothing_goes() {
        no_slot_moves_for_a_day_after("points_changed_at").await;
    }

    /// A change of the points says nothing of a file's sound, so in the day after one the mark of a
    /// pick with the wrong sound still holds nothing, and no search is due for a language.
    #[tokio::test]
    async fn a_change_of_the_points_is_no_change_of_a_language() {
        let prefs = crate::languages::fixtures::prefs();
        let (records, listing) = film_held(&[("big", 1080), ("small", 720)]);
        let slot = movie_slot(FILM);
        for (key, holds) in [("languages_changed_at", true), ("points_changed_at", false)] {
            let rows = vec![("big", russian()), ("small", english())];
            let store = stored(&records, "big", rows).await;
            store
                .put_slot_picks(vec![(slot.clone(), mark("big"))])
                .await
                .unwrap();
            store.set_ui_setting(key, "1000".into()).await.unwrap();
            let read = DecidedTables::read(&store, &records, &prefs, 1001).await;
            let tables = read.unwrap();
            assert!(tables.settling, "{key}");
            assert_eq!(tables.decided().picked(&slot, "big"), holds, "{key}");
            assert_eq!(tables.languages_changed_at.is_some(), holds, "{key}");
            // The slot stays all the same.
            let now = crate::now_unix_secs().to_string();
            store.set_ui_setting(key, now).await.unwrap();
            assert_eq!(served_after(&store, &listing, &prefs).await, "big", "{key}");
        }
    }

    /// Of a time that does not read, nothing is known, so nothing moves.
    #[tokio::test]
    async fn a_time_of_the_points_that_does_not_read_moves_nothing() {
        let prefs = crate::languages::fixtures::prefs();
        let (records, listing) = film_held(&[("big", 1080), ("small", 720)]);
        let rows = vec![("big", russian()), ("small", english())];
        let store = stored(&records, "big", rows).await;
        store
            .set_ui_setting("points_changed_at", "yesterday".into())
            .await
            .unwrap();
        assert_eq!(served_after(&store, &listing, &prefs).await, "big");
    }

    /// `key` is the `ui_settings` row of the time of the change.
    async fn no_slot_moves_for_a_day_after(key: &'static str) {
        let prefs = crate::languages::fixtures::prefs();
        let now = crate::now_unix_secs();
        let (records, listing) = film_held(&[("big", 1080), ("small", 720)]);
        for (ago, serves) in [(6 * 3600, "big"), (2 * 86_400, "small")] {
            let rows = vec![("big", russian()), ("small", english())];
            let store = stored(&records, "big", rows).await;
            store
                .set_ui_setting(key, (now - ago).to_string())
                .await
                .unwrap();
            let tables = DecidedTables::read(&store, &records, &prefs, now)
                .await
                .unwrap();
            assert_eq!(tables.settling, serves == "big", "{ago}");
            assert_eq!(served_after(&store, &listing, &prefs).await, serves);
        }

        let (records, listing) = single_and_pack();
        let store = Store::in_memory();
        for (hash, record) in records {
            store.put_torrent(hash, record).await.unwrap();
        }
        store.set_ui_setting(key, now.to_string()).await.unwrap();
        let meta = show(7, "A Show", "2020").metadata();
        let current = crate::tasks::test_support::shown_as_identified(
            listing.into_iter().map(|i| (i, meta.clone())).collect(),
        );
        let made = repoint_to_better_copies(
            &store,
            &ReadActivity::without_startup_grace(),
            Duration::from_secs(300),
            &HashSet::new(),
            &current,
            &prefs,
        )
        .await;
        assert_eq!(made, 1);
        assert!(store.get_selection(episode_slot(7, 1, 1)).await.is_some());
    }

    /// A page puts a copy that is due to be read behind one that passed where that one would get the
    /// slot, and no slot of a second episode goes to a file of two.
    #[tokio::test]
    async fn a_file_of_two_episodes_puts_no_copy_of_its_second_one_behind_it() {
        let of = |path: &str, resolution: u16, episodes: &[(u32, u32)]| {
            let file = FileRecord {
                quality: q(resolution, 6_000),
                ..episode_file(path, 8, 7, episodes)
            };
            added_directly(vec![in_english(show(7, "S", "2020"))], vec![file])
        };
        let records = vec![
            (
                "double".into(),
                of("S.S01E01E02.mkv", 720, &[(1, 1), (1, 2)]),
            ),
            ("unread".into(), of("S.S01E02.mkv", 1080, &[(1, 2)])),
        ];
        let infos = [
            info("double", &[("S.S01E01E02.mkv", 8)]),
            info("unread", &[("S.S01E02.mkv", 8)]),
        ];
        let store = Store::in_memory();
        let read = english();
        let path = "S.S01E01E02.mkv".to_string();
        (store
            .put_reading("double".into(), path, 8, read.tracks.into(), 1)
            .await)
            .unwrap();
        let order = CopyOrder::read(&store, &records, &infos, &prefs()).await;
        let place = |n: usize| {
            let (hash, rec): &(String, TorrentRecord) = &records[n];
            order.place(hash, rec, MediaKind::Series, 7)
        };
        assert!(place(1) > place(0), "{:?} and {:?}", place(1), place(0));
    }

    /// A file the debrid service no longer lists makes no clip of the smaller one that is there.
    #[test]
    fn a_file_no_longer_listed_makes_no_clip() {
        let of = |path: &str, bytes: u64, resolution: u16| FileRecord {
            quality: q(resolution, 6_000),
            ..episode_file(path, bytes, 7, &[(1, 1)])
        };
        let title = || vec![in_english(show(7, "S", "2020"))];
        let (gone, there) = ("P/S.S01E01.2160p.mkv", "P/S.S01E01.1080p.mkv");
        let pack = vec![of(gone, 9_000, 2160), of(there, 1_000, 1080)];
        let single = vec![of("S.S01E01.720p.mkv", 1_000, 720)];
        let records = vec![
            ("pack".to_string(), added_directly(title(), pack)),
            ("single".to_string(), added_directly(title(), single)),
        ];
        let slots = [(episode_slot(7, 1, 1), sel("single", "S.S01E01.720p.mkv"))];
        let prefs = prefs();
        let rows = vec![
            ("pack", gone, english()),
            ("pack", there, english()),
            ("single", "S.S01E01.720p.mkv", english()),
        ];
        let none = Keeps::new();
        let tables = judged_in(DecidedTables::default(), &records, &readings(rows), &none);
        let single = info("single", &[("S.S01E01.720p.mkv", 1_000)]);
        for (listed, moves) in [
            (vec![(there, 1_000)], vec![sel("pack", there)]),
            (vec![(gone, 9_000), (there, 1_000)], vec![sel("pack", gone)]),
        ] {
            let pack = info("pack", &listed);
            let present = [&pack, &single];
            let plan =
                plan_selection_repoints(&records, &slots, &present, &prefs, tables.decided());
            let to: Vec<_> = plan.into_iter().map(|r| r.to).collect();
            assert_eq!(to, moves, "{listed:?}");
        }
    }

    /// A slot can name a torrent that has no file on the episode any more. It is ranked at the
    /// torrent's copy of the show, and moves to a better one.
    #[test]
    fn a_slot_on_a_torrent_with_no_file_of_the_episode_moves_to_a_better_copy() {
        let of = |path: &str, resolution: u16, episode: u32| {
            let file = FileRecord {
                quality: q(resolution, 6_000),
                ..episode_file(path, 8, 7, &[(1, episode)])
            };
            added_directly(vec![in_english(show(7, "S", "2020"))], vec![file])
        };
        let records = vec![
            ("pack".to_string(), of("S.S01E01.mkv", 720, 1)),
            ("single".to_string(), of("S.S01E05.mkv", 1080, 5)),
        ];
        let listing = [
            info("pack", &[("S.S01E01.mkv", 8)]),
            info("single", &[("S.S01E05.mkv", 8)]),
        ];
        let present: Vec<&TorrentInfo> = listing.iter().collect();
        let slots = [(episode_slot(7, 1, 5), sel("pack", "S.S01E05.mkv"))];
        let moves = plan_selection_repoints(&records, &slots, &present, &prefs(), undecided());
        let to: Vec<_> = moves.into_iter().map(|r| r.to).collect();
        assert_eq!(to, [sel("single", "S.S01E05.mkv")]);
    }

    /// Ruling 114 of the points plan: which of the files a torrent holds of an episode it serves it
    /// from, and whether the copy counts as due. A pack of three files, the first the largest.
    #[test]
    fn one_function_says_which_file_a_torrent_serves_an_episode_from() {
        const BIG: &str = "P/big/S.S01E01.mkv";
        const MID: &str = "P/mid/S.S01E01.mkv";
        const DUB: &str = "P/dub/S.S01E01.RUS.mkv";
        let of = |path: &str, bytes: u64, resolution: u16| FileRecord {
            quality: q(resolution, 6_000),
            ..episode_file(path, bytes, 7, &[(1, 1)])
        };
        let two = FileRecord {
            quality: q(1080, 6_000),
            ..episode_file("P/S.S01E01E02.mkv", 9, 7, &[(1, 1), (1, 2)])
        };
        let files = vec![of(BIG, 8, 720), of(MID, 7, 1080), of(DUB, 6, 1080), two];
        let pack = added_directly(vec![in_english(show(7, "S", "2020"))], files);
        let records = vec![("pack".to_string(), pack)];
        let slot = episode_slot(7, 1, 1);
        let unstated = || reading(&["?"], &["eng"]);
        let all = |big: Reading, mid: Reading| {
            let two = ("pack", "P/S.S01E01E02.mkv", russian());
            vec![
                ("pack", BIG, big),
                ("pack", MID, mid),
                ("pack", DUB, unstated()),
                two,
            ]
        };
        type Case<'a> = (
            &'a str,
            Vec<(&'a str, &'a str, Reading)>,
            Keeps,
            Option<(&'a str, bool)>,
        );
        let none = Keeps::new;
        let cases: Vec<(Case, (&str, bool, bool))> = vec![
            // By the points, before the size, and a dub by its path comes after them.
            (
                ("read", all(english(), english()), none(), None),
                (MID, false, false),
            ),
            (
                ("wrong sound", all(english(), russian()), none(), None),
                (BIG, false, false),
            ),
            // One of them unread: the largest, and the copy counts as due, but a kept file goes
            // before it.
            (
                ("unread", vec![("pack", MID, english())], none(), None),
                ("P/S.S01E01E02.mkv", true, false),
            ),
            (
                ("kept", vec![], kept(&[("pack", MID)]), None),
                (MID, true, false),
            ),
            // The slot's file, which the next repoint takes the slot off, under a pick too, as the
            // other file is of the picked release as well (ruling 123).
            (
                (
                    "slot",
                    all(english(), english()),
                    none(),
                    Some((MID, false)),
                ),
                (MID, false, false),
            ),
            (
                (
                    "slot moves",
                    all(english(), english()),
                    none(),
                    Some((BIG, false)),
                ),
                (BIG, false, true),
            ),
            (
                ("pick", all(english(), english()), none(), Some((BIG, true))),
                (BIG, false, true),
            ),
            (
                (
                    "slot, unread",
                    vec![("pack", BIG, english())],
                    none(),
                    Some((MID, false)),
                ),
                (MID, true, false),
            ),
        ];
        let prefs = crate::languages::fixtures::prefs();
        for ((case, read, keeps, named), (path, unread, moves)) in cases {
            let mut tables = judged_in(DecidedTables::default(), &records, &readings(read), &keeps);
            if let Some((path, picked)) = named {
                if picked {
                    tables.picks.insert(slot.clone(), mark("pack"));
                }
                tables.know_slots(&[(slot.clone(), sel("pack", path))]);
            }
            let judged = &tables.judged;
            let rec = judged.as_judged("pack", &records[0].1);
            let serving = super::episode_file(judged, "pack", &rec, 7, (1, 1), &prefs).unwrap();
            let got = (serving.file.path.as_str(), serving.unread, serving.moves);
            assert_eq!(got, (path, unread, moves), "{case}");
            let due = points::Rank::due(serving.quality().as_ref());
            assert_eq!(due, unread || moves, "{case}");
            let standing = serving.standing(judged, "pack", &slot);
            let waits = unread && standing != Standing::Kept;
            assert_eq!(standing == Standing::Due, waits, "{case}");
        }
        // The later episode of the double file is served by it alone.
        let judged = Judged::default();
        let rec = &records[0].1;
        let serving = super::episode_file(&judged, "pack", rec, 7, (1, 2), &prefs).unwrap();
        assert_eq!(serving.file.path, "P/S.S01E01E02.mkv");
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
                logs.contains("selection: what an admin decided could not be read"),
                "{table}: {logs}"
            );
        }
    }
}
