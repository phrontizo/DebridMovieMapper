//! The copies of a title as the pass weighs them: what each holds, how its file stands against the
//! language settings and the points, and which of them serves.

use super::memory::{note_for_a_week, with_memo, SEARCHED_UNREAD};
use super::packs::a_better_pack;
use super::pass::UpgradePass;
use super::picks::decided_if_read;
use crate::app_state::AppState;
use crate::languages::Standing;
use crate::now_unix_secs as now_secs;
use crate::points;
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::selection::served_quality;
use crate::short_hash;
use crate::store::{movie_slot, OwnedStatus};
use crate::torrents::{Files, TitleCopy, TorrentRecord};
use std::time::Duration;
use tracing::warn;

/// Why a copy waits for the reading job (rule 19 of the points design).
pub(super) const NOT_READ_YET: &str =
    "a copy the swap would replace still has to be read for its picture (or has no quality yet)";

/// The torrents a player could be reading part of a title from: every owned copy of the title that
/// supplies one of `episodes` (`None`: the whole title, which is how a movie is always asked), every
/// copy whose episodes aren't known yet (no `provides`), and whatever the matching selection slots
/// point at. Repointing a slot hides the copy it served, and an episode with no slot shows every
/// copy, so these are the torrents a swap of those episodes takes a file away from. Lowercased and
/// de-duplicated.
pub(super) async fn copies_serving(
    app: &AppState,
    kind: MediaKind,
    tmdb_id: u64,
    episodes: Option<&[(u32, u32)]>,
) -> Vec<String> {
    let mut out: Vec<String> = app
        .store
        .all_copies()
        .await
        .into_iter()
        .filter(|(_, r)| r.request.tmdb_id == tmdb_id && r.request.kind == kind)
        .filter(|(_, r)| {
            r.provides.is_empty()
                || episodes.is_none_or(|eps| r.provides.iter().any(|p| eps.contains(p)))
        })
        .map(|(h, _)| h.to_ascii_lowercase())
        .collect();
    match (kind, episodes) {
        (MediaKind::Movie, _) => {
            if let Some(e) = app.store.get_selection(movie_slot(tmdb_id)).await {
                out.push(e.hash.to_ascii_lowercase());
            }
        }
        (MediaKind::Series, Some(eps)) => {
            for (s, e) in eps {
                let slot = crate::store::episode_slot(tmdb_id, *s, *e);
                if let Some(entry) = app.store.get_selection(slot).await {
                    out.push(entry.hash.to_ascii_lowercase());
                }
            }
        }
        (MediaKind::Series, None) => {
            let prefix = format!("e|{tmdb_id}|");
            out.extend(
                app.store
                    .all_selection()
                    .await
                    .into_iter()
                    .filter(|(slot, _)| slot.starts_with(&prefix))
                    .map(|(_, e)| e.hash.to_ascii_lowercase()),
            );
        }
    }
    out.sort();
    out.dedup();
    out
}

/// [`copies_serving`] for the titles behind a set of selection slots: what repointing them takes a
/// file away from.
pub(super) async fn copies_behind_slots(app: &AppState, slots: &[(String, String)]) -> Vec<String> {
    let mut titles: std::collections::BTreeMap<(bool, u64), Vec<(u32, u32)>> =
        std::collections::BTreeMap::new();
    for (slot, _) in slots {
        if let Some(key) = crate::selection::parse_slot(slot) {
            titles
                .entry((key.is_movie, key.tmdb))
                .or_default()
                .extend(key.episode);
        }
    }
    let mut out = Vec::new();
    for ((is_movie, tmdb_id), eps) in titles {
        let (kind, eps) = if is_movie {
            (MediaKind::Movie, None)
        } else {
            (MediaKind::Series, Some(eps.as_slice()))
        };
        out.extend(copies_serving(app, kind, tmdb_id, eps).await);
    }
    out.sort();
    out.dedup();
    out
}

/// Whether a player has read any of `hashes` within `idle_window`, or the start-up grace is still
/// running. Every swap and prune the upgrade engine makes waits on this for the torrents it deletes
/// or takes a file away from, so a read elsewhere in the library (another title's stream, or
/// Jellyfin probing a file this pass has just added, as on 2026-11-12) doesn't hold it back.
pub(super) async fn being_read(app: &AppState, hashes: &[String], idle_window: Duration) -> bool {
    !app.read_activity.torrents_idle(hashes, idle_window).await
}

/// The copy of the film `tmdb_id` that `rec` holds (rule 5): its file placed as the film, or, while
/// its files are unread, the film when it is the torrent's one title. A torrent that holds the film
/// only beside another of its files, or holds several titles with its files unread, has no copy of
/// it that the pass can weigh or replace. `None` too for a record that does not count.
fn film_copy_of(rec: &TorrentRecord, tmdb_id: u64) -> Option<TitleCopy> {
    let holds_a_copy = match &rec.files {
        Files::Read(_) => rec.film_copy(tmdb_id).is_some(),
        Files::Unread { .. } => matches!(
            rec.titles.as_slice(),
            [only] if only.kind == MediaKind::Movie && only.tmdb_id == tmdb_id
        ),
    };
    if holds_a_copy {
        rec.copy_of(MediaKind::Movie, tmdb_id)
    } else {
        None
    }
}

/// The copy of the title `kind` `tmdb_id` in `rec` that the pass baselines, replaces and prunes: for
/// a film, its own file ([`film_copy_of`]); for a show, the torrent as a copy of it
/// ([`TorrentRecord::copy_of`]).
pub(super) fn copy_in(rec: &TorrentRecord, kind: MediaKind, tmdb_id: u64) -> Option<TitleCopy> {
    match kind {
        MediaKind::Movie => film_copy_of(rec, tmdb_id),
        MediaKind::Series => rec.copy_of(kind, tmdb_id),
    }
}

/// `rec`, the record of the torrent `hash`, as the pass weighs its copy of the title `kind`
/// `tmdb_id`: each file marked unverified or not by the languages read from it
/// ([`crate::languages::Judged::as_judged`]), so an unchecked file falls under the rule for a copy
/// whose tracks could not be checked. While the title's languages are not known
/// ([`crate::languages::sound_not_known`], after TMDB refused them) no file is marked for its own,
/// so none is replaced for them. Each file has the kinds it was read with, or counts as not read
/// for its picture yet (rule 19 of the points design), as every file does without `decided`.
pub(super) fn weighed(
    app: &UpgradePass<'_>,
    decided: Option<&crate::selection::DecidedTables>,
    hash: &str,
    rec: &TorrentRecord,
    kind: MediaKind,
    tmdb_id: u64,
) -> TorrentRecord {
    let Some(decided) = decided else {
        // Standings that know no torrent tell nothing, so nothing is known to have been read.
        let mut unread = rec.clone();
        match &mut unread.files {
            Files::Read(files) => {
                for quality in files.iter_mut().filter_map(|f| f.quality.as_mut()) {
                    quality.kinds_due = true;
                }
            }
            Files::Unread { quality, .. } => {
                if let Some(quality) = quality {
                    quality.kinds_due = true;
                }
            }
        }
        return unread;
    };
    let mut weighed = decided.judged.as_judged(hash, rec);
    let prefs = &app.config.acquisition.prefs;
    let not_known = rec
        .copy_of(kind, tmdb_id)
        .is_some_and(|copy| crate::languages::sound_not_known(prefs, &copy.request));
    if let (true, Files::Read(files), Files::Read(recorded)) =
        (not_known, &mut weighed.files, &rec.files)
    {
        for (file, recorded) in files.iter_mut().zip(recorded) {
            if let (Some(quality), Some(recorded)) = (&mut file.quality, &recorded.quality) {
                quality.unverified &= recorded.unverified;
            }
        }
    }
    weighed
}

/// The record of the torrent `hash` as it is now, [`weighed`] for its copy of the title `kind`
/// `tmdb_id`. One written since the pass read its tables, such as a copy adopted during it, is
/// judged by what is stored of it now ([`judged_since`]).
async fn weighed_record(
    app: &UpgradePass<'_>,
    hash: &str,
    kind: MediaKind,
    tmdb_id: u64,
) -> Option<TorrentRecord> {
    let rec = app.store.get_torrent(hash.to_string()).await?;
    let decided = decided_if_read(app).await;
    if decided.is_some_and(|decided| !decided.judged.knows(hash)) && rec.counts() {
        return Some(judged_since(app, hash, &rec).await);
    }
    Some(weighed(app, decided, hash, &rec, kind, tmdb_id))
}

/// `rec`, the record of the torrent `hash`, which was written since the pass read its tables, with
/// its files judged by their readings as they are stored now. Where the record's files are not
/// placed, its one copy has the kinds of the file that was read, and counts as not read when none
/// was, or when several were and they differ, in their sound only while that can make a difference
/// (rule 40 of the points design). A read that fails leaves every file unread.
async fn judged_since(app: &UpgradePass<'_>, hash: &str, rec: &TorrentRecord) -> TorrentRecord {
    let lower = hash.to_ascii_lowercase();
    let (readings, keeps) = app.store.try_languages_of(&lower).await.unwrap_or_default();
    let mut record = rec.clone();
    let prefs = &app.config.acquisition.prefs;
    let title = record.primary().cloned();
    if let Files::Unread {
        quality: Some(quality),
        ..
    } = &mut record.files
    {
        let points = &prefs.points;
        let wanted = match &title {
            Some(title) => crate::languages::Wanted::of_title(prefs, title),
            None => crate::languages::Wanted::resolved(prefs),
        };
        let read: Vec<QualitySummary> = readings
            .iter()
            .filter(|(_, reading)| reading.as_ref().is_some_and(|r| r.is_read_for(points)))
            .map(|(path, r)| crate::languages::file_quality(quality, path, r.as_ref(), &wanted))
            .collect();
        let weighed = |q: &QualitySummary| match points.sound_matters() {
            true => q.kinds(),
            false => q.kinds().but_the_sound(),
        };
        let agree = read
            .windows(2)
            .all(|two| weighed(&two[0]) == weighed(&two[1]));
        *quality = match read.into_iter().next().filter(|_| agree) {
            Some(read) => QualitySummary {
                unverified: quality.unverified,
                ..read
            },
            None => QualitySummary {
                kinds_due: true,
                ..quality.clone()
            },
        };
        return record;
    }
    let records = [(lower.clone(), record)];
    let judged = crate::languages::Judged::of(
        &records,
        &[(lower.clone(), readings)].into(),
        &[(lower, keeps)].into(),
        prefs,
    );
    judged.as_judged(hash, &records[0].1)
}

/// [`copy_in`] of the torrent `hash`, as its record is now ([`weighed_record`]): a film's at the
/// quality its file is served at ([`served_quality`]), as dedup and the repoint rank it.
pub(super) async fn title_copy(
    app: &UpgradePass<'_>,
    hash: &str,
    kind: MediaKind,
    tmdb_id: u64,
) -> Option<TitleCopy> {
    let rec = weighed_record(app, hash, kind, tmdb_id).await?;
    let mut copy = copy_in(&rec, kind, tmdb_id)?;
    if let Some(film) = rec.film_copy(tmdb_id).filter(|_| kind == MediaKind::Movie) {
        copy.quality = served_quality(film.quality.as_ref(), &film.path);
    }
    Some(copy)
}

/// The file `rec`, the record of the torrent `hash`, holds the film `tmdb_id` in (`episode`
/// `None`), or serves the episode `episode` of the show `tmdb_id` from under `prefs`
/// ([`crate::selection::episode_file`]), and what it counts as there. `None` when no file is placed
/// on it.
pub(super) fn standing_in(
    decided: &crate::selection::DecidedTables,
    hash: &str,
    rec: &TorrentRecord,
    tmdb_id: u64,
    episode: Option<(u32, u32)>,
    prefs: &crate::config::QualityPrefs,
) -> Option<(String, Standing)> {
    let judged = &decided.judged;
    let (serving, slot) = match episode {
        None => (
            crate::selection::EpisodeFile::alone(rec.film_copy(tmdb_id)?),
            movie_slot(tmdb_id),
        ),
        Some((s, e)) => (
            crate::selection::episode_file(judged, hash, rec, tmdb_id, (s, e), prefs)?,
            crate::store::episode_slot(tmdb_id, s, e),
        ),
    };
    let standing = serving.standing(judged, hash, &slot);
    Some((serving.file.path.clone(), standing))
}

/// [`standing_in`] of the film `tmdb_id` in the torrent `hash`, as its record is now.
pub(super) async fn film_standing(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    hash: &str,
    tmdb_id: u64,
) -> Option<(String, Standing)> {
    let rec = app.store.get_torrent(hash.to_string()).await?;
    let prefs = &app.config.acquisition.prefs;
    standing_in(decided, hash, &rec, tmdb_id, None, prefs)
}

/// Whether the file `path` of the torrent `hash`, which has the wrong sound, was read and found
/// unchecked or is of a ruled-out kind, is due a search for a replacement (rule 30 of the
/// unread-files design, ruling AK of its plan, [`crate::languages::search_due`]). For a file that is
/// `ruled_out` a change of the points ends the wait as well as one of a language setting (ruling 3
/// of the points plan). For a file with no reading the time kept in memory counts
/// ([`SEARCHED_UNREAD`]).
pub(super) fn due_a_search(
    app: &AppState,
    decided: &crate::selection::DecidedTables,
    hash: &str,
    path: &str,
    ruled_out: bool,
) -> bool {
    let mut searched = decided.judged.searched_at(hash, path);
    if searched.is_none() && !decided.judged.was_read(hash, path) {
        let key = (hash.to_ascii_lowercase(), path.to_string());
        searched = with_memo(&SEARCHED_UNREAD, app, |m| m.get(&key).copied());
    }
    let due = |changed_at| crate::languages::search_due(searched, changed_at, now_secs());
    due(decided.languages_changed_at) || (ruled_out && due(decided.points_changed_at))
}

/// Whether a file of quality `quality` that counts as `standing` is unchecked for good, so that a
/// search for a replacement that finds nothing waits its week (ruling AK of the unread-files plan):
/// it was read and is unchecked, or nothing can read it, such as an AVI (ruling 52 of the points
/// plan). One the reading job still has to read is not.
pub(super) fn stays_unchecked(standing: Standing, quality: &QualitySummary) -> bool {
    match standing {
        Standing::Unchecked(_) => true,
        Standing::Unjudged => quality.unverified,
        _ => false,
    }
}

/// Note that a search for a replacement of the file `path` of the torrent `hash`, which has the
/// wrong sound, is unchecked or is of a ruled-out kind, found nothing that could be taken, so the
/// next one waits ([`due_a_search`]). It is noted on the file's reading, and in memory for a file
/// that has none ([`SEARCHED_UNREAD`]). Called only for a search that ran to its end: one that was
/// deferred is made again on the next pass. While nothing says which file it is (`path` is empty)
/// nothing is noted, nor in a visit in which a fault at the debrid service kept a release from being
/// judged ([`UpgradePass::faulted`]), since that may be the one that would have done.
pub(super) async fn note_searched(app: &UpgradePass<'_>, hash: &str, path: &str) {
    if path.is_empty() || app.any_faulted() {
        return;
    }
    let noted = match app.store.try_languages_of(hash).await {
        Ok((readings, _)) if readings.get(path).is_none_or(Option::is_none) => {
            let key = (hash.to_ascii_lowercase(), path.to_string());
            with_memo(&SEARCHED_UNREAD, app, |m| note_for_a_week(m, key));
            Ok(())
        }
        Ok(_) => {
            let store = &app.store;
            (store.note_searched(hash.to_string(), path.to_string(), now_secs())).await
        }
        Err(e) => Err(e),
    };
    if let Err(e) = noted {
        warn!(
            "upgrade: the search for a file of {} could not be noted ({e}); it is made again on the next pass",
            short_hash(hash)
        );
    }
}

/// Rule 24's last sentence: whether a release of quality `cand` keeps the source of a file unchecked
/// only for its languages, one of quality `current` that counts as `standing`: one without the
/// wanted subtitles, or whose sound fails only by an assumed language. Any other file asks nothing
/// of the source here, and nor does one of a ruled-out kind, which any release the check passes
/// replaces (rule 22 of the points design).
fn keeps_the_tier(
    cand: &QualitySummary,
    current: &QualitySummary,
    standing: Standing,
    prefs: &crate::config::QualityPrefs,
) -> bool {
    use crate::languages::Why::{AssumedSound, Subtitles};
    let for_languages = matches!(standing, Standing::Unchecked(Subtitles | AssumedSound));
    !(for_languages && current.unverified)
        || points::is_ruled_out(current, prefs)
        || points::keeps_the_source(cand, current, prefs)
}

/// Whether an admin keeps a file of the episode `episode` of the show `tmdb_id` in one of
/// `records`, by lowercased hash. The file holds the episode's slot (rule 34 of the unread-files
/// design), so the episode is left alone.
pub(super) fn keeps_a_file_of(
    decided: &crate::selection::DecidedTables,
    records: &std::collections::HashMap<String, TorrentRecord>,
    tmdb_id: u64,
    episode: (u32, u32),
) -> bool {
    let slot = crate::store::episode_slot(tmdb_id, episode.0, episode.1);
    records.iter().any(|(hash, rec)| {
        rec.episode_files(tmdb_id)
            .into_iter()
            .filter(|(s, e, _)| (*s, *e) == episode)
            .any(|(.., file)| decided.judged.standing(hash, &file.path, &slot) == Standing::Kept)
    })
}

/// The file of `rec`, the record of the torrent `hash`, that serves the episode `episode` of the
/// show `tmdb_id`, and what it counts as there: the file `selected`, the entry of the episode's
/// slot as it is now, names when it names a file of this torrent, else the one [`standing_in`]
/// gives. The pass can have moved the slot since it read what [`standing_in`] knows of it.
pub(super) fn serving_file(
    decided: &crate::selection::DecidedTables,
    hash: &str,
    rec: &TorrentRecord,
    tmdb_id: u64,
    episode: (u32, u32),
    selected: Option<&crate::store::SelectionEntry>,
    prefs: &crate::config::QualityPrefs,
) -> Option<(String, Standing)> {
    let known = standing_in(decided, hash, rec, tmdb_id, Some(episode), prefs);
    let named = selected.filter(|sel| {
        sel.hash.eq_ignore_ascii_case(hash)
            && rec.read_files().iter().any(|f| f.path == sel.file_path)
            && known
                .as_ref()
                .is_none_or(|(path, _)| *path != sel.file_path)
    });
    let Some(sel) = named else {
        return known;
    };
    let slot = crate::store::episode_slot(tmdb_id, episode.0, episode.1);
    // Another file of the torrent that is unread leaves this one due too.
    let standing = match (decided.judged.standing(hash, &sel.file_path, &slot), known) {
        (Standing::Kept, _) => Standing::Kept,
        (_, Some((_, Standing::Due))) => Standing::Due,
        (standing, _) => standing,
    };
    Some((sel.file_path.clone(), standing))
}

/// The episodes of the show `tmdb_id` whose file the scan's next selection repoint takes the slot
/// from, for a file without the wrong sound
/// ([`crate::selection::episodes_given_the_right_sound`], ruling X of the unread-files plan): asked
/// of a file with the wrong sound, and of one of a ruled-out kind. They are planned as the scan
/// plans them: over the copies of the show in the torrents that serve ([`present_infos`]), under
/// the pass's settings and what it read of the admins' decisions (`decided`). The pass searches for
/// no replacement of such a file. When a table cannot be read, there are none, and the files are
/// searched for.
pub(super) async fn left_to_the_repoint(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    tmdb_id: u64,
) -> std::collections::HashSet<(u32, u32)> {
    let read = async {
        let infos = app.store.try_all_infos().await?;
        let corrections = app.store.try_all_corrections().await?;
        let records = app.store.try_all_torrents().await?;
        let selection = app.store.try_all_selection().await?;
        Ok::<_, crate::error::AppError>((infos, corrections, records, selection))
    };
    let (infos, corrections, records, selection) = match read.await {
        Ok(read) => read,
        Err(e) => {
            warn!("upgrade: tmdb {tmdb_id} the library could not be read to plan the repoint ({e}); each file with the wrong sound or of a ruled-out kind is searched for");
            return Default::default();
        }
    };
    let listing = app.listing.get().map(Vec::as_slice).unwrap_or_default();
    let present = present_infos(app, listing, &infos, &corrections).await;
    let of_the_show = |kind: MediaKind, id: u64| kind == MediaKind::Series && id == tmdb_id;
    let records: Vec<(String, TorrentRecord)> = records
        .into_iter()
        .filter(|(_, rec)| rec.titles.iter().any(|t| of_the_show(t.kind, t.tmdb_id)))
        .collect();
    let selection: Vec<(String, crate::store::SelectionEntry)> = selection
        .into_iter()
        .filter(|(slot, _)| {
            crate::selection::parse_slot(slot)
                .is_some_and(|key| !key.is_movie && key.tmdb == tmdb_id)
        })
        .collect();
    let prefs = &app.config.acquisition.prefs;
    crate::selection::episodes_given_the_right_sound(
        &records, &selection, &present, prefs, decided, tmdb_id,
    )
}

/// Which of `copies`, the copies of the film `tmdb_id` in the account, serves it (ruling 50 of the
/// points plan): the one its slot names, or, when the slot names none of them or there is none, the
/// one the VFS shows ([`crate::selection::film_shown_without_a_slot`]) of the torrents the pass's
/// listing shows, less those the instant repair hides and those whose corrections row does not
/// decode. `None` when that cannot be told.
pub(super) async fn serves_the_film(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    copies: &[String],
) -> Option<String> {
    let slot = app.store.get_selection(movie_slot(tmdb_id)).await;
    if let Some(slot) = slot.filter(|s| copies.iter().any(|h| h.eq_ignore_ascii_case(&s.hash))) {
        return Some(slot.hash);
    }
    let read = async {
        let infos = app.store.try_all_infos().await?;
        let corrections = app.store.try_all_corrections().await?;
        let records = app.store.try_all_torrents().await?;
        Ok::<_, crate::error::AppError>((infos, corrections, records))
    };
    let (infos, corrections, records) = match read.await {
        Ok(read) => read,
        Err(e) => {
            warn!("upgrade: tmdb {tmdb_id} the library could not be read to tell which copy of the film is shown ({e}); each of them sets the bar");
            return None;
        }
    };
    let listing = app.listing.get().map(Vec::as_slice).unwrap_or_default();
    let present = present_infos(app, listing, &infos, &corrections).await;
    crate::selection::film_shown_without_a_slot(&records, &present, tmdb_id)
}

/// Which of `copies`, each a torrent and the path of its copy of a film, are dubs that take no slot
/// (ruling 78 of the points plan): the names give only other languages than `audio` wants, and the
/// tracks do not state a wanted one, as the selection repoint and dedup ask it
/// ([`crate::selection::copy_tags_wrong_audio`]). A torrent whose file list is not cached is judged
/// to be none.
pub(super) async fn dubs_among<'c>(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    copies: impl Iterator<Item = (&'c String, &'c String)>,
    audio: &crate::config::QualityPrefs,
) -> std::collections::HashSet<String> {
    let listing = app.listing.get().map(Vec::as_slice).unwrap_or_default();
    let mut dubs = std::collections::HashSet::new();
    for (hash, path) in copies {
        if decided.judged.states_the_language(hash, path) {
            continue;
        }
        for torrent in listing.iter().filter(|t| t.hash.eq_ignore_ascii_case(hash)) {
            let info = app.store.get_info(torrent.id.clone()).await;
            if info.is_some_and(|i| crate::selection::copy_tags_wrong_audio(&i, path, audio)) {
                dubs.insert(hash.clone());
            }
        }
    }
    dubs
}

/// The cached file lists of the torrents that serve, of those `listing` shows: all but those the
/// instant repair hides and those whose corrections row does not decode.
pub(super) async fn present_infos<'i>(
    app: &UpgradePass<'_>,
    listing: &[crate::rd_client::Torrent],
    infos: &'i std::collections::HashMap<String, crate::rd_client::TorrentInfo>,
    corrections: &crate::corrections::AllCorrections,
) -> Vec<&'i crate::rd_client::TorrentInfo> {
    let hidden = app.repair_manager.hidden_torrent_ids().await;
    let serving = crate::tasks::serving_torrents(listing, &hidden, infos.values());
    let unreadable = &corrections.unreadable;
    serving
        .into_values()
        .filter(|info| !unreadable.contains(&info.hash.to_ascii_lowercase()))
        .collect()
}

/// The torrent `hash` as a copy of the title `kind` `tmdb_id` it holds, as its record is now
/// ([`TorrentRecord::copy_of`]): the title's request, with the IMDB id and languages the record
/// keeps for that title, whether or not the torrent holds a copy of it.
pub(super) async fn held_copy(
    app: &AppState,
    hash: &str,
    kind: MediaKind,
    tmdb_id: u64,
) -> Option<TitleCopy> {
    app.store
        .get_torrent(hash.to_string())
        .await?
        .copy_of(kind, tmdb_id)
}

/// The quality of the copy of `episode` of the show `tmdb_id` that the torrent `hash` holds, as dedup
/// judges an episode (rule 4): that of the file the torrent serves it from under `prefs`
/// ([`crate::selection::episode_file`], [`crate::selection::EpisodeFile::quality`]), given its record
/// as `judged` weighs it. With no file placed on it (the record's files are unread, or no record is
/// at hand), the quality of the torrent's copy of the show, `copy` ([`TorrentRecord::copy_of`]).
pub(super) fn episode_quality(
    judged: &crate::languages::Judged,
    (hash, copy): (&str, &TitleCopy),
    record: Option<&TorrentRecord>,
    tmdb_id: u64,
    episode: (u32, u32),
    prefs: &crate::config::QualityPrefs,
) -> Option<QualitySummary> {
    let serving = record
        .and_then(|r| crate::selection::episode_file(judged, hash, r, tmdb_id, episode, prefs));
    match serving {
        Some(serving) => serving.quality(),
        None => copy.quality.clone(),
    }
}

/// `quality`, or where none is recorded one of unknown kinds that counts as not read
/// ([`points::Rank::due`]).
pub(super) fn or_unread(quality: Option<QualitySummary>) -> QualitySummary {
    quality.unwrap_or_else(|| QualitySummary {
        kinds_due: true,
        ..QualitySummary::unknown()
    })
}

/// What is stored of the files of one release, by path.
pub(super) type ReadFiles = std::collections::HashMap<String, Option<crate::languages::Reading>>;

/// The torrent `hash` as a copy of `episode` of the show `tmdb_id`, as its record is now
/// ([`weighed_record`]): its copy of the show ([`TorrentRecord::copy_of`]) at the quality of its
/// file for that episode ([`episode_quality`]). `None` when it holds no copy of the show.
pub(super) async fn episode_copy(
    app: &UpgradePass<'_>,
    hash: &str,
    tmdb_id: u64,
    episode: (u32, u32),
) -> Option<TitleCopy> {
    let record = weighed_record(app, hash, MediaKind::Series, tmdb_id).await?;
    let mut copy = record.copy_of(MediaKind::Series, tmdb_id)?;
    let nothing_read = crate::languages::Judged::default();
    let judged = decided_if_read(app)
        .await
        .map_or(&nothing_read, |decided| &decided.judged);
    let prefs = &app.config.acquisition.prefs;
    copy.quality = episode_quality(
        judged,
        (hash, &copy),
        Some(&record),
        tmdb_id,
        episode,
        prefs,
    );
    Some(copy)
}

/// The torrent `hash` as the copy an episode slot of the show `tmdb_id` that names the file `path`
/// serves, as its record is now ([`weighed_record`]): its copy of the show
/// ([`TorrentRecord::copy_of`]) at the quality the selection repoint ranks that slot at
/// ([`crate::selection::episode_slot_quality`], [`served_quality`]). `None` when it holds no copy
/// of the show.
pub(super) async fn slot_copy(
    app: &UpgradePass<'_>,
    hash: &str,
    tmdb_id: u64,
    path: &str,
) -> Option<TitleCopy> {
    let record = weighed_record(app, hash, MediaKind::Series, tmdb_id).await?;
    let mut copy = record.copy_of(MediaKind::Series, tmdb_id)?;
    copy.quality = served_quality(
        crate::selection::episode_slot_quality(&record, tmdb_id, path),
        path,
    );
    Some(copy)
}

/// The copies of one show that some torrents hold ([`show_copies`]), each with the record it was
/// read from.
pub(super) struct ShowCopies {
    /// `(hash, copy)`, in the order the torrents were asked for.
    pub(super) owned: Vec<(String, TitleCopy)>,
    /// The record of each, by lowercased hash: it gives each episode its own file's quality
    /// ([`episode_quality`]).
    pub(super) records: std::collections::HashMap<String, TorrentRecord>,
}

/// The copies of the show `tmdb_id` that the torrents `hashes` hold, read from their records as
/// they are now ([`weighed_record`], [`TorrentRecord::copy_of`]), with each record. A copy's
/// `provides` is the episodes its torrent places a file on for this show, whatever else the torrent
/// holds: a torrent that also holds another show counts with this show's episodes only, and one
/// whose files all sit beside the show, with no episode read (rule 42), counts with none, so no
/// phase replaces or prunes it as a copy of the show. A torrent that holds no copy of the show is
/// left out.
pub(super) async fn show_copies(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    hashes: &[String],
) -> ShowCopies {
    let mut owned = Vec::with_capacity(hashes.len());
    let mut records = std::collections::HashMap::with_capacity(hashes.len());
    for h in hashes {
        let Some(record) = weighed_record(app, h, MediaKind::Series, tmdb_id).await else {
            continue;
        };
        if let Some(copy) = record.copy_of(MediaKind::Series, tmdb_id) {
            owned.push((h.clone(), copy));
            records.insert(h.to_ascii_lowercase(), record);
        }
    }
    ShowCopies { owned, records }
}

/// The best quality across the copies of the title `kind` `tmdb_id` in the torrents `owned_hashes`
/// (the upgrade baseline; the pass passes a title's copies still in the provider account), each the
/// title's own copy in its torrent ([`title_copy`]: for a film, its own file's quality, never
/// another title's a set holds), or `None` when no copy is left (all pruned concurrently; a
/// dangling hash is skipped, not fatal). Chosen by [`points::bar`].
/// It gives the torrent of the copy that has it too.
pub(super) async fn best_owned_quality<'h>(
    app: &UpgradePass<'_>,
    kind: MediaKind,
    tmdb_id: u64,
    owned_hashes: &'h [String],
) -> Option<(QualitySummary, &'h String)> {
    let mut copies = Vec::with_capacity(owned_hashes.len());
    for h in owned_hashes {
        // A record concurrently pruned between grouping and here is no longer part of the owned set
        // the swap would delete, so SKIP it rather than aborting the whole baseline (which would
        // leave the title un-upgradeable while a dangling hash lingers in the group).
        if let Some(rec) = title_copy(app, h, kind, tmdb_id).await {
            copies.push((rec.quality, h));
        }
    }
    points::bar(&app.config.acquisition.prefs, copies)
}

/// The IMDB id to scrape the title `kind` `tmdb_id` with: prefer ANY record in `owned_hashes` that
/// carries a non-empty IMDB id for that title (Torrentio is IMDB-keyed; [`held_copy`]) over only
/// the lexicographically-first representative — in a mixed group the representative can be an
/// empty-imdb account-mirror record, which would otherwise permanently exclude an
/// otherwise-upgradeable title. `None` only when NO record has an id for it.
pub(super) async fn group_imdb_id(
    app: &AppState,
    kind: MediaKind,
    tmdb_id: u64,
    owned_hashes: &[String],
) -> Option<String> {
    for h in owned_hashes {
        if let Some(rec) = held_copy(app, h, kind, tmdb_id).await {
            if !rec.request.imdb_id.is_empty() {
                return Some(rec.request.imdb_id);
            }
        }
    }
    None
}

/// The owned record to use for a show group's scrape/stage metadata: prefer one with a non-empty
/// IMDB id (same reasoning as [`group_imdb_id`] — a mixed group's first record may be an empty-imdb
/// mirror), falling back to the first record so the no-imdb skip below still triggers cleanly.
pub(super) fn scrape_sample(owned: &[(String, TitleCopy)]) -> Option<TitleCopy> {
    owned
        .iter()
        .find(|(_, r)| !r.request.imdb_id.is_empty())
        .or_else(|| owned.first())
        .map(|(_, r)| r.clone())
}

/// The file a film or an episode is served from, as the pass judges a release against it.
#[derive(Debug, Clone)]
pub(super) struct ServedFile {
    /// The quality it is served at ([`served_quality`], [`episode_quality`]).
    pub(super) quality: QualitySummary,
    /// What it counts as by its sound and subtitles.
    pub(super) standing: Standing,
}

impl ServedFile {
    /// A file that sets no bar, such as one with the wrong sound: any known release improves on it.
    pub(super) fn with_no_bar() -> Self {
        ServedFile {
            quality: QualitySummary::unknown(),
            standing: Standing::WrongSound,
        }
    }

    /// Whether a release of quality `new` takes the place of this file, a single for the episode
    /// of a pack included: it is an improvement ([`points::improvement`]) that keeps the source of
    /// a file unchecked only for its languages ([`keeps_the_tier`]).
    pub(super) fn gives_way_to(
        &self,
        new: &QualitySummary,
        prefs: &crate::config::QualityPrefs,
    ) -> bool {
        points::improvement(&self.quality, new, prefs) == points::Improvement::Upgrade
            && keeps_the_tier(new, &self.quality, self.standing, prefs)
    }

    /// Whether a pack that serves the episode from this file may be replaced by one that serves it at
    /// `file`: when the file gives way to that ([`Self::gives_way_to`]) and, unless it has the wrong
    /// sound, that is worth a pack ([`a_better_pack`]).
    pub(super) fn goes_for_a_pack(
        &self,
        file: &QualitySummary,
        prefs: &crate::config::QualityPrefs,
    ) -> bool {
        self.gives_way_to(file, prefs)
            && (self.standing == Standing::WrongSound
                || a_better_pack(std::slice::from_ref(&self.quality), file, prefs))
    }

    /// Whether the episode may go into a season's pack that serves it at `pack`
    /// ([`points::may_gather`]), which keeps the source of such a file too (ruling 41 of the points
    /// plan).
    pub(super) fn goes_into(
        &self,
        pack: &QualitySummary,
        prefs: &crate::config::QualityPrefs,
    ) -> bool {
        points::may_gather(pack, &self.quality, prefs)
            && keeps_the_tier(pack, &self.quality, self.standing, prefs)
    }
}

/// `(hash, provides)` for each of the show's CURRENT owned records other than `pack_hash`, re-read
/// from the store (so a single staged — or a singleton or overlapping pack pruned — earlier this
/// tick is reflected, not the tick-start snapshot). Only `Verified` records count: a `Pending` record
/// carries its target episode in `provides` from add time but may still be reaped as dead, so a pack
/// must not be pruned on the strength of it. Filters by `MediaKind::Series` so a same-id movie never
/// counts. Presence on the provider is checked later, against the swap's listing
/// ([`PackPrune::resolve`]).
pub(super) async fn other_owned_coverage(
    app: &AppState,
    tmdb_id: u64,
    pack_hash: &str,
) -> Vec<(String, Vec<(u32, u32)>)> {
    app.store
        .all_copies()
        .await
        .into_iter()
        .filter(|(h, rec)| {
            !h.eq_ignore_ascii_case(pack_hash)
                && rec.request.tmdb_id == tmdb_id
                && rec.request.kind == MediaKind::Series
                && rec.status == OwnedStatus::Verified
        })
        .map(|(h, rec)| (h, rec.provides))
        .collect()
}

/// Re-derive the CURRENT owned hashes for a show group `(Series, tmdb_id)` from the store, lowercased.
/// Used to refresh the consolidation view after the per-episode upgrade phase mutates the group's
/// membership within a tick (see [`try_upgrade_show`]). Filters by `MediaKind::Series` so a movie
/// sharing the numeric `tmdb_id` is never folded into the show's set.
pub(super) async fn current_show_hashes(app: &AppState, tmdb_id: u64) -> Vec<String> {
    app.store
        .all_copies()
        .await
        .into_iter()
        .filter(|(_, rec)| rec.request.tmdb_id == tmdb_id && rec.request.kind == MediaKind::Series)
        .map(|(hash, _)| hash.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests;
