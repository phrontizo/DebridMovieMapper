//! Making and removing a correction (the re-match design,
//! `docs/superpowers/specs/2026-12-13-re-match-design.md`, whose rule numbers these are): what a
//! person's correction changes on a copy, planned from the copy's record, the release's
//! corrections and its listing, and written in one store transaction.

use std::collections::HashMap;
use std::time::Duration;

use serde::Serialize;
use tracing::{info, warn};

use crate::app_state::AppState;
use crate::corrections::{by_listed_path, Correction, Scope};
use crate::placing::titles_placed_on;
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::schema_v10::{film_placements, show_placements};
use crate::scraper::MediaKind;
use crate::store::{CorrectionWrite, OwnedStatus, PlayMove, SelectionEntry};
use crate::tasks::media_type_of;
use crate::tmdb_client::{error_is_permanent, TmdbClient};
use crate::torrents::{
    FetchedFor, FileRecord, Files, HeldTitle, Origin, Placement, TitleRef, TorrentRecord,
};
use crate::users::{Role, UserRecord};
use crate::vfs::is_video_file;
use crate::watchlist::ListChange;

/// What a person asks to correct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// One file of a copy: the release's hash and the file's path as the record holds it.
    File { hash: String, path: String },
    /// Every file of a copy shown as the title or beside it (rule 9).
    Title { hash: String, title: TitleRef },
    /// A title a member started, or one episode of it (rules 29 and 30).
    Mine {
        title: TitleRef,
        episode: Option<(u32, u32)>,
    },
    /// The removal of the correction of a file, with every correction made in the same act
    /// (rule 13).
    Undo { hash: String, path: String },
}

/// What the subject is said to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Film(u64),
    Show(u64),
    /// Episodes `first` to `last` of one season of a show (rule 10).
    Episodes {
        show: u64,
        season: u32,
        first: u32,
        last: u32,
    },
    /// Not a film or an episode.
    Nothing,
}

/// Why a correction was not planned or not made. Nothing is written for any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No record of the copy, no such file in it, or a file DMM does not treat as a video.
    NoSuchCopy,
    /// DMM is still checking the copy for the first time (rule 18).
    StillChecking,
    /// DMM has not read the copy's files yet (rule 18).
    NotReadYet,
    /// The user may not make this correction.
    NotAllowed,
    /// TMDB does not list the season or an episode named (rule 10).
    NoSuchEpisode,
    /// TMDB gave no answer in time (rule 5).
    TmdbUnavailable,
    /// The correction would change nothing, or the file has no correction to remove.
    NothingToChange,
    /// What the plan was drawn from changed before it was written (rule 38).
    Changed,
    /// The release's corrections, or the selection, cannot be read.
    Unreadable,
    /// The store did not take the write.
    Unsaved,
}

/// What a correction changes on one copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CopyChange {
    /// The release's hash, in lower case.
    pub hash: String,
    /// The record the plan was drawn from.
    pub before: TorrentRecord,
    /// The record as the correction leaves it.
    pub after: TorrentRecord,
    /// The release's whole corrections row afterwards; empty removes the row.
    pub corrections: Vec<Correction>,
    /// The release's corrections row the plan was drawn from.
    pub corrections_before: Vec<Correction>,
    /// The selection slots to clear, each with the entry it held when the plan was drawn: a
    /// film's slot that names the release when no file of it is placed on the film afterwards,
    /// and an episode's slot that names a file of the release not placed on the episode
    /// afterwards (rule 15, ruling 12).
    pub slots: Vec<(String, SelectionEntry)>,
}

/// Everything a correction changes, which [`apply`] writes in one transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub copies: Vec<CopyChange>,
    pub lists: Vec<ListChange>,
    pub plays: Vec<PlayMove>,
    /// The titles DMM fetches again (rule 22).
    pub refetch: Vec<TitleRef>,
    /// The titles the files were shown as.
    pub from: Vec<HeldTitle>,
    /// The title they are corrected to; `None` for nothing.
    pub to: Option<HeldTitle>,
    /// When the plan was made.
    pub at: u64,
}

impl Plan {
    /// The fingerprint of everything the plan would change, the time it was made left out
    /// (rule 38): a hash of the plan as JSON, as 16 hex digits, made with the hasher the Settings
    /// page's forms use. A plan made again later for the same change has the same fingerprint;
    /// one drawn from another record, another corrections row or another answer from TMDB has
    /// another. A plan that cannot be fingerprinted gives the empty string, which no confirming
    /// screen's fingerprint is, and [`apply`] refuses it.
    pub fn fingerprint(&self) -> String {
        self.try_fingerprint().unwrap_or_default()
    }

    /// [`Self::fingerprint`], or the error of a plan that does not encode.
    fn try_fingerprint(&self) -> Result<String, serde_json::Error> {
        use std::hash::{Hash, Hasher};
        let text = serde_json::to_string(&self.without_its_time())?;
        let mut hasher = std::hash::DefaultHasher::new();
        text.hash(&mut hasher);
        Ok(format!("{:016x}", hasher.finish()))
    }

    /// The plan with each time it sets to when it was made put at 0: its own, that of each
    /// correction it makes (one not in the row it was drawn from), and that of each play move.
    /// Every other time, a record's or a stored correction's, stays.
    fn without_its_time(&self) -> Plan {
        let mut plan = self.clone();
        plan.at = 0;
        for copy in &mut plan.copies {
            let before = &copy.corrections_before;
            for correction in &mut copy.corrections {
                if !before.contains(correction) {
                    correction.at = 0;
                }
            }
        }
        for play in &mut plan.plays {
            play.at = 0;
        }
        plan
    }
}

/// The plan of what `by`'s correction of `subject` to `target` (`None` for an undo) changes, made
/// at `now`. Nothing is written. Only an admin corrects a copy's files (rule 28); a member's
/// correction (`Subject::Mine`) is not planned. The copy's record, the release's corrections
/// (a row that does not decode is `Unreadable`), the release's cached listing (else the record's
/// files) and the selection slots are read, and the target is read from TMDB within `tmdb_wait`
/// (rule 5).
pub async fn plan(
    app: &AppState,
    by: &UserRecord,
    subject: &Subject,
    target: Option<&Target>,
    now: u64,
    tmdb_wait: Duration,
) -> Result<Plan, Refused> {
    let hash = match subject {
        Subject::Mine { .. } => return Err(Refused::NotAllowed),
        _ if by.role != Role::Admin => return Err(Refused::NotAllowed),
        Subject::File { hash, .. } | Subject::Title { hash, .. } | Subject::Undo { hash, .. } => {
            hash.to_ascii_lowercase()
        }
    };
    let record = app
        .store
        .get_torrent(hash.clone())
        .await
        .ok_or(Refused::NoSuchCopy)?;
    may_be_corrected(&record, subject)?;
    let corrections = app
        .store
        .corrections_of(hash.clone())
        .await
        .map_err(|_| Refused::Unreadable)?;
    let change = match (subject, target) {
        (Subject::Undo { path, .. }, _) => Change::Undo { path },
        (_, None) => return Err(Refused::NothingToChange),
        (Subject::File { path, .. }, Some(target)) => Change::File {
            path,
            to: resolve(&app.tmdb_client, target, tmdb_wait).await?,
        },
        (Subject::Title { title, .. }, Some(target)) => Change::Title {
            title: *title,
            to: resolve(&app.tmdb_client, target, tmdb_wait).await?,
        },
        (Subject::Mine { .. }, Some(_)) => return Err(Refused::NotAllowed),
    };
    let listing = listing_for(&app.store, &hash, files_to_correct(&record)?).await;
    let selection = app
        .store
        .try_all_selection()
        .await
        .map_err(|_| Refused::Unreadable)?;
    let drawn = Drawn {
        hash: &hash,
        record: &record,
        corrections: &corrections,
        listing: &listing,
        selection: &selection,
    };
    let planned = plan_copy(&drawn, change, by, now)?;
    Ok(Plan {
        copies: vec![planned.copy],
        lists: Vec::new(),
        plays: Vec::new(),
        refetch: Vec::new(),
        from: planned.from,
        to: planned.to,
        at: now,
    })
}

/// Make the correction `by` asked for: plan it again at `now`, and write it in one transaction
/// ([`crate::store::Store::apply_correction`]) when the plan's fingerprint is `drawn`, the one the
/// confirming screen was drawn with. `Changed` when it is not, or when the store finds a record or
/// a corrections row changed since the plan was made; `Unsaved` when the plan cannot be
/// fingerprinted, or the store fails; nothing is written then. A correction made
/// is logged at info with the user's name, the two titles and the first eight characters of the
/// hash (rule 40), and the scan is woken so the tree and Jellyfin follow at once (rule 8).
pub async fn apply(
    app: &AppState,
    by: &UserRecord,
    subject: &Subject,
    target: Option<&Target>,
    drawn: &str,
    now: u64,
    tmdb_wait: Duration,
) -> Result<Plan, Refused> {
    let plan = plan(app, by, subject, target, now, tmdb_wait).await?;
    let releases = || {
        let short: Vec<&str> = plan.copies.iter().map(|c| short(&c.hash)).collect();
        short.join(", ")
    };
    match plan.try_fingerprint() {
        Ok(fingerprint) if fingerprint == drawn => {}
        Ok(_) => return Err(Refused::Changed),
        Err(e) => {
            warn!(
                "correction: the correction of {} cannot be fingerprinted: {e}",
                releases()
            );
            return Err(Refused::Unsaved);
        }
    }
    let write = CorrectionWrite {
        copies: plan.copies.clone(),
        lists: plan.lists.clone(),
        plays: plan.plays.clone(),
        now,
    };
    match app.store.apply_correction(write).await {
        Ok(true) => {}
        Ok(false) => return Err(Refused::Changed),
        Err(e) => {
            warn!(
                "correction: the store did not take the correction of {}: {e}",
                releases()
            );
            return Err(Refused::Unsaved);
        }
    }
    let (from, to) = (
        names(&plan.from),
        plan.to
            .as_ref()
            .map_or_else(|| "nothing".to_string(), named),
    );
    for copy in &plan.copies {
        let release = short(&copy.hash);
        match subject {
            Subject::Undo { .. } => info!(
                "correction: {} removed a correction of {release}: {from} is {to} again",
                by.name
            ),
            _ => info!(
                "correction: {} corrected {release} from {from} to {to}",
                by.name
            ),
        }
    }
    app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
    Ok(plan)
}

/// The first eight characters of a hash, which a log names a release by.
fn short(hash: &str) -> &str {
    hash.get(..8).unwrap_or(hash)
}

/// A title as a log names it: its name, and its year when known.
fn named(title: &HeldTitle) -> String {
    match &title.year {
        Some(year) => format!("{} ({year})", title.title),
        None => title.title.clone(),
    }
}

fn names(titles: &[HeldTitle]) -> String {
    if titles.is_empty() {
        return "nothing".to_string();
    }
    titles.iter().map(named).collect::<Vec<_>>().join(", ")
}

/// A target with what TMDB gave for it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolved {
    Film(HeldTitle),
    Show(HeldTitle),
    /// The show, and the episodes of one season it lists.
    Episodes(HeldTitle, Vec<(u32, u32)>),
    Nothing,
}

impl Resolved {
    fn title(&self) -> Option<&HeldTitle> {
        match self {
            Resolved::Film(t) | Resolved::Show(t) | Resolved::Episodes(t, _) => Some(t),
            Resolved::Nothing => None,
        }
    }
}

/// What one plan changes on a copy.
enum Change<'a> {
    File { path: &'a str, to: Resolved },
    Title { title: TitleRef, to: Resolved },
    Undo { path: &'a str },
}

/// What a plan of one copy is drawn from.
struct Drawn<'a> {
    /// The release's hash, in lower case.
    hash: &'a str,
    record: &'a TorrentRecord,
    /// The release's corrections.
    corrections: &'a [Correction],
    /// The release's listing, which holds every file of the record.
    listing: &'a TorrentInfo,
    selection: &'a [(String, SelectionEntry)],
}

/// The plan of one copy, with the titles its files were and are shown as.
struct Planned {
    copy: CopyChange,
    from: Vec<HeldTitle>,
    to: Option<HeldTitle>,
}

/// `target` with what TMDB gives for its title (rule 4): the name, year, IMDB id and languages
/// ([`title_from_tmdb`]), and for episodes the check that TMDB lists the season and each episode
/// (rule 10). `TmdbUnavailable` when TMDB does not answer within `wait` or answers an error, but a
/// season TMDB refuses for good is `NoSuchEpisode`.
async fn resolve(tmdb: &TmdbClient, target: &Target, wait: Duration) -> Result<Resolved, Refused> {
    let read = async {
        Ok(match *target {
            Target::Film(id) => Resolved::Film(title_from_tmdb(tmdb, MediaKind::Movie, id).await?),
            Target::Show(id) => Resolved::Show(title_from_tmdb(tmdb, MediaKind::Series, id).await?),
            Target::Episodes {
                show,
                season,
                first,
                last,
            } => {
                if first > last {
                    return Err(Refused::NoSuchEpisode);
                }
                let title = title_from_tmdb(tmdb, MediaKind::Series, show).await?;
                let listed = match tmdb.season_air_dates(show, season).await {
                    Ok(listed) => listed,
                    Err(e) if error_is_permanent(&e) => return Err(Refused::NoSuchEpisode),
                    Err(_) => return Err(Refused::TmdbUnavailable),
                };
                let named: std::collections::BTreeSet<u32> = listed
                    .iter()
                    .map(|e| e.episode)
                    .filter(|e| (first..=last).contains(e))
                    .collect();
                if named.len() as u64 != u64::from(last - first) + 1 {
                    return Err(Refused::NoSuchEpisode);
                }
                Resolved::Episodes(title, named.into_iter().map(|e| (season, e)).collect())
            }
            Target::Nothing => Resolved::Nothing,
        })
    };
    tokio::time::timeout(wait, read)
        .await
        .unwrap_or(Err(Refused::TmdbUnavailable))
}

/// The title `kind` `tmdb_id` as TMDB gives it: its name, year and languages, and its IMDB id,
/// empty when TMDB knows none (decision 18).
async fn title_from_tmdb(
    tmdb: &TmdbClient,
    kind: MediaKind,
    tmdb_id: u64,
) -> Result<HeldTitle, Refused> {
    let media_type = media_type_of(kind);
    let details = tmdb
        .details(tmdb_id, media_type.clone())
        .await
        .map_err(|_| Refused::TmdbUnavailable)?;
    let imdb_id = tmdb
        .external_imdb_id(tmdb_id, media_type)
        .await
        .map_err(|_| Refused::TmdbUnavailable)?
        .unwrap_or_default();
    Ok(HeldTitle {
        kind,
        tmdb_id,
        title: details.title,
        year: details.year,
        imdb_id,
        original_language: details.original_language,
        spoken_languages: Some(details.spoken_languages),
    })
}

/// Whether the copy `record` may be corrected as `subject` asks: not while DMM is still checking
/// it for the first time, nor before its files are read (rule 18), and only on a video file it
/// holds (ruling 11) or a title one of its video files is shown as or beside.
fn may_be_corrected(record: &TorrentRecord, subject: &Subject) -> Result<(), Refused> {
    let files = files_to_correct(record)?;
    match subject {
        Subject::File { path, .. } | Subject::Undo { path, .. } => {
            correctable_file(files, path).map(|_| ())
        }
        Subject::Title { title, .. } if title_files(files, *title).is_empty() => {
            Err(Refused::NoSuchCopy)
        }
        Subject::Title { .. } => Ok(()),
        Subject::Mine { .. } => Err(Refused::NotAllowed),
    }
}

/// The files of the copy `record`, unless DMM is still checking it for the first time or has not
/// read its files yet (rule 18).
fn files_to_correct(record: &TorrentRecord) -> Result<&[FileRecord], Refused> {
    if record.status == OwnedStatus::Pending && record.re_added.is_none() {
        return Err(Refused::StillChecking);
    }
    match &record.files {
        Files::Read(files) => Ok(files),
        Files::Unread { .. } => Err(Refused::NotReadYet),
    }
}

/// The index of the file at `path`, when it is one DMM treats as a video (ruling 11).
fn correctable_file(files: &[FileRecord], path: &str) -> Result<usize, Refused> {
    files
        .iter()
        .position(|f| f.path == path && is_video_file(&f.path))
        .ok_or(Refused::NoSuchCopy)
}

/// The indexes of the video files shown as `title` or beside it (rule 9).
fn title_files(files: &[FileRecord], title: TitleRef) -> Vec<usize> {
    (0..files.len())
        .filter(|&i| {
            placed_title(&files[i].placement) == Some(title) && is_video_file(&files[i].path)
        })
        .collect()
}

/// The title a placement names or sits beside; none for a file on nothing beside no title.
fn placed_title(placement: &Placement) -> Option<TitleRef> {
    match placement {
        Placement::Film { tmdb_id } => Some(TitleRef {
            kind: MediaKind::Movie,
            tmdb_id: *tmdb_id,
        }),
        Placement::Episodes { tmdb_id, .. } => Some(TitleRef {
            kind: MediaKind::Series,
            tmdb_id: *tmdb_id,
        }),
        Placement::Nothing { beside } => *beside,
    }
}

/// The title a placement names or sits beside, as `record` holds it.
fn held_title(record: &TorrentRecord, placement: &Placement) -> Option<HeldTitle> {
    let title = placed_title(placement)?;
    record
        .titles
        .iter()
        .find(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
        .cloned()
}

/// The release's cached listing when it lists every file of the record as the record holds it,
/// else the record's files as a listing ([`listing_of_files`]).
async fn listing_for(store: &crate::store::Store, hash: &str, files: &[FileRecord]) -> TorrentInfo {
    store
        .load_all_infos()
        .await
        .into_values()
        .find(|info| {
            info.hash.eq_ignore_ascii_case(hash)
                && files.iter().all(|f| {
                    info.files
                        .iter()
                        .any(|l| l.path == f.path && l.bytes == f.bytes)
                })
        })
        .unwrap_or_else(|| listing_of_files(files))
}

/// A record's files as a listing of them, each selected, so they pair with corrections as a
/// listing's files do (ruling 4).
fn listing_of_files(files: &[FileRecord]) -> TorrentInfo {
    TorrentInfo {
        files: (1u32..)
            .zip(files)
            .map(|(id, f)| TorrentFile {
                id,
                path: f.path.clone(),
                bytes: f.bytes,
                selected: 1,
            })
            .collect(),
        ..Default::default()
    }
}

/// The plan of `change` on the copy `drawn` holds, made by `by` at `now`.
///
/// A file or a title gets the placement its target gives: a film, the episodes named, nothing
/// beside no title (rule 11), or for a title the placements `film_placements` and `show_placements`
/// give its files (rule 9). Each file moved gets a correction; one it already had keeps what DMM
/// showed the file as and how the copy had arrived then (decision 4). An undo puts each file of
/// the act back as its correction says it was, and takes those corrections off the row (rule 13).
/// The record keeps its `added_at` and `first_written`, since it is the same copy in the library;
/// its titles are those its files are placed on or beside, as `placing::place_torrent` takes them
/// from the corrections and the record, and its origin follows [`arrival_after`] (rule 17).
fn plan_copy(
    drawn: &Drawn<'_>,
    change: Change<'_>,
    by: &UserRecord,
    now: u64,
) -> Result<Planned, Refused> {
    let record = drawn.record;
    let files = files_to_correct(record)?;
    let row = drawn.corrections;
    // Every file of the record paired with its correction at once (ruling 4).
    let paired: HashMap<String, &Correction> = by_listed_path(row, &listing_of_files(files));
    let correction_of = |file: &FileRecord| paired.get(&file.path).copied();
    let arrived = arrival_before_corrections(record, row);

    // Each file that moves, by its index, with its new placement.
    let mut moves: Vec<(usize, Placement)> = Vec::new();
    let mut undone: Vec<&Correction> = Vec::new();
    let (from, to, scope) = match change {
        Change::File { path, to } => {
            let i = correctable_file(files, path)?;
            let placement = match &to {
                Resolved::Film(t) => Placement::Film { tmdb_id: t.tmdb_id },
                Resolved::Episodes(t, episodes) => Placement::Episodes {
                    tmdb_id: t.tmdb_id,
                    episodes: episodes.clone(),
                },
                Resolved::Show(t) => {
                    let video = listed(drawn.listing, &files[i])?;
                    show_placements(drawn.listing, &[video], t.tmdb_id)
                        .pop()
                        .unwrap_or(Placement::Nothing { beside: None })
                }
                Resolved::Nothing => Placement::Nothing { beside: None },
            };
            moves.push((i, placement));
            let from = held_title(record, &files[i].placement);
            (from.into_iter().collect(), to.title().cloned(), Scope::File)
        }
        Change::Title { title, to } => {
            let moved = title_files(files, title);
            if moved.is_empty() {
                return Err(Refused::NoSuchCopy);
            }
            let videos = moved
                .iter()
                .map(|&i| listed(drawn.listing, &files[i]))
                .collect::<Result<Vec<_>, _>>()?;
            let placements = match &to {
                Resolved::Film(t) => film_placements(&videos, t.tmdb_id),
                Resolved::Show(t) => show_placements(drawn.listing, &videos, t.tmdb_id),
                // The largest file is the episodes, as it would be the film, and the others sit
                // beside the show.
                Resolved::Episodes(t, episodes) => film_placements(&videos, t.tmdb_id)
                    .into_iter()
                    .map(|p| match p {
                        Placement::Film { tmdb_id } => Placement::Episodes {
                            tmdb_id,
                            episodes: episodes.clone(),
                        },
                        _ => Placement::Nothing {
                            beside: Some(TitleRef {
                                kind: MediaKind::Series,
                                tmdb_id: t.tmdb_id,
                            }),
                        },
                    })
                    .collect(),
                Resolved::Nothing => vec![Placement::Nothing { beside: None }; moved.len()],
            };
            moves = moved.into_iter().zip(placements).collect();
            let from = record
                .titles
                .iter()
                .filter(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
                .cloned()
                .collect();
            (from, to.title().cloned(), Scope::Title)
        }
        Change::Undo { path } => {
            let i = correctable_file(files, path)?;
            let said = correction_of(&files[i]).ok_or(Refused::NothingToChange)?;
            // A correction made as part of a correction to a whole title goes with every other
            // correction of that act: the same user at the same time (decision 3).
            undone = match said.scope {
                Scope::Title => row
                    .iter()
                    .filter(|c| c.scope == Scope::Title && c.by == said.by && c.at == said.at)
                    .collect(),
                Scope::File => vec![said],
            };
            let mut from: Vec<HeldTitle> = Vec::new();
            for (j, file) in files.iter().enumerate() {
                let Some(c) = correction_of(file) else {
                    continue;
                };
                if undone.iter().any(|u| std::ptr::eq(*u, c)) {
                    moves.push((j, c.was.clone()));
                    if let Some(title) = held_title(record, &file.placement) {
                        if !from.contains(&title) {
                            from.push(title);
                        }
                    }
                }
            }
            (from, said.was_title.clone(), said.scope)
        }
    };

    let corrected = |j: usize, placement: &Placement, earlier: Option<&Correction>| {
        let file = &files[j];
        Correction {
            path: file.path.clone(),
            bytes: file.bytes,
            to: placement.clone(),
            title: to.clone().filter(|_| placed_title(placement).is_some()),
            was: earlier.map_or_else(|| file.placement.clone(), |c| c.was.clone()),
            was_title: earlier.map_or_else(
                || held_title(record, &file.placement),
                |c| c.was_title.clone(),
            ),
            scope,
            by: by.id.clone(),
            by_name: by.name.clone(),
            at: now,
            origin: earlier.map_or(arrived.0, |c| c.origin),
            fetched_for: earlier.map_or(arrived.1, |c| c.fetched_for),
        }
    };
    let is_undone = |c: &Correction| undone.iter().any(|u| std::ptr::eq(*u, c));
    let mut corrections: Vec<Correction> = Vec::new();
    let mut put_back: Vec<HeldTitle> = Vec::new();
    if undone.is_empty() {
        // The row in its order, each moved file's correction in its place, and the corrections
        // of the files that had none after it.
        let mut written = vec![false; moves.len()];
        for c in row {
            let moved = moves.iter().position(|(j, _)| {
                correction_of(&files[*j]).is_some_and(|earlier| std::ptr::eq(earlier, c))
            });
            match moved {
                Some(k) => {
                    corrections.push(corrected(moves[k].0, &moves[k].1, Some(c)));
                    written[k] = true;
                }
                None => corrections.push(c.clone()),
            }
        }
        for ((j, placement), written) in moves.iter().zip(written) {
            if !written {
                corrections.push(corrected(*j, placement, None));
            }
        }
    } else {
        corrections = row.iter().filter(|c| !is_undone(c)).cloned().collect();
        put_back = moves
            .iter()
            .filter_map(|(j, _)| correction_of(&files[*j])?.was_title.clone())
            .collect();
    }

    let mut placed = files.to_vec();
    for (j, placement) in &moves {
        placed[*j].placement = placement.clone();
    }
    // The titles as placing takes them: those the corrections store, in the order of the files,
    // then those an undo puts back, then the record's.
    let correction_titles = by_listed_path(&corrections, &listing_of_files(&placed));
    let stored: Vec<HeldTitle> = placed
        .iter()
        .filter_map(|f| correction_titles.get(&f.path)?.title.clone())
        .chain(put_back)
        .chain(record.titles.iter().cloned())
        .collect();
    let mut after = TorrentRecord {
        titles: titles_placed_on(&placed, &stored, Vec::new()),
        files: Files::Read(placed),
        ..record.clone()
    };
    (after.origin, after.fetched_for) = arrival_after(record, arrived, &after);

    if after == *record && says_the_same(row, &corrections) {
        return Err(Refused::NothingToChange);
    }
    let slots = drawn
        .selection
        .iter()
        .filter(|(slot, entry)| {
            entry.hash.eq_ignore_ascii_case(drawn.hash) && !serves(&after, slot, entry)
        })
        .cloned()
        .collect();
    Ok(Planned {
        copy: CopyChange {
            hash: drawn.hash.to_string(),
            before: record.clone(),
            after,
            corrections,
            corrections_before: row.to_vec(),
            slots,
        },
        from,
        to,
    })
}

/// The listed file of `listing` that is the record's `file`.
fn listed<'a>(listing: &'a TorrentInfo, file: &FileRecord) -> Result<&'a TorrentFile, Refused> {
    listing
        .files
        .iter()
        .find(|l| l.path == file.path)
        .ok_or(Refused::NoSuchCopy)
}

/// Whether two corrections rows say the same of every file, whoever said it and whenever.
fn says_the_same(a: &[Correction], b: &[Correction]) -> bool {
    let what = |c: &Correction| {
        (
            c.path.clone(),
            c.bytes,
            c.to.clone(),
            c.title.clone(),
            c.was.clone(),
            c.was_title.clone(),
            c.origin,
            c.fetched_for,
        )
    };
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| what(x) == what(y))
}

/// Whether the selection slot `slot`, which names `record`'s release with `entry`, still serves
/// what it is for (ruling 12). A film's slot (`m|tmdb`) does while any file of the release is
/// placed on the film, whatever file it names, since the tree serves a film by the release its
/// slot names; a file shown beside the film does not count. An episode's slot
/// (`e|tmdb|season|episode`) does only while the file it names is placed on the episode, since
/// the tree checks an episode's slot by its file: another file of the release placed on it does
/// not count. A slot of another shape is left alone.
fn serves(record: &TorrentRecord, slot: &str, entry: &SelectionEntry) -> bool {
    let placed = match &record.files {
        Files::Read(files) => files
            .iter()
            .find(|f| f.path == entry.file_path)
            .map(|f| &f.placement),
        Files::Unread { .. } => None,
    };
    let parts: Vec<&str> = slot.split('|').collect();
    match parts.as_slice() {
        ["m", id] => id.parse().map_or(true, |id| record.film_copy(id).is_some()),
        ["e", id, season, episode] => match (id.parse::<u64>(), season.parse(), episode.parse()) {
            (Ok(id), Ok(season), Ok(episode)) => matches!(
                placed,
                Some(Placement::Episodes { tmdb_id, episodes })
                    if *tmdb_id == id && episodes.contains(&(season, episode))
            ),
            _ => true,
        },
        _ => true,
    }
}

/// How the torrent had arrived before any correction (rule 1): as the record says, unless the
/// record says it was added directly and a correction of the release says DMM had fetched it,
/// which is how a correction leaves a fetched copy that no longer holds what it was fetched for
/// (rule 17).
fn arrival_before_corrections(
    record: &TorrentRecord,
    corrections: &[Correction],
) -> (Origin, Option<FetchedFor>) {
    match corrections.iter().find(|c| c.origin == Origin::Fetched) {
        Some(c) if record.origin == Origin::AddedDirectly => (Origin::Fetched, c.fetched_for),
        _ => (record.origin, record.fetched_for),
    }
}

/// How the copy `after` counts as having arrived (rules 13 and 17): a copy DMM fetched (`arrived`)
/// that holds what it was fetched for is fetched, with what it was fetched for; one that no longer
/// holds it is added directly, with nothing it was fetched for; and one that did not hold it
/// before the correction either (`before`) stays as it was. A copy added directly stays so.
fn arrival_after(
    before: &TorrentRecord,
    arrived: (Origin, Option<FetchedFor>),
    after: &TorrentRecord,
) -> (Origin, Option<FetchedFor>) {
    match arrived {
        (Origin::Fetched, fetched_for) if holds_what_it_was_fetched_for(after, fetched_for) => {
            (Origin::Fetched, fetched_for)
        }
        (Origin::Fetched, fetched_for)
            if before.origin == Origin::Fetched
                && !holds_what_it_was_fetched_for(before, fetched_for) =>
        {
            (before.origin, before.fetched_for)
        }
        (Origin::Fetched, _) => (Origin::AddedDirectly, None),
        (Origin::AddedDirectly, _) => (before.origin, before.fetched_for),
    }
}

/// Whether `record` holds what it was fetched for (rule 17, ruling 13): the film's copy; the
/// episode a fetch for one episode asked for; an episode of the season a fetch for a season asked
/// for; or an episode of the show a fetch named no season of. Only a file placed on the film or on
/// an episode holds it: a file shown beside the title does not. Nothing named counts as held.
fn holds_what_it_was_fetched_for(record: &TorrentRecord, fetched_for: Option<FetchedFor>) -> bool {
    let Some(f) = fetched_for else {
        return true;
    };
    match (f.kind, f.season, f.episode) {
        (MediaKind::Movie, ..) => record.film_copy(f.tmdb_id).is_some(),
        (MediaKind::Series, Some(season), Some(episode)) => {
            record.episodes_of(f.tmdb_id).contains(&(season, episode))
        }
        (MediaKind::Series, Some(season), None) => record
            .episodes_of(f.tmdb_id)
            .iter()
            .any(|(s, _)| *s == season),
        (MediaKind::Series, None, _) => !record.episodes_of(f.tmdb_id).is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corrections::Scope;
    use crate::rd_client::{TorrentFile, TorrentInfo};
    use crate::schema_v10::show_placements;
    use crate::scraper::MediaKind;
    use crate::store::{OwnedStatus, SelectionEntry, Store};
    use crate::test_loopback::{serve_fn_or_hold, Loopback, Reply};
    use crate::tmdb_client::TmdbClient;
    use crate::torrents::fixtures::{
        added_directly, beside, episode_file, fetched, film, film_file, show, unplaced,
    };
    use crate::torrents::{FetchedFor, Files, Origin, Placement};
    use crate::users::Role;
    use std::sync::Arc;

    const HASH: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const OTHER_HASH: &str = "99999999aaaaaaaabbbbbbbbccccccccdddddddd";
    const GB: u64 = 1_000_000_000;
    const NOW: u64 = 1_800_000_000;
    const WAIT: Duration = Duration::from_secs(10);

    /// A film TMDB knows: its id, title, release date, IMDB id and spoken languages.
    type Film = (
        u64,
        &'static str,
        &'static str,
        Option<&'static str>,
        &'static [&'static str],
    );
    /// A show TMDB knows: its id, name, first air date, IMDB id, and each season it lists with
    /// its last episode.
    type Show = (
        u64,
        &'static str,
        &'static str,
        &'static str,
        &'static [(u32, u32)],
    );

    const FILMS: &[Film] = &[
        (37724, "Skyfall", "2012-10-25", Some("tt1074638"), &["en"]),
        (
            206647,
            "Spectre",
            "2015-10-26",
            Some("tt2379713"),
            &["en", "es"],
        ),
        (
            27205,
            "Inception",
            "2010-07-15",
            Some("tt1375666"),
            &["en", "ja"],
        ),
        (500, "Holiday Video", "2019-12-25", None, &[]),
    ];
    const SHOWS: &[Show] = &[
        (
            1396,
            "Breaking Bad",
            "2008-01-20",
            "tt0903747",
            &[(0, 3), (1, 7), (2, 13)],
        ),
        (
            1399,
            "Game of Thrones",
            "2011-04-17",
            "tt0944947",
            &[(1, 10)],
        ),
    ];

    /// TMDB's answer to a request for `path`: a title's details, its external ids or a season's
    /// episodes; a 404 for anything it does not know.
    fn tmdb_answer(path: &str) -> Reply {
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let id = |s: &str| s.parse::<u64>().unwrap_or(0);
        let film = |i: &str| FILMS.iter().find(|f| f.0 == id(i));
        let show = |i: &str| SHOWS.iter().find(|s| s.0 == id(i));
        let languages = |langs: &[&str]| -> String {
            let codes: Vec<String> = langs
                .iter()
                .map(|l| format!(r#"{{"iso_639_1":"{l}"}}"#))
                .collect();
            format!("[{}]", codes.join(","))
        };
        let body = match parts.as_slice() {
            ["movie", i] => film(i).map(|f| {
                format!(
                    r#"{{"title":"{}","release_date":"{}","original_language":"en","spoken_languages":{}}}"#,
                    f.1,
                    f.2,
                    languages(f.4)
                )
            }),
            ["movie", i, "external_ids"] => film(i).map(|f| match f.3 {
                Some(imdb) => format!(r#"{{"imdb_id":"{imdb}"}}"#),
                None => r#"{"imdb_id":null}"#.to_string(),
            }),
            ["tv", i] => show(i).map(|s| {
                format!(
                    r#"{{"name":"{}","first_air_date":"{}","original_language":"en","spoken_languages":[{{"iso_639_1":"en"}}]}}"#,
                    s.1, s.2
                )
            }),
            ["tv", i, "external_ids"] => show(i).map(|s| format!(r#"{{"imdb_id":"{}"}}"#, s.3)),
            ["tv", i, "season", season] => show(i).and_then(|s| {
                let season: u32 = season.parse().ok()?;
                let (_, last) = s.4.iter().find(|(n, _)| *n == season)?;
                let episodes: Vec<String> = (1..=*last)
                    .map(|e| format!(r#"{{"episode_number":{e},"air_date":"2010-01-01"}}"#))
                    .collect();
                Some(format!(r#"{{"episodes":[{}]}}"#, episodes.join(",")))
            }),
            _ => None,
        };
        match body {
            Some(body) => Reply::json(200, body),
            None => Reply::json(404, r#"{"status_code":34}"#),
        }
    }

    /// The path of a request, without its query.
    fn path_of(request: &str) -> String {
        let target = request
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or_default();
        target.split('?').next().unwrap_or_default().to_string()
    }

    /// An app after setup over `store`, whose TMDB answers as [`tmdb_answer`] says and never
    /// answers a request for one of the paths `held`.
    async fn app_over(store: &Store, held: &[&str]) -> (AppState, Loopback) {
        let held: Vec<String> = held.iter().map(|p| p.to_string()).collect();
        app_answering(store, move |path| {
            (!held.contains(&path.to_string())).then(|| tmdb_answer(path))
        })
        .await
    }

    /// An app after setup over `store`, whose TMDB answers a request for a path as `respond` says,
    /// and never where it says nothing.
    async fn app_answering(
        store: &Store,
        respond: impl Fn(&str) -> Option<Reply> + Send + Sync + 'static,
    ) -> (AppState, Loopback) {
        let server = serve_fn_or_hold(move |request| respond(&path_of(request))).await;
        let provider: Arc<dyn crate::provider::DebridProvider> =
            Arc::new(crate::provider::MockProvider::default());
        let mut app =
            crate::tasks::test_support::test_app(store.clone(), provider, None, false).await;
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base.clone()).unwrap());
        (app, server)
    }

    fn person(id: &str, name: &str, role: Role) -> UserRecord {
        UserRecord {
            id: id.into(),
            name: name.into(),
            role,
            password_hash: None,
            jellyfin_user_id: None,
            jellyfin_username: None,
            created_at: 0,
            tracking_since: None,
            credentials_version: 0,
        }
    }

    fn admin() -> UserRecord {
        person("a0a0a0a0a0a0a0a0", "admin", Role::Admin)
    }

    fn member() -> UserRecord {
        person("b1b1b1b1b1b1b1b1", "member", Role::User)
    }

    fn skyfall() -> HeldTitle {
        film(37724, "Skyfall", "2012")
    }

    fn casino_royale() -> HeldTitle {
        film(36557, "Casino Royale", "2006")
    }

    fn breaking_bad() -> HeldTitle {
        show(1396, "Breaking Bad", "2008")
    }

    /// A title as TMDB gives it: the IMDB id and languages of [`FILMS`] or [`SHOWS`].
    fn from_tmdb(kind: MediaKind, tmdb_id: u64) -> HeldTitle {
        let strings = |langs: &[&str]| langs.iter().map(|l| l.to_string()).collect();
        match kind {
            MediaKind::Movie => {
                let f = FILMS.iter().find(|f| f.0 == tmdb_id).unwrap();
                HeldTitle {
                    kind,
                    tmdb_id,
                    title: f.1.into(),
                    year: Some(f.2[..4].into()),
                    imdb_id: f.3.unwrap_or_default().into(),
                    original_language: Some("en".into()),
                    spoken_languages: Some(strings(f.4)),
                }
            }
            MediaKind::Series => {
                let s = SHOWS.iter().find(|s| s.0 == tmdb_id).unwrap();
                HeldTitle {
                    kind,
                    tmdb_id,
                    title: s.1.into(),
                    year: Some(s.2[..4].into()),
                    imdb_id: s.3.into(),
                    original_language: Some("en".into()),
                    spoken_languages: Some(strings(&["en"])),
                }
            }
        }
    }

    fn spectre() -> HeldTitle {
        from_tmdb(MediaKind::Movie, 206647)
    }

    fn inception() -> HeldTitle {
        from_tmdb(MediaKind::Movie, 27205)
    }

    fn movie(tmdb_id: u64) -> TitleRef {
        TitleRef {
            kind: MediaKind::Movie,
            tmdb_id,
        }
    }

    fn series(tmdb_id: u64) -> TitleRef {
        TitleRef {
            kind: MediaKind::Series,
            tmdb_id,
        }
    }

    const SKYFALL_FILE: &str = "Skyfall.2012.1080p.mkv";
    const SKYFALL_720P: &str = "Skyfall.2012.720p.mkv";

    /// Skyfall's copy, added directly: the film, and a smaller stream of it beside it.
    fn skyfall_copy() -> TorrentRecord {
        added_directly(
            vec![skyfall()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                beside(SKYFALL_720P, 4 * GB, MediaKind::Movie, 37724),
            ],
        )
    }

    fn the_film_is(tmdb_id: u64) -> Placement {
        Placement::Film { tmdb_id }
    }

    fn on_episodes(tmdb_id: u64, episodes: &[(u32, u32)]) -> Placement {
        Placement::Episodes {
            tmdb_id,
            episodes: episodes.to_vec(),
        }
    }

    fn beside_title(title: TitleRef) -> Placement {
        Placement::Nothing {
            beside: Some(title),
        }
    }

    fn on_nothing() -> Placement {
        Placement::Nothing { beside: None }
    }

    fn file_subject(path: &str) -> Subject {
        Subject::File {
            hash: HASH.into(),
            path: path.into(),
        }
    }

    fn undo(path: &str) -> Subject {
        Subject::Undo {
            hash: HASH.into(),
            path: path.into(),
        }
    }

    async fn store_with(rec: TorrentRecord) -> Store {
        let store = Store::in_memory();
        store.put_torrent(HASH.into(), rec).await.unwrap();
        store
    }

    /// The admin's plan of `subject` to `target` at `NOW`.
    async fn planned(
        app: &AppState,
        subject: &Subject,
        target: Option<&Target>,
    ) -> Result<Plan, Refused> {
        plan(app, &admin(), subject, target, NOW, WAIT).await
    }

    /// The admin's correction of `subject` to `target` at `at`, planned and then made.
    async fn corrected_at(
        app: &AppState,
        subject: &Subject,
        target: Option<&Target>,
        at: u64,
    ) -> Plan {
        let drawn = plan(app, &admin(), subject, target, at, WAIT)
            .await
            .unwrap()
            .fingerprint();
        apply(app, &admin(), subject, target, &drawn, at, WAIT)
            .await
            .unwrap()
    }

    async fn corrected(app: &AppState, subject: &Subject, target: Option<&Target>) -> Plan {
        corrected_at(app, subject, target, NOW).await
    }

    /// The one copy a plan changes.
    fn the_copy(plan: &Plan) -> &CopyChange {
        assert_eq!(plan.copies.len(), 1, "{plan:?}");
        &plan.copies[0]
    }

    fn placements(rec: &TorrentRecord) -> Vec<(String, Placement)> {
        match &rec.files {
            Files::Read(files) => files
                .iter()
                .map(|f| (f.path.clone(), f.placement.clone()))
                .collect(),
            Files::Unread { .. } => panic!("the files are unread"),
        }
    }

    fn at(path: &str, placement: Placement) -> (String, Placement) {
        (path.to_string(), placement)
    }

    /// Rules 1, 4 and 8: the file's placement is film B, the record's titles lose A and gain B as
    /// TMDB gave it, and the row's correction holds what DMM showed and how the copy arrived.
    #[tokio::test]
    async fn a_film_file_becomes_another_film() {
        let before = added_directly(
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        );
        let store = store_with(before.clone()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;

        let plan = planned(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await
        .unwrap();

        let copy = the_copy(&plan);
        assert_eq!(copy.hash, HASH);
        assert_eq!(copy.before, before);
        assert_eq!(
            placements(&copy.after),
            [at(SKYFALL_FILE, the_film_is(206647))]
        );
        assert_eq!(copy.after.titles, [spectre()]);
        assert_eq!(
            (copy.after.added_at, copy.after.first_written),
            (before.added_at, before.first_written),
            "the copy is the same copy in the library"
        );
        assert_eq!(
            copy.corrections,
            [Correction {
                path: SKYFALL_FILE.into(),
                bytes: 9 * GB,
                to: the_film_is(206647),
                title: Some(spectre()),
                was: the_film_is(37724),
                was_title: Some(skyfall()),
                scope: Scope::File,
                by: admin().id,
                by_name: "admin".into(),
                at: NOW,
                origin: Origin::AddedDirectly,
                fetched_for: None,
            }]
        );
        assert!(copy.corrections_before.is_empty());
        assert_eq!(
            (plan.from.clone(), plan.to.clone()),
            (vec![skyfall()], Some(spectre()))
        );
        assert!(plan.lists.is_empty() && plan.plays.is_empty() && plan.refetch.is_empty());
        assert_eq!(plan.at, NOW);
        // A plan writes nothing.
        assert_eq!(store.get_torrent(HASH.into()).await, Some(before));
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
    }

    /// Rule 10: a file of a show names the season and the first and last episode, season 0 too.
    #[tokio::test]
    async fn a_file_becomes_one_or_several_episodes() {
        let extra = "Breaking.Bad.Minisodes.mkv";
        let store = store_with(added_directly(
            vec![breaking_bad()],
            vec![
                episode_file("Breaking.Bad.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
                beside(extra, GB, MediaKind::Series, 1396),
            ],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;

        for (first, last, episodes) in [(2, 3, vec![(0, 2), (0, 3)]), (1, 1, vec![(0, 1)])] {
            let target = Target::Episodes {
                show: 1396,
                season: 0,
                first,
                last,
            };
            let plan = planned(&app, &file_subject(extra), Some(&target))
                .await
                .unwrap();
            let copy = the_copy(&plan);
            assert_eq!(
                placements(&copy.after)[1],
                at(extra, on_episodes(1396, &episodes))
            );
            assert_eq!(
                copy.after.titles,
                [from_tmdb(MediaKind::Series, 1396)],
                "the show as TMDB gave it"
            );
            assert_eq!(copy.corrections[0].was, beside_title(series(1396)));
        }
    }

    /// Rule 10: a season or an episode TMDB does not list is refused.
    #[tokio::test]
    async fn an_episode_tmdb_does_not_list_is_refused() {
        let store = store_with(added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S01E01.mkv",
                2 * GB,
                1396,
                &[(1, 1)],
            )],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject("Breaking.Bad.S01E01.mkv");
        for (season, first, last) in [(5, 1, 1), (1, 8, 8), (1, 7, 8), (1, 3, 2)] {
            let target = Target::Episodes {
                show: 1396,
                season,
                first,
                last,
            };
            assert_eq!(
                planned(&app, &subject, Some(&target)).await,
                Err(Refused::NoSuchEpisode),
                "season {season}, episodes {first} to {last}"
            );
        }
    }

    /// Rule 12: a film may become an episode, and an episode a film.
    #[tokio::test]
    async fn a_film_becomes_an_episode_and_an_episode_a_film() {
        let store = store_with(added_directly(
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let to_an_episode = Target::Episodes {
            show: 1399,
            season: 1,
            first: 1,
            last: 1,
        };
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_an_episode))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            placements(&copy.after),
            [at(SKYFALL_FILE, on_episodes(1399, &[(1, 1)]))]
        );
        assert_eq!(copy.after.titles, [from_tmdb(MediaKind::Series, 1399)]);

        let episode = "Breaking.Bad.S01E01.mkv";
        let store = store_with(added_directly(
            vec![breaking_bad()],
            vec![episode_file(episode, 2 * GB, 1396, &[(1, 1)])],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(episode), Some(&Target::Film(27205)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(placements(&copy.after), [at(episode, the_film_is(27205))]);
        assert_eq!(copy.after.titles, [inception()]);
        assert_eq!(plan.from, [breaking_bad()]);
    }

    /// Rule 11: a file corrected to nothing is placed on nothing, and a copy whose every file is
    /// nothing holds no title.
    #[tokio::test]
    async fn a_file_becomes_nothing() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_720P), Some(&Target::Nothing))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            placements(&copy.after),
            [
                at(SKYFALL_FILE, the_film_is(37724)),
                at(SKYFALL_720P, on_nothing())
            ]
        );
        assert_eq!(copy.after.titles, [skyfall()]);
        assert_eq!(copy.corrections[0].title, None);
        assert_eq!(plan.to, None);

        let store = store_with(added_directly(
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&Target::Nothing))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(placements(&copy.after), [at(SKYFALL_FILE, on_nothing())]);
        assert!(copy.after.titles.is_empty());
        assert_eq!(plan.from, [skyfall()]);
    }

    /// Rule 5: when TMDB gives no answer, for the title's details or for the season's episodes,
    /// nothing is planned and nothing changes.
    #[tokio::test]
    async fn tmdb_down_changes_nothing() {
        let before = added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S01E01.mkv",
                2 * GB,
                1396,
                &[(1, 1)],
            )],
        );
        let store = store_with(before.clone()).await;
        let subject = file_subject("Breaking.Bad.S01E01.mkv");
        let short = Duration::from_millis(500);
        let (app, _tmdb) = app_over(&store, &["/movie/206647"]).await;
        let to_spectre = Target::Film(206647);
        assert_eq!(
            plan(&app, &admin(), &subject, Some(&to_spectre), NOW, short).await,
            Err(Refused::TmdbUnavailable)
        );
        assert_eq!(
            apply(&app, &admin(), &subject, Some(&to_spectre), "", NOW, short).await,
            Err(Refused::TmdbUnavailable)
        );
        let (app, _tmdb) = app_over(&store, &["/tv/1396/season/1"]).await;
        let to_episode_2 = Target::Episodes {
            show: 1396,
            season: 1,
            first: 2,
            last: 2,
        };
        assert_eq!(
            plan(&app, &admin(), &subject, Some(&to_episode_2), NOW, short).await,
            Err(Refused::TmdbUnavailable)
        );
        assert_eq!(store.get_torrent(HASH.into()).await, Some(before));
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
    }

    /// Decision 18: a title TMDB knows no IMDB id for can be corrected to, with none.
    #[tokio::test]
    async fn a_title_with_no_imdb_id_is_corrected_to_with_none() {
        let store = store_with(added_directly(
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&Target::Film(500)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(copy.after.titles, [from_tmdb(MediaKind::Movie, 500)]);
        assert_eq!(copy.after.titles[0].imdb_id, "");
        assert_eq!(
            copy.corrections[0].title,
            Some(from_tmdb(MediaKind::Movie, 500))
        );
    }

    fn fetched_for_episode(tmdb_id: u64, season: u32, episode: u32) -> FetchedFor {
        FetchedFor {
            kind: MediaKind::Series,
            tmdb_id,
            season: Some(season),
            episode: Some(episode),
        }
    }

    fn fetched_for_film(tmdb_id: u64) -> FetchedFor {
        FetchedFor {
            kind: MediaKind::Movie,
            tmdb_id,
            season: None,
            episode: None,
        }
    }

    /// Rule 17: a fetched copy that no longer holds the film, or the episode, it was fetched for
    /// becomes one added directly, and its correction keeps how it had arrived.
    #[tokio::test]
    async fn a_fetched_copy_that_no_longer_holds_what_it_was_fetched_for_becomes_added_directly() {
        let store = store_with(fetched(
            &skyfall(),
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await
        .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            (copy.after.origin, copy.after.fetched_for),
            (Origin::AddedDirectly, None)
        );
        assert_eq!(
            (copy.corrections[0].origin, copy.corrections[0].fetched_for),
            (Origin::Fetched, Some(fetched_for_film(37724)))
        );

        let episode = "Breaking.Bad.S01E02.mkv";
        let store = store_with(TorrentRecord {
            fetched_for: Some(fetched_for_episode(1396, 1, 2)),
            ..fetched(
                &breaking_bad(),
                vec![breaking_bad()],
                vec![episode_file(episode, 2 * GB, 1396, &[(1, 2)])],
            )
        })
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let to_episode_3 = Target::Episodes {
            show: 1396,
            season: 1,
            first: 3,
            last: 3,
        };
        let plan = planned(&app, &file_subject(episode), Some(&to_episode_3))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(copy.after.titles, [from_tmdb(MediaKind::Series, 1396)]);
        assert_eq!(
            (copy.after.origin, copy.after.fetched_for),
            (Origin::AddedDirectly, None)
        );
    }

    /// Ruling 13: a copy holds what it was fetched for through a file placed on the film or on an
    /// episode, and a file shown beside the title does not hold it. A copy fetched for a whole
    /// show left with only an extra beside the show, and one fetched for a film left with only a
    /// smaller stream beside the film, become added directly, and the undo makes each fetched
    /// again (ruling 14).
    #[tokio::test]
    async fn a_fetched_copy_left_with_only_a_file_beside_its_title_becomes_added_directly() {
        let episode = "Breaking.Bad.S01E01.mkv";
        let show_copy = fetched(
            &breaking_bad(),
            vec![breaking_bad()],
            vec![
                episode_file(episode, 2 * GB, 1396, &[(1, 1)]),
                beside("Breaking.Bad.Extras.mkv", GB, MediaKind::Series, 1396),
            ],
        );
        let film_copy = fetched(
            &skyfall(),
            vec![skyfall()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                beside(SKYFALL_720P, 4 * GB, MediaKind::Movie, 37724),
            ],
        );
        for (before, moved) in [(show_copy, episode), (film_copy, SKYFALL_FILE)] {
            let fetched_for = before.fetched_for;
            let store = store_with(before).await;
            let (app, _tmdb) = app_over(&store, &[]).await;

            corrected(&app, &file_subject(moved), Some(&Target::Film(206647))).await;
            let after = store.get_torrent(HASH.into()).await.unwrap();
            assert_eq!(
                (after.origin, after.fetched_for),
                (Origin::AddedDirectly, None),
                "{moved}"
            );

            corrected_at(&app, &undo(moved), None, NOW + 60).await;
            let undone = store.get_torrent(HASH.into()).await.unwrap();
            assert_eq!(
                (undone.origin, undone.fetched_for),
                (Origin::Fetched, fetched_for),
                "{moved}"
            );
        }
    }

    /// Rule 17: a fetched set that still holds the film it was fetched for stays fetched.
    #[tokio::test]
    async fn a_fetched_set_that_still_holds_its_film_stays_fetched() {
        let casino = "Casino.Royale.2006.mkv";
        let before = fetched(
            &skyfall(),
            vec![skyfall(), casino_royale()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                film_file(casino, 8 * GB, 36557),
            ],
        );
        let store = store_with(before.clone()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(casino), Some(&Target::Film(206647)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            (copy.after.origin, copy.after.fetched_for),
            (Origin::Fetched, before.fetched_for)
        );
        assert_eq!(copy.after.titles, [spectre(), skyfall()]);
        assert_eq!(plan.from, [casino_royale()]);
    }

    /// Rule 15: a slot that names the release for a film or an episode it no longer holds is
    /// cleared; one for an episode it still holds, and one of another release, are not.
    #[tokio::test]
    async fn a_slot_that_names_the_release_for_what_it_no_longer_holds_is_cleared() {
        let (e1, e2) = ("Breaking.Bad.S01E01.mkv", "Breaking.Bad.S01E02.mkv");
        let store = store_with(added_directly(
            vec![breaking_bad()],
            vec![
                episode_file(e1, 2 * GB, 1396, &[(1, 1)]),
                episode_file(e2, 2 * GB, 1396, &[(1, 2)]),
            ],
        ))
        .await;
        let slot = |hash: &str, path: &str| SelectionEntry {
            hash: hash.into(),
            file_path: path.into(),
        };
        for (key, entry) in [
            ("e|1396|1|1", slot(HASH, e1)),
            ("e|1396|1|2", slot(HASH, e2)),
            ("e|1396|1|3", slot(OTHER_HASH, "other.mkv")),
        ] {
            store.put_selection(key.into(), entry).await.unwrap();
        }
        let (app, _tmdb) = app_over(&store, &[]).await;
        let to_episode_3 = Target::Episodes {
            show: 1396,
            season: 1,
            first: 3,
            last: 3,
        };
        let plan = planned(&app, &file_subject(e2), Some(&to_episode_3))
            .await
            .unwrap();
        assert_eq!(
            the_copy(&plan).slots,
            [("e|1396|1|2".to_string(), slot(HASH, e2))]
        );

        let store = store_with(skyfall_copy()).await;
        store
            .put_selection("m|37724".into(), slot(HASH, SKYFALL_FILE))
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(
            &app,
            &file_subject(SKYFALL_720P),
            Some(&Target::Film(206647)),
        )
        .await
        .unwrap();
        assert!(the_copy(&plan).slots.is_empty(), "it still holds Skyfall");
        let plan = planned(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await
        .unwrap();
        assert_eq!(
            the_copy(&plan).slots,
            [("m|37724".to_string(), slot(HASH, SKYFALL_FILE))]
        );
    }

    /// Rule 15 as ruling 12 reads it: an episode's slot names a file, and the tree checks a slot
    /// by its file. Two episodes of one release swapped by two corrections leave no slot naming a
    /// file for an episode it is not placed on, though the release still holds both episodes.
    #[tokio::test]
    async fn swapping_two_episodes_of_a_release_clears_the_slot_that_names_the_moved_file() {
        let (a, b) = ("Breaking.Bad.S01E02.mkv", "Breaking.Bad.S01E03.mkv");
        let store = store_with(added_directly(
            vec![breaking_bad()],
            vec![
                episode_file(a, 2 * GB, 1396, &[(1, 2)]),
                episode_file(b, 2 * GB, 1396, &[(1, 3)]),
            ],
        ))
        .await;
        let entry = |path: &str| SelectionEntry {
            hash: HASH.into(),
            file_path: path.into(),
        };
        store
            .put_selection("e|1396|1|2".into(), entry(a))
            .await
            .unwrap();
        store
            .put_selection("e|1396|1|3".into(), entry(b))
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let episode = |n| Target::Episodes {
            show: 1396,
            season: 1,
            first: n,
            last: n,
        };

        let plan = corrected(&app, &file_subject(a), Some(&episode(3))).await;
        assert_eq!(
            the_copy(&plan).slots,
            [("e|1396|1|2".to_string(), entry(a))]
        );
        let plan = corrected_at(&app, &file_subject(b), Some(&episode(2)), NOW + 60).await;
        assert_eq!(
            the_copy(&plan).slots,
            [("e|1396|1|3".to_string(), entry(b))],
            "the release still holds 1x03, through the other file"
        );

        let record = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(
            placements(&record),
            [
                at(a, on_episodes(1396, &[(1, 3)])),
                at(b, on_episodes(1396, &[(1, 2)]))
            ]
        );
        assert_eq!(store.all_selection().await, []);
    }

    /// Ruling 12 for a film: the tree serves a film by the release its slot names, so in a set of
    /// two films the slot stays as it is, path included, while any file of the release is placed
    /// on the film, though the file it names is corrected away. It is cleared once no file is, a
    /// file shown beside the film not counting.
    #[tokio::test]
    async fn a_films_slot_stays_while_any_file_of_the_release_is_the_film() {
        let other_film = "Spectre.2015.1080p.mkv";
        let store = store_with(added_directly(
            vec![skyfall(), spectre()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                beside(SKYFALL_720P, 4 * GB, MediaKind::Movie, 37724),
                film_file(other_film, 8 * GB, 206647),
            ],
        ))
        .await;
        let entry = SelectionEntry {
            hash: HASH.into(),
            file_path: SKYFALL_FILE.into(),
        };
        store
            .put_selection("m|37724".into(), entry.clone())
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;

        let plan = corrected(&app, &file_subject(other_film), Some(&Target::Film(37724))).await;
        assert!(
            the_copy(&plan).slots.is_empty(),
            "the file the slot names is still the film"
        );
        let plan = corrected_at(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(27205)),
            NOW + 60,
        )
        .await;
        assert!(
            the_copy(&plan).slots.is_empty(),
            "the release still holds Skyfall, through the other file"
        );
        assert_eq!(
            store.get_selection("m|37724".into()).await,
            Some(entry.clone())
        );

        let plan = corrected_at(
            &app,
            &file_subject(other_film),
            Some(&Target::Film(27205)),
            NOW + 120,
        )
        .await;
        assert_eq!(
            the_copy(&plan).slots,
            [("m|37724".to_string(), entry)],
            "only a file beside Skyfall is left"
        );
        assert_eq!(store.get_selection("m|37724".into()).await, None);
    }

    /// A selection that cannot be read is not taken for one with no slot to clear: the plan is
    /// refused.
    #[tokio::test]
    async fn a_selection_that_cannot_be_read_is_refused() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        store.make_selection_table_unreadable();
        assert_eq!(
            planned(
                &app,
                &file_subject(SKYFALL_FILE),
                Some(&Target::Film(206647))
            )
            .await,
            Err(Refused::Unreadable)
        );
    }

    /// Rule 18: a copy DMM is still checking for the first time cannot be corrected; one it
    /// added back after a lapse can.
    #[tokio::test]
    async fn a_copy_still_being_checked_is_refused() {
        let pending = TorrentRecord {
            status: OwnedStatus::Pending,
            ..skyfall_copy()
        };
        let store = store_with(pending.clone()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        let target = Target::Film(206647);
        assert_eq!(
            planned(&app, &subject, Some(&target)).await,
            Err(Refused::StillChecking)
        );
        assert_eq!(
            planned(&app, &undo(SKYFALL_FILE), None).await,
            Err(Refused::StillChecking)
        );

        let store = store_with(TorrentRecord {
            re_added: Some(OwnedStatus::Verified),
            ..pending
        })
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        assert!(planned(&app, &subject, Some(&target)).await.is_ok());
    }

    /// Rule 18: a copy whose files DMM has not read cannot be corrected.
    #[tokio::test]
    async fn a_copy_whose_files_are_unread_is_refused() {
        let store = store_with(TorrentRecord {
            files: Files::Unread {
                episodes: vec![],
                quality: None,
            },
            ..skyfall_copy()
        })
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        assert_eq!(
            planned(
                &app,
                &file_subject(SKYFALL_FILE),
                Some(&Target::Film(206647))
            )
            .await,
            Err(Refused::NotReadYet)
        );
    }

    /// Ruling 11: a file DMM does not treat as a video, and a file the copy does not hold, cannot
    /// be corrected.
    #[tokio::test]
    async fn a_file_dmm_does_not_treat_as_a_video_cannot_be_corrected() {
        let sample = "Skyfall.2012.Sample.mkv";
        assert!(!crate::vfs::is_video_file(sample));
        let store = store_with(added_directly(
            vec![skyfall()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                beside(sample, GB / 10, MediaKind::Movie, 37724),
            ],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        for path in [sample, "Not.In.The.Copy.mkv"] {
            assert_eq!(
                planned(&app, &file_subject(path), Some(&Target::Film(206647))).await,
                Err(Refused::NoSuchCopy),
                "{path}"
            );
        }
        let elsewhere = Subject::File {
            hash: OTHER_HASH.into(),
            path: SKYFALL_FILE.into(),
        };
        assert_eq!(
            planned(&app, &elsewhere, Some(&Target::Film(206647))).await,
            Err(Refused::NoSuchCopy)
        );
    }

    /// Rule 28: only an admin corrects a copy's files, and a member's own correction is not built
    /// yet.
    #[tokio::test]
    async fn a_member_and_a_title_of_ones_own_are_not_allowed() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let target = Target::Film(206647);
        assert_eq!(
            plan(
                &app,
                &member(),
                &file_subject(SKYFALL_FILE),
                Some(&target),
                NOW,
                WAIT
            )
            .await,
            Err(Refused::NotAllowed)
        );
        let mine = Subject::Mine {
            title: movie(37724),
            episode: None,
        };
        assert_eq!(
            planned(&app, &mine, Some(&target)).await,
            Err(Refused::NotAllowed)
        );
    }

    /// A release whose corrections row does not decode is never corrected, nor a correction of it
    /// removed.
    #[tokio::test]
    async fn a_release_whose_corrections_cannot_be_read_is_refused() {
        let store = store_with(skyfall_copy()).await;
        store.put_raw_row("corrections", HASH, b"not a correction");
        let (app, _tmdb) = app_over(&store, &[]).await;
        assert_eq!(
            planned(
                &app,
                &file_subject(SKYFALL_FILE),
                Some(&Target::Film(206647))
            )
            .await,
            Err(Refused::Unreadable)
        );
        assert_eq!(
            planned(&app, &undo(SKYFALL_FILE), None).await,
            Err(Refused::Unreadable)
        );
    }

    /// Decision 4: a file corrected a second time keeps what DMM showed it as before the first
    /// correction, and how the copy had arrived then.
    #[tokio::test]
    async fn a_file_corrected_twice_keeps_what_dmm_first_showed() {
        let store = store_with(fetched(
            &skyfall(),
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        corrected(&app, &subject, Some(&Target::Film(206647))).await;

        let plan = planned(&app, &subject, Some(&Target::Film(27205)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(copy.corrections.len(), 1);
        let c = &copy.corrections[0];
        assert_eq!(
            (c.to.clone(), c.title.clone()),
            (the_film_is(27205), Some(inception()))
        );
        assert_eq!(
            (c.was.clone(), c.was_title.clone()),
            (the_film_is(37724), Some(skyfall()))
        );
        assert_eq!(
            (c.origin, c.fetched_for),
            (Origin::Fetched, Some(fetched_for_film(37724)))
        );
        assert_eq!(copy.after.titles, [inception()]);
        assert_eq!(plan.from, [spectre()]);
    }

    #[tokio::test]
    async fn the_same_correction_again_is_nothing_to_change() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        corrected(&app, &subject, Some(&Target::Film(206647))).await;
        assert_eq!(
            planned(&app, &subject, Some(&Target::Film(206647))).await,
            Err(Refused::NothingToChange)
        );
    }

    /// Rule 38: the fingerprint leaves the times out, so a plan made again later for the same
    /// change has the same one; a change of the copy changes it.
    #[tokio::test]
    async fn the_fingerprint_leaves_out_the_time_and_follows_the_copy() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        let target = Target::Film(206647);
        let by = admin();
        let at = |now| plan(&app, &by, &subject, Some(&target), now, WAIT);
        let first = at(NOW).await.unwrap().fingerprint();
        assert_eq!(first.len(), 16);
        assert_eq!(at(NOW + 90).await.unwrap().fingerprint(), first);
        store
            .put_torrent(
                HASH.into(),
                TorrentRecord {
                    titles: vec![HeldTitle {
                        imdb_id: String::new(),
                        ..skyfall()
                    }],
                    ..skyfall_copy()
                },
            )
            .await
            .unwrap();
        assert_ne!(at(NOW).await.unwrap().fingerprint(), first);
    }

    /// The plan's own time is left out by its field, not wherever the same number stands: two
    /// plans of the same change that differ only in when the record was added, each made in the
    /// second its record was added, differ.
    #[tokio::test]
    async fn a_time_other_than_the_plans_own_counts_in_the_fingerprint() {
        let mut fingerprints = Vec::new();
        for now in [NOW, NOW + 60] {
            let store = store_with(TorrentRecord {
                added_at: now,
                ..skyfall_copy()
            })
            .await;
            let (app, _tmdb) = app_over(&store, &[]).await;
            let made = plan(
                &app,
                &admin(),
                &file_subject(SKYFALL_FILE),
                Some(&Target::Film(206647)),
                now,
                WAIT,
            )
            .await
            .unwrap();
            fingerprints.push(made.fingerprint());
        }
        assert_ne!(fingerprints[0], fingerprints[1]);
    }

    /// Rule 9: every file shown as the film or beside it moves; the largest is film B and the
    /// others sit beside B, each with a correction of the title.
    #[tokio::test]
    async fn every_file_shown_as_the_film_or_beside_it_moves() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: movie(37724),
        };
        let plan = planned(&app, &subject, Some(&Target::Film(206647)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            placements(&copy.after),
            [
                at(SKYFALL_FILE, the_film_is(206647)),
                at(SKYFALL_720P, beside_title(movie(206647)))
            ]
        );
        assert_eq!(copy.after.titles, [spectre()]);
        let said: Vec<(Placement, Placement, Scope, Option<HeldTitle>)> = copy
            .corrections
            .iter()
            .map(|c| (c.was.clone(), c.to.clone(), c.scope, c.was_title.clone()))
            .collect();
        assert_eq!(
            said,
            [
                (
                    the_film_is(37724),
                    the_film_is(206647),
                    Scope::Title,
                    Some(skyfall())
                ),
                (
                    beside_title(movie(37724)),
                    beside_title(movie(206647)),
                    Scope::Title,
                    Some(skyfall())
                ),
            ]
        );
        assert!(copy.corrections.iter().all(|c| c.title == Some(spectre())));
        assert_eq!(
            (plan.from.clone(), plan.to.clone()),
            (vec![skyfall()], Some(spectre()))
        );
    }

    /// Rule 9: a show becomes another show episode for episode, and a file with no code is placed
    /// as `show_placements` places one.
    #[tokio::test]
    async fn a_show_becomes_another_show_episode_for_episode() {
        let files = vec![
            episode_file("Show.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
            episode_file("Show.S01E02E03.mkv", 3 * GB, 1396, &[(1, 2), (1, 3)]),
            beside("Show.Pilot.Unaired.mkv", GB, MediaKind::Series, 1396),
        ];
        let store = store_with(added_directly(vec![breaking_bad()], files.clone())).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: series(1396),
        };
        let plan = planned(&app, &subject, Some(&Target::Show(1399)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        let listing = TorrentInfo {
            files: (1u32..)
                .zip(&files)
                .map(|(id, f)| TorrentFile {
                    id,
                    path: f.path.clone(),
                    bytes: f.bytes,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        };
        let videos: Vec<&TorrentFile> = listing.files.iter().collect();
        let expected = show_placements(&listing, &videos, 1399);
        assert_eq!(
            expected[..2],
            [
                on_episodes(1399, &[(1, 1)]),
                on_episodes(1399, &[(1, 2), (1, 3)])
            ]
        );
        let after: Vec<Placement> = placements(&copy.after)
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(after, expected);
        assert_eq!(copy.after.titles, [from_tmdb(MediaKind::Series, 1399)]);
        assert!(copy.corrections.iter().all(|c| c.scope == Scope::Title));
    }

    /// Rule 9: only the files shown as the title or beside it move.
    #[tokio::test]
    async fn the_files_of_the_copys_other_titles_stay() {
        let casino = "Casino.Royale.2006.mkv";
        let store = store_with(added_directly(
            vec![skyfall(), casino_royale()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                film_file(casino, 8 * GB, 36557),
                unplaced("Home.Video.mkv", 3 * GB),
            ],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: movie(37724),
        };
        let plan = planned(&app, &subject, Some(&Target::Film(206647)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            placements(&copy.after),
            [
                at(SKYFALL_FILE, the_film_is(206647)),
                at(casino, the_film_is(36557)),
                at("Home.Video.mkv", on_nothing()),
            ]
        );
        assert_eq!(copy.after.titles, [spectre(), casino_royale()]);
        assert_eq!(copy.corrections.len(), 1);
    }

    #[tokio::test]
    async fn a_title_becomes_nothing() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: movie(37724),
        };
        let plan = planned(&app, &subject, Some(&Target::Nothing))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        assert_eq!(
            placements(&copy.after),
            [
                at(SKYFALL_FILE, on_nothing()),
                at(SKYFALL_720P, on_nothing())
            ]
        );
        assert!(copy.after.titles.is_empty());
        assert_eq!(copy.corrections.len(), 2);
        assert_eq!(
            (plan.from.clone(), plan.to.clone()),
            (vec![skyfall()], None)
        );
    }

    /// Rule 13: removing a correction places the file as it was, with the title it had as the
    /// correction stored it; the row loses the correction, and goes with its last.
    #[tokio::test]
    async fn removing_a_correction_puts_the_file_back_as_it_was() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await;
        corrected(
            &app,
            &file_subject(SKYFALL_720P),
            Some(&Target::Film(27205)),
        )
        .await;

        let plan = corrected(&app, &undo(SKYFALL_FILE), None).await;
        let copy = the_copy(&plan);
        assert_eq!(
            placements(&copy.after),
            [
                at(SKYFALL_FILE, the_film_is(37724)),
                at(SKYFALL_720P, the_film_is(27205))
            ]
        );
        assert!(copy.after.titles.contains(&skyfall()));
        assert!(!copy.after.titles.contains(&spectre()));
        assert_eq!(
            (plan.from.clone(), plan.to.clone()),
            (vec![spectre()], Some(skyfall()))
        );
        let row = store.corrections_of(HASH.into()).await.unwrap();
        assert_eq!(row.len(), 1);
        assert_eq!(row[0].path, SKYFALL_720P);

        corrected(&app, &undo(SKYFALL_720P), None).await;
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
        let rec = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(placements(&rec), placements(&skyfall_copy()));
        assert_eq!(rec.titles, [skyfall()]);
    }

    /// Rule 13 with decision 3: removing one file's part of a correction to a whole title removes
    /// every correction of that act, and no other.
    #[tokio::test]
    async fn removing_one_file_of_a_titles_correction_removes_that_act_and_no_other() {
        let mut rec = skyfall_copy();
        let Files::Read(files) = &mut rec.files else {
            unreachable!()
        };
        files.push(unplaced("Home.Video.mkv", 3 * GB));
        let store = store_with(rec.clone()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let whole = Subject::Title {
            hash: HASH.into(),
            title: movie(37724),
        };
        corrected_at(&app, &whole, Some(&Target::Film(206647)), NOW).await;
        corrected_at(
            &app,
            &file_subject("Home.Video.mkv"),
            Some(&Target::Film(27205)),
            NOW + 10,
        )
        .await;

        corrected_at(&app, &undo(SKYFALL_720P), None, NOW + 20).await;
        let after = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(
            placements(&after),
            [
                at(SKYFALL_FILE, the_film_is(37724)),
                at(SKYFALL_720P, beside_title(movie(37724))),
                at("Home.Video.mkv", the_film_is(27205)),
            ]
        );
        let row = store.corrections_of(HASH.into()).await.unwrap();
        assert_eq!(row.len(), 1);
        assert_eq!(row[0].path, "Home.Video.mkv");
    }

    /// Rule 13 with rule 17: a copy the correction made one added directly is fetched again, with
    /// what it was fetched for, once it holds that again.
    #[tokio::test]
    async fn a_copy_made_added_directly_is_fetched_again_once_it_holds_what_it_was_fetched_for() {
        let before = fetched(
            &skyfall(),
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        );
        let store = store_with(before.clone()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await;
        let rec = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(rec.origin, Origin::AddedDirectly);

        corrected(&app, &undo(SKYFALL_FILE), None).await;
        let rec = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(
            (rec.origin, rec.fetched_for),
            (Origin::Fetched, Some(fetched_for_film(37724)))
        );
        assert_eq!(rec, before);
    }

    #[tokio::test]
    async fn removing_a_correction_from_a_file_with_none_is_nothing_to_change() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await;
        assert_eq!(
            planned(&app, &undo(SKYFALL_720P), None).await,
            Err(Refused::NothingToChange)
        );
    }

    /// Rule 8: `apply` writes the record, the row and the slots.
    #[tokio::test]
    async fn apply_writes_the_record_the_row_and_the_slots() {
        let store = store_with(skyfall_copy()).await;
        store
            .put_selection(
                "m|37724".into(),
                SelectionEntry {
                    hash: HASH.into(),
                    file_path: SKYFALL_FILE.into(),
                },
            )
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await;
        let copy = the_copy(&plan);
        assert_eq!(
            store.get_torrent(HASH.into()).await,
            Some(copy.after.clone())
        );
        assert_eq!(
            store.corrections_of(HASH.into()).await.unwrap(),
            copy.corrections
        );
        assert_eq!(store.get_selection("m|37724".into()).await, None);
    }

    /// Rule 38: a plan whose fingerprint is not the one the screen was drawn with is refused, and
    /// so is one whose copy the scan rewrote between the screen and the press.
    #[tokio::test]
    async fn apply_with_another_fingerprint_is_changed_and_writes_nothing() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        let target = Target::Film(206647);
        let drawn = planned(&app, &subject, Some(&target))
            .await
            .unwrap()
            .fingerprint();
        assert_eq!(
            apply(
                &app,
                &admin(),
                &subject,
                Some(&target),
                "0123456789abcdef",
                NOW,
                WAIT
            )
            .await,
            Err(Refused::Changed)
        );
        assert_eq!(
            apply(&app, &admin(), &subject, Some(&target), "", NOW, WAIT).await,
            Err(Refused::Changed),
            "the empty fingerprint, of a plan that cannot be fingerprinted, is no plan's"
        );
        let rewritten = TorrentRecord {
            added_at: skyfall_copy().added_at + 1,
            ..skyfall_copy()
        };
        store
            .put_torrent(HASH.into(), rewritten.clone())
            .await
            .unwrap();
        assert_eq!(
            apply(&app, &admin(), &subject, Some(&target), &drawn, NOW, WAIT).await,
            Err(Refused::Changed)
        );
        assert_eq!(store.get_torrent(HASH.into()).await, Some(rewritten));
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
    }

    /// Rule 38: when the record changes after `apply` has planned and before it writes, the store
    /// refuses the write, and `apply` answers `Changed`, writes nothing, logs no correction and
    /// does not wake the scan.
    #[tokio::test]
    async fn apply_when_the_record_changes_before_the_write_is_changed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let store = store_with(skyfall_copy()).await;
        let rewritten = TorrentRecord {
            added_at: skyfall_copy().added_at + 1,
            ..skyfall_copy()
        };
        let (app, _tmdb) = {
            let (store, raw) = (store.clone(), serde_json::to_vec(&rewritten).unwrap());
            let asked = AtomicUsize::new(0);
            app_answering(&store.clone(), move |path| {
                // The second read of the film is `apply`'s own plan, which has read the record
                // already: the scan rewrites the record while it waits for TMDB.
                if path == "/movie/206647" && asked.fetch_add(1, Ordering::SeqCst) == 1 {
                    store.put_raw_row("torrents", HASH, &raw);
                }
                Some(tmdb_answer(path))
            })
            .await
        };
        let subject = file_subject(SKYFALL_FILE);
        let target = Target::Film(206647);
        let drawn = planned(&app, &subject, Some(&target))
            .await
            .unwrap()
            .fingerprint();
        let mut woken = app.scan_nudge.subscribe();
        woken.mark_unchanged();

        let (answer, logs) = crate::test_log::capture_async(
            tracing::Level::INFO,
            apply(&app, &admin(), &subject, Some(&target), &drawn, NOW, WAIT),
        )
        .await;

        assert_eq!(answer, Err(Refused::Changed));
        assert_eq!(store.get_torrent(HASH.into()).await, Some(rewritten));
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
        assert!(!logs.contains("corrected"), "{logs}");
        assert!(!woken.has_changed().unwrap());
    }

    /// Rule 40: a correction and its removal are logged at info with the user's name, the two
    /// titles and the first eight characters of the hash, and no path.
    #[tokio::test]
    async fn apply_logs_the_user_the_two_titles_and_the_hash() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        for (subject, target) in [
            (file_subject(SKYFALL_FILE), Some(Target::Film(206647))),
            (undo(SKYFALL_FILE), None),
        ] {
            let (_, logs) = crate::test_log::capture_async(
                tracing::Level::INFO,
                corrected(&app, &subject, target.as_ref()),
            )
            .await;
            for wanted in ["admin", "Skyfall", "Spectre", &HASH[..8]] {
                assert!(logs.contains(wanted), "{wanted} in {logs}");
            }
            assert!(!logs.contains(&HASH[..9]), "{logs}");
            assert!(!logs.contains(SKYFALL_FILE), "{logs}");
        }
    }

    /// Rule 8: the scan is woken, so the tree and Jellyfin follow at once.
    #[tokio::test]
    async fn apply_wakes_the_scan() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let mut woken = app.scan_nudge.subscribe();
        woken.mark_unchanged();
        corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await;
        assert!(woken.has_changed().unwrap());
    }

    /// Rule 19: once written, the copy is a copy of the title it now is, and the set test reads
    /// the record as it is.
    #[tokio::test]
    async fn a_corrected_copy_counts_as_a_copy_of_what_it_is() {
        use crate::vfs::MediaType;
        let store = store_with(added_directly(
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        // A set DMM could not split: Skyfall, and a feature beside it named after no film it holds.
        let the_other_film = "Spectre.2015.1080p.mkv";
        store
            .put_torrent(
                OTHER_HASH.into(),
                added_directly(
                    vec![skyfall()],
                    vec![
                        film_file("Skyfall.2012.mkv", 9 * GB, 37724),
                        beside(the_other_film, 8 * GB, MediaKind::Movie, 37724),
                    ],
                ),
            )
            .await
            .unwrap();
        let set = || async { store.get_torrent(OTHER_HASH.into()).await.unwrap() };
        assert!(crate::keeping::is_unsplit_set(&set().await));
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&Target::Film(206647)),
        )
        .await;
        let in_the_set = Subject::File {
            hash: OTHER_HASH.into(),
            path: the_other_film.into(),
        };
        corrected(&app, &in_the_set, Some(&Target::Film(206647))).await;

        let owned = crate::tasks::try_group_owned_by_tmdb(&store).await.unwrap();
        assert_eq!(
            owned[&(MediaType::Movie, 206647)].hashes,
            [OTHER_HASH, HASH],
            "in hash order"
        );
        assert_eq!(owned[&(MediaType::Movie, 37724)].hashes, [OTHER_HASH]);
        assert!(!crate::keeping::is_unsplit_set(&set().await));
    }
}
