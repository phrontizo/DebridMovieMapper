//! The placing of a torrent's video files, each on a film, on episodes of a show or on nothing, and
//! the file a fetch checks. The rule numbers are those of the design
//! `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use regex::Regex;

use crate::acquire::{
    count_feature_videos, named_target, requested_episode_file, FEATURE_MIN_BYTES,
};
use crate::corrections::{by_listed_path, Correction};
use crate::identification::{
    clean_name, identification_name, identify_name, identify_torrent, is_generic_title_given_year,
    is_show_guess, normalize_title, Identification,
};
use crate::numbering::{FileNumbering, Numbering, Numberings};
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::schema_v10::{film_placements, held_title_of, show_placements};
use crate::scraper::MediaKind;
use crate::store::AcquireRequest;
use crate::tmdb_client::{track_search_failures, TmdbClient};
use crate::torrents::{FileRecord, HeldTitle, Placed, Placement, TitleRef};
use crate::vfs::{self, MediaMetadata};

/// What placing a torrent's files gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placing {
    /// The torrent's files, each with its placement, and the titles they are placed on.
    Done(Placed),
    /// A TMDB search failed, so nothing is placed (rule 15).
    TmdbUnavailable,
    /// A correction of the release finds no listed file while a listed video file of its file's
    /// name has no size yet, as TorBox lists one until it knows it: the correction may name that
    /// file, so nothing is placed and no name is read (rules 3 and 6 of the re-match design).
    SizesUnknown,
}

/// Rules 9 to 16: the files of `info`, each placed on a film, on episodes of a show or on nothing,
/// with the titles they are placed on.
///
/// `corrections` are what people said the release's files are, under the re-match design
/// `docs/superpowers/specs/2026-12-13-re-match-design.md`. Each decides for the listed file it
/// names ([`by_listed_path`]) before anything else does (its rule 6): the file takes the
/// placement the correction stores, and its name, the fetch request and what `known` holds of it
/// are not read, but the quality `known` holds of it stays. A file no correction names is placed
/// as below (its rule 7). While a correction names no listed file and a video file of its file's
/// name is listed with no size, the result is [`Placing::SizesUnknown`] ([`waits_for_sizes`]).
///
/// `known` is what the torrent's record holds. A known file keeps its record whole while the list
/// names its path, whether or not the debrid service can serve it now, and it is dropped once the
/// list has files and does not name it (rule 16). `info` with no file at all, as a lapsed TorBox
/// entry lists, gives `known` back unchanged.
///
/// The other video files ([`vfs::emittable_video_files`]) are grouped by the title their names
/// point to (`named_groups`), and each group that holds one of them is identified once (rule 10).
/// A torrent that is one group is identified by [`identify_torrent`], exactly as today, and each
/// of several groups by [`identify_group`], unless it is a weak file too small to be a film, which
/// is placed on nothing. The groups are those of all the video files, and a corrected file then
/// leaves its group as a known one does, so a group whose files are all corrected or known asks
/// TMDB nothing. The group that holds the file a fetch for `fetched` checked ([`fetch_target`]) is
/// that title with no search (rule 13), and stays so when a correction names that file: its other
/// files are still placed under the request (ruling 7 of the re-match design).
///
/// The new files of a film are placed together: the largest is the copy and the others sit beside
/// the film (rule 11). The file a fetch checked is the copy of its film whatever its size, unless
/// a correction names it, and when the torrent holds a copy of the film already, a correction
/// places one, or a correction moved the checked file away, every new file of it sits beside the
/// film.
/// The files of a show are placed as `schema_v10::place_by_v9_reading` places them (rule 12), and
/// those of a group identified as nothing on nothing (rule 14). A search that fails makes the
/// whole result [`Placing::TmdbUnavailable`] (rule 15).
///
/// The result lists the files in the order the debrid service lists them, with every title one of
/// them is placed on or beside: a title a correction names as the correction stores it, a known
/// title as the record stores it (rule 8), a title a search found with no IMDB id or languages, and
/// the title of `fetched` with the request's. A new file has no quality, and the caller gives it
/// one.
///
/// `tmdb_down` is a circuit breaker the caller shares among its placings, as each failed search
/// spends the whole TMDB retry budget: a search that fails sets it, and while it is set the placing
/// gives [`Placing::TmdbUnavailable`] at the first group it would search, asking TMDB nothing. A
/// placing that searches nothing still runs: one whose files are all known, the group of the file
/// a fetch checked, and a weak file too small to be a film.
pub async fn place_torrent(
    info: &TorrentInfo,
    fetched: Option<&AcquireRequest>,
    known: &Placed,
    corrections: &[Correction],
    numberings: &Numberings,
    tmdb: &TmdbClient,
    tmdb_down: &AtomicBool,
) -> Placing {
    if info.files.is_empty() {
        return Placing::Done(known.clone());
    }
    let corrected = by_listed_path(corrections, info);
    if sizes_unknown(info, corrections, &corrected) {
        return Placing::SizesUnknown;
    }
    let listed: HashSet<&str> = info.files.iter().map(|f| f.path.as_str()).collect();
    let kept: HashMap<&str, &FileRecord> = known
        .files
        .iter()
        .filter(|f| listed.contains(f.path.as_str()) && !corrected.contains_key(&f.path))
        .map(|f| (f.path.as_str(), f))
        .collect();
    let groups = named_groups(info);
    let one_group = groups.len() == 1;
    let target = fetched.and_then(|req| {
        let checked = match req.kind {
            MediaKind::Series => match numberings.of(req.tmdb_id) {
                // The file the check took, read as the check read the release: without the
                // corrected files, which do not choose its numbering. None when that reading has
                // no file for the episode, whatever a reading with them would give.
                Some(numbering) => named_target(info, req, corrections, Some(numbering)),
                None => fetch_target(info, req, None),
            },
            MediaKind::Movie => fetch_target(info, req, None),
        };
        Some((req, index_of(info, checked?)?))
    });

    let mut identified = Vec::new();
    let mut searched = HashMap::new();
    for (group, search) in &groups {
        let unplaced: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&i| {
                let path = &info.files[i].path;
                !kept.contains_key(path.as_str()) && !corrected.contains_key(path)
            })
            .collect();
        if unplaced.is_empty() {
            continue;
        }
        let title = match target {
            Some((req, checked)) if group.contains(&checked) => Some(HeldTitle::from_request(req)),
            _ if one_group => {
                if tmdb_down.load(Ordering::Relaxed) {
                    return Placing::TmdbUnavailable;
                }
                let (metadata, failed) = track_search_failures(identify_torrent(info, tmdb)).await;
                if failed {
                    tmdb_down.store(true, Ordering::Relaxed);
                    return Placing::TmdbUnavailable;
                }
                held_title(&metadata, fetched)
            }
            _ => match identify_group(info, group, *search, &mut searched, tmdb, tmdb_down).await {
                Identification::Identified(metadata) => held_title(&metadata, fetched),
                Identification::NoMatch => None,
                Identification::Unavailable => return Placing::TmdbUnavailable,
            },
        };
        identified.push((title, unplaced));
    }
    // The file the fetch checked is the copy of its film (rule 13). Only new files are placed, so
    // a checked file the record holds keeps its placement, and one a correction names is what the
    // correction says.
    let (checked, corrected_away) = match target {
        Some((req, checked)) if corrected.contains_key(&info.files[checked].path) => {
            (None, (req.kind == MediaKind::Movie).then_some(req.tmdb_id))
        }
        target => (target.map(|(_, checked)| checked), None),
    };

    // A film a correction places is one the torrent holds, as a kept copy is. So is the film of a
    // fetch whose checked file a correction moved away: the other files of its group sit beside
    // it, as they would beside the checked file, and none is taken for the film in its place
    // (ruling 7 of the re-match design).
    let held_films: HashSet<u64> = kept
        .values()
        .map(|f| &f.placement)
        .chain(corrected.values().map(|c| &c.to))
        .filter_map(|placement| match placement {
            Placement::Film { tmdb_id } => Some(*tmdb_id),
            _ => None,
        })
        .chain(corrected_away)
        .collect();
    let shows = ShowsRead {
        numberings,
        fetched,
        kept: &kept,
    };
    let (found, mut placements) = place_identified(info, identified, &held_films, checked, &shows);
    let files: Vec<FileRecord> = info
        .files
        .iter()
        .enumerate()
        .filter_map(|(i, file)| {
            if let Some(correction) = corrected.get(&file.path) {
                // A quality belongs to the file, whatever title the file is placed on.
                let quality = known
                    .files
                    .iter()
                    .find(|f| f.path == file.path)
                    .and_then(|f| f.quality.clone());
                return Some(FileRecord {
                    path: file.path.clone(),
                    bytes: file.bytes,
                    placement: correction.to.clone(),
                    quality,
                    numbering: correction.numbering,
                });
            }
            match kept.get(file.path.as_str()) {
                Some(kept) => Some((*kept).clone()),
                None => placements
                    .remove(&i)
                    .map(|(placement, numbering)| FileRecord {
                        path: file.path.clone(),
                        bytes: file.bytes,
                        placement,
                        quality: None,
                        numbering,
                    }),
            }
        })
        .collect();
    // The titles the corrections name as they store them (rule 4 of the re-match design), then
    // those the record stores.
    let stored: Vec<HeldTitle> = info
        .files
        .iter()
        .filter_map(|f| corrected.get(&f.path)?.title.clone())
        .chain(known.titles.iter().cloned())
        .collect();
    let titles = titles_placed_on(&files, &stored, found);
    Placing::Done(Placed { titles, files })
}

/// Whether [`place_torrent`] would give [`Placing::SizesUnknown`] for `info` under the release's
/// `corrections`, so a caller can wait for the sizes without placing anything.
pub(crate) fn waits_for_sizes(info: &TorrentInfo, corrections: &[Correction]) -> bool {
    !info.files.is_empty() && sizes_unknown(info, corrections, &by_listed_path(corrections, info))
}

/// Whether a correction of the release that finds no file in `info` (`corrected` holds those that
/// found one) may name a video file listed with no size, as TorBox lists one until it knows its
/// size. A correction made under another debrid service's paths finds its file by name and size
/// (`corrections::by_listed_path`), so it may name such a file of its file's name, at a path
/// `torrents::closeness` accepts, once the size is known. A file of another name is placed by its
/// name at once.
fn sizes_unknown(
    info: &TorrentInfo,
    corrections: &[Correction],
    corrected: &HashMap<String, &Correction>,
) -> bool {
    corrections
        .iter()
        .filter(|c| !corrected.values().any(|found| std::ptr::eq(*found, *c)))
        .any(|c| {
            info.files.iter().any(|f| {
                f.bytes == 0
                    && vfs::is_video_file(&f.path)
                    && !corrected.contains_key(&f.path)
                    && crate::torrents::closeness(&f.path, &c.path).is_some()
            })
        })
}

/// The indexes in `info.files` of the video files [`vfs::emittable_video_files`] lists, grouped by
/// the title their names point to, in the order of each group's first file (rule 10 and ruling
/// 17). A torrent is split only when its names tell two titles apart for certain. The files whose
/// names are not weak ([`FileName`]) and give something to search are grouped by key. When they
/// make one group or none, the whole torrent is one group. When they make two or more, each other
/// file is a group of its own. An extra of an episode the torrent holds in another file
/// ([`vfs::coded_extras`]) tells no title apart: it is in the group its own name gives, when a file
/// that is no such extra gives that one too, and else in the group of that other file.
pub(crate) fn name_groups(info: &TorrentInfo) -> Vec<Vec<usize>> {
    named_groups(info)
        .into_iter()
        .map(|(group, _)| group)
        .collect()
}

/// A title, normalised, and its year: what files are grouped by.
type TitleKey = (String, Option<String>);

/// How one of a torrent's several groups is searched (ruling 17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Search {
    /// By its key's name: files whose names tell titles apart. A torrent of one group is not
    /// searched this way, but by `identify_torrent`.
    Key,
    /// By the one file's own name: a weak file of feature length ([`FEATURE_MIN_BYTES`]).
    OwnName,
    /// Not at all: a weak file smaller than a feature, placed on nothing.
    NotSearched,
}

/// The groups of the video files by the title their names point to, in the order of each group's
/// first file (rule 10 and ruling 17), each with how it is searched.
fn named_groups(info: &TorrentInfo) -> Vec<(Vec<usize>, Search)> {
    let torrent_name = torrent_name(info);
    let names: Vec<(usize, FileName)> = emittable_indexes(info)
        .into_iter()
        .map(|i| (i, FileName::read(&info.files[i].path, torrent_name)))
        .collect();
    let path = |i: usize| info.files[i].path.as_str();
    let paths: Vec<&str> = names.iter().map(|&(i, _)| path(i)).collect();
    let of_an_episode = vfs::coded_extras(&paths);
    let (extras, names): (Vec<_>, Vec<_>) =
        (names.into_iter()).partition(|&(i, _)| of_an_episode.contains_key(path(i)));
    let mut groups: Vec<(Vec<usize>, Search)> = Vec::new();
    let mut by_key: HashMap<TitleKey, usize> = HashMap::new();
    for (i, name) in &names {
        // A name that gives nothing to search tells no title apart.
        let Some(title) = name.title.as_ref().filter(|_| !name.weak) else {
            continue;
        };
        match by_key.entry(title.key()) {
            Entry::Occupied(group) => groups[*group.get()].0.push(*i),
            Entry::Vacant(slot) => {
                slot.insert(groups.len());
                groups.push((vec![*i], Search::Key));
            }
        }
    }
    if groups.len() <= 1 {
        let mut all: Vec<usize> = names.into_iter().chain(extras).map(|(i, _)| i).collect();
        all.sort_unstable();
        return if all.is_empty() {
            Vec::new()
        } else {
            vec![(all, Search::Key)]
        };
    }
    for (i, name) in names {
        if name.weak || name.title.is_none() {
            let search = if info.files[i].bytes >= FEATURE_MIN_BYTES {
                Search::OwnName
            } else {
                Search::NotSearched
            };
            groups.push((vec![i], search));
        }
    }
    for (i, name) in extras {
        let named = (name.title.as_ref().filter(|_| !name.weak))
            .and_then(|title| by_key.get(&title.key()).copied());
        let of = of_an_episode[path(i)];
        let group = named.or_else(|| {
            let holds_it = |(group, _): &(Vec<usize>, Search)| group.iter().any(|&j| path(j) == of);
            groups.iter().position(holds_it)
        });
        if let Some(group) = group {
            groups[group].0.push(i);
            groups[group].0.sort_unstable();
        }
    }
    groups.sort_by_key(|(group, _)| group[0]);
    groups
}

/// The file of `info` a fetch for `req` checks (rule 34). For a show, the file of the requested
/// episode ([`requested_episode_file`]). For a film, the largest video while the torrent holds at
/// most one video of feature length ([`count_feature_videos`]), whatever its name. In a torrent of
/// several, the feature-length video whose name gives the request's title, and its year when both
/// give one; the largest of several such, and none when no name gives the title.
pub(crate) fn fetch_target<'a>(
    info: &'a TorrentInfo,
    req: &AcquireRequest,
    numbering: Option<&Numbering>,
) -> Option<&'a TorrentFile> {
    if req.kind == MediaKind::Series {
        let (_, _, path) = requested_episode_file(info, req, numbering)?;
        return info
            .files
            .iter()
            .find(|f| f.selected == 1 && f.path == path);
    }
    let videos = info.files.iter().filter(|f| vfs::is_video_file(&f.path));
    if count_feature_videos(info) <= 1 {
        return videos.max_by_key(|f| f.bytes);
    }
    let title = normalize_title(&req.metadata.title);
    let torrent_name = torrent_name(info);
    videos
        .filter(|f| f.bytes >= FEATURE_MIN_BYTES)
        .filter(|f| {
            whole_name(identification_name(&f.path, torrent_name)).is_some_and(|name| {
                let (name, year) = name.key();
                name == title
                    && match (year, &req.metadata.year) {
                        (Some(year), Some(wanted)) => year == *wanted,
                        _ => true,
                    }
            })
        })
        .max_by_key(|f| f.bytes)
}

/// An episode code that runs on into more numbering: a second episode (`S01E02E03`, `E01E02`) or
/// a version (`S01E04v2`, `1x05v2`, `E01v2`, `Ep01v2`). [`clean_name`] ends a title at a code only
/// where a word ends with it, so it leaves such a code in the title. A bare `E` or `Ep` code counts
/// here only when something runs on from it, so a title such as `E3` is no code.
static RUN_ON_EPISODE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:s\d{1,3}e\d{1,4}|\d{1,2}x\d{2,3}|e\d{1,4}(?:e\d{1,4}|v\d{1,2})|ep\s?\d{1,4}v\d{1,2})",
    )
    .unwrap()
});

/// A title and year that the names of files point to, and that a group of them is searched by.
#[derive(Debug, Clone)]
struct SharedName {
    title: String,
    year: Option<String>,
}

impl SharedName {
    /// A cleaned `title` with `year`, its trailing separators trimmed. `None` for a title
    /// [`identify_name`] searches nothing for: empty, or a generic word or number.
    fn new(title: &str, year: Option<String>) -> Option<SharedName> {
        let title = title
            .trim_end_matches(|c: char| !c.is_alphanumeric() && c != ')' && c != ']')
            .trim();
        (!normalize_title(title).is_empty() && !is_generic_title_given_year(title, &year)).then(
            || SharedName {
                title: title.to_string(),
                year,
            },
        )
    }

    fn key(&self) -> TitleKey {
        (normalize_title(&self.title), self.year.clone())
    }

    /// The name a search is given, which [`clean_name`] reads back as this title and year.
    fn search_name(&self) -> String {
        match &self.year {
            Some(year) => format!("{} ({year})", self.title),
            None => self.title.clone(),
        }
    }
}

/// What the name of one video file points to (ruling 17), read from its [`identification_name`].
struct FileName {
    /// Its key: the title [`whole_name`] reads and the name's year. In a name with an episode code,
    /// only a year before the code counts (`Doctor Who (2005) S01E01` is dated by 2005, `Show -
    /// S01E05 - 1984` has no year). `None` for a name that gives nothing to search.
    title: Option<SharedName>,
    /// The name gives neither a year nor an episode code ([`vfs::episode_code_span`], the forms
    /// [`vfs::parse_se_all`] reads), so it cannot tell titles apart for certain. A year inside a
    /// title counts as a year (`1917`, `21 1969` read as `21` of 1969).
    weak: bool,
}

impl FileName {
    fn read(path: &str, torrent_name: &str) -> FileName {
        let name = identification_name(path, torrent_name);
        let code = vfs::episode_code_span(name);
        let year = match code {
            Some((start, _)) => clean_name(&name[..start]).1,
            None => clean_name(name).1,
        };
        FileName {
            title: whole_name(name).and_then(|title| SharedName::new(&title.title, year.clone())),
            weak: code.is_none() && year.is_none(),
        }
    }
}

/// Whether the name of the file at `path` shows it to be the film `title` of `year` (ruling 23):
/// the key placing reads from it ([`FileName`]) is the film's own title, normalised as a key is,
/// with the film's year. A name with no year never does, and nor does any name when `year` is
/// `None`. A record does not keep its torrent's name, so a path none of whose parts names a title
/// is read by its file name, where placing would read the torrent's name. Such a name that opens
/// with numbering reads as a film's own title only for a film called by a bare number or part,
/// and one that opens with a release tag reads as the title after the tag, so it shows the film
/// only when it is that film. `keeping::is_unsplit_set` asks it of a file beside a film.
pub(crate) fn names_the_film(path: &str, title: &str, year: Option<&str>) -> bool {
    let Some(year) = year else {
        return false;
    };
    FileName::read(path, "")
        .title
        .is_some_and(|name| name.key() == (normalize_title(title), Some(year.to_string())))
}

/// The title and year [`clean_name`] reads from `name`, cut before an episode code it leaves in
/// ([`RUN_ON_EPISODE_CODE_RE`]), so a double episode points to its pack's title. `None` for a name
/// [`identify_name`] searches nothing for.
fn whole_name(name: &str) -> Option<SharedName> {
    let (title, year) = clean_name(name);
    let title = match RUN_ON_EPISODE_CODE_RE.find(&title) {
        Some(code) if !normalize_title(&title[..code.start()]).is_empty() => &title[..code.start()],
        _ => title.as_str(),
    };
    SharedName::new(title, year)
}

/// Rule 10 for one of a torrent's several groups, with the group's own files for the show guess.
/// A group whose names tell titles apart is searched by its key's name, read from its largest file
/// ([`SharedName::search_name`]); a weak file of feature length by its own name, its
/// [`identification_name`] (ruling 17); a smaller weak file not at all. On no match only the
/// largest file's bare name is tried: the torrent's name would place the group on whatever the
/// whole torrent is called. `searched` keeps what each name gave, by what [`clean_name`] reads
/// from it and the show guess, so the torrent's groups search one name once. A name it would
/// search while `tmdb_down` is set gives [`Identification::Unavailable`] unasked, and a search
/// that fails sets it ([`place_torrent`]).
async fn identify_group(
    info: &TorrentInfo,
    group: &[usize],
    search: Search,
    searched: &mut HashMap<(TitleKey, bool), Identification>,
    tmdb: &TmdbClient,
    tmdb_down: &AtomicBool,
) -> Identification {
    let group_files: Vec<TorrentFile> = group.iter().map(|&i| info.files[i].clone()).collect();
    let Some(largest) = group_files.iter().max_by_key(|f| f.bytes) else {
        return Identification::NoMatch;
    };
    let torrent_name = torrent_name(info);
    let first = match search {
        Search::Key => FileName::read(&largest.path, torrent_name)
            .title
            .map(|key| key.search_name()),
        Search::OwnName => Some(identification_name(&largest.path, torrent_name).to_string()),
        Search::NotSearched => return Identification::NoMatch,
    };
    let bare = largest.path.rsplit('/').next().unwrap_or(&largest.path);
    let show_guess = is_show_guess(&group_files);
    for name in first.into_iter().chain(std::iter::once(bare.to_string())) {
        let (title, year) = clean_name(&name);
        let read = ((normalize_title(&title), year), show_guess);
        let found = match searched.get(&read) {
            Some(found) => found.clone(),
            None => {
                if tmdb_down.load(Ordering::Relaxed) {
                    return Identification::Unavailable;
                }
                let found = identify_name(&name, &group_files, tmdb).await;
                if matches!(found, Identification::Unavailable) {
                    tmdb_down.store(true, Ordering::Relaxed);
                }
                searched.insert(read, found.clone());
                found
            }
        };
        if !matches!(found, Identification::NoMatch) {
            return found;
        }
    }
    Identification::NoMatch
}

/// The title `metadata` names ([`held_title_of`]), or `None` when it has no TMDB id. The title
/// `fetched` names takes the request's IMDB id and languages.
fn held_title(metadata: &MediaMetadata, fetched: Option<&AcquireRequest>) -> Option<HeldTitle> {
    let title = held_title_of(metadata)?;
    match fetched.filter(|req| req.kind == title.kind && req.tmdb_id == title.tmdb_id) {
        Some(req) => Some(HeldTitle::from_request(req)),
        None => Some(title),
    }
}

/// The placement of each new file of the `identified` groups, by its index in `info.files`, with
/// the titles they are placed on in the order of the groups. The files of every group identified
/// as one title are placed together, and those of a group identified as nothing on nothing. A
/// film in `held_films` keeps the copy the torrent holds of it (rule 16), or takes no new one, so
/// its new files sit beside it; otherwise the `checked` file, the one a fetch checked, is its
/// film's copy (rule 13).
fn place_identified(
    info: &TorrentInfo,
    identified: Vec<(Option<HeldTitle>, Vec<usize>)>,
    held_films: &HashSet<u64>,
    checked: Option<usize>,
    shows: &ShowsRead<'_>,
) -> (Vec<HeldTitle>, HashMap<usize, (Placement, FileNumbering)>) {
    let mut placements = HashMap::new();
    let mut titles: Vec<(HeldTitle, Vec<usize>)> = Vec::new();
    for (title, files) in identified {
        let Some(title) = title else {
            placements.extend(files.into_iter().map(|i| {
                (
                    i,
                    (Placement::Nothing { beside: None }, FileNumbering::AsNamed),
                )
            }));
            continue;
        };
        match titles
            .iter_mut()
            .find(|(t, _)| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
        {
            Some((_, of_title)) => of_title.extend(files),
            None => titles.push((title, files)),
        }
    }
    for (title, files) in &mut titles {
        // In the order the debrid service lists them, so that of equally large files the last
        // listed is the copy, as `film_placements` takes it.
        files.sort_unstable();
        let videos: Vec<&TorrentFile> = files.iter().map(|&i| &info.files[i]).collect();
        let beside_the_film = Placement::Nothing {
            beside: Some(TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: title.tmdb_id,
            }),
        };
        let placed = match title.kind {
            // The copy the torrent holds stays its copy (rule 16).
            MediaKind::Movie if held_films.contains(&title.tmdb_id) => {
                vec![beside_the_film; files.len()]
            }
            // The file the fetch checked is the copy (rule 13).
            MediaKind::Movie if checked.is_some_and(|c| files.contains(&c)) => files
                .iter()
                .map(|&i| {
                    if Some(i) == checked {
                        Placement::Film {
                            tmdb_id: title.tmdb_id,
                        }
                    } else {
                        beside_the_film.clone()
                    }
                })
                .collect(),
            MediaKind::Movie => film_placements(&videos, title.tmdb_id),
            MediaKind::Series => {
                placements.extend(shows.place(info, title.tmdb_id, files));
                continue;
            }
        };
        let as_named = placed.into_iter().map(|p| (p, FileNumbering::AsNamed));
        placements.extend(files.iter().copied().zip(as_named));
    }
    (titles.into_iter().map(|(t, _)| t).collect(), placements)
}

/// What a show's new files are read with ([`ShowsRead::place`]): the shows' translations, the
/// request the torrent was fetched for and the files the record keeps, which no correction names.
struct ShowsRead<'a> {
    numberings: &'a Numberings,
    fetched: Option<&'a AcquireRequest>,
    kept: &'a HashMap<&'a str, &'a FileRecord>,
}

impl ShowsRead<'_> {
    /// The placement of each of `files`, new files of `info` identified as the show `tmdb_id`, by
    /// its index in `info.files`. They are read in one numbering with the files the record keeps on
    /// or beside the show, since the release's files choose it together, under the show's
    /// translation and for the episode the torrent was fetched for when it names this show
    /// ([`show_placements`]). Only `files` take what the reading gives: a kept file keeps its
    /// placement.
    fn place(
        &self,
        info: &TorrentInfo,
        tmdb_id: u64,
        files: &[usize],
    ) -> Vec<(usize, (Placement, FileNumbering))> {
        let show = TitleRef {
            kind: MediaKind::Series,
            tmdb_id,
        };
        let of_the_show = |placement: &Placement| match placement {
            Placement::Episodes { tmdb_id: id, .. } => *id == tmdb_id,
            Placement::Nothing { beside } => *beside == Some(show),
            Placement::Film { .. } => false,
        };
        let read: Vec<usize> = (0..info.files.len())
            .filter(|i| {
                files.contains(i)
                    || self
                        .kept
                        .get(info.files[*i].path.as_str())
                        .is_some_and(|kept| of_the_show(&kept.placement))
            })
            .collect();
        let videos: Vec<&TorrentFile> = read.iter().map(|&i| &info.files[i]).collect();
        let searched = self
            .fetched
            .filter(|req| req.kind == MediaKind::Series && req.tmdb_id == tmdb_id)
            .and_then(crate::acquire::searched_episode);
        let numbering = self.numberings.of(tmdb_id);
        read.into_iter()
            .zip(show_placements(info, &videos, tmdb_id, numbering, searched))
            .filter(|(i, _)| files.contains(i))
            .collect()
    }
}

/// The titles `files` are placed on or beside: those of `stored` as a correction or the record
/// stores them (rule 8), then those of `found` that `stored` lacks, each once, in their order.
/// A correction rewrites a record's titles with it too (`correcting`), so the record it writes and
/// the record this placing gives from the same corrections hold the same titles.
pub(crate) fn titles_placed_on(
    files: &[FileRecord],
    stored: &[HeldTitle],
    found: Vec<HeldTitle>,
) -> Vec<HeldTitle> {
    let placed_on: Vec<TitleRef> = files
        .iter()
        .filter_map(|f| match &f.placement {
            Placement::Film { tmdb_id } => Some(TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: *tmdb_id,
            }),
            Placement::Episodes { tmdb_id, .. } => Some(TitleRef {
                kind: MediaKind::Series,
                tmdb_id: *tmdb_id,
            }),
            Placement::Nothing { beside } => *beside,
        })
        .collect();
    let same = |a: &HeldTitle, b: &HeldTitle| a.kind == b.kind && a.tmdb_id == b.tmdb_id;
    let is_placed_on = |t: &HeldTitle| {
        placed_on.contains(&TitleRef {
            kind: t.kind,
            tmdb_id: t.tmdb_id,
        })
    };
    let mut titles: Vec<HeldTitle> = Vec::new();
    for title in stored.iter().cloned().chain(found) {
        if is_placed_on(&title) && !titles.iter().any(|t| same(t, &title)) {
            titles.push(title);
        }
    }
    titles
}

/// The indexes in `info.files` of the video files [`vfs::emittable_video_files`] lists, in order.
fn emittable_indexes(info: &TorrentInfo) -> Vec<usize> {
    let mut emittable = vfs::emittable_video_files(info).into_iter().peekable();
    info.files
        .iter()
        .enumerate()
        .filter(|(_, f)| emittable.next_if(|e| std::ptr::eq(*e, *f)).is_some())
        .map(|(i, _)| i)
        .collect()
}

/// The index of `file`, a file of `info`, in `info.files`.
fn index_of(info: &TorrentInfo, file: &TorrentFile) -> Option<usize> {
    info.files.iter().position(|f| std::ptr::eq(f, file))
}

/// The torrent's name as identification reads it: its `filename`, else its `original_filename`.
fn torrent_name(info: &TorrentInfo) -> &str {
    if info.filename.is_empty() {
        &info.original_filename
    } else {
        &info.filename
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::QualitySummary;
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::vfs::MediaType;
    // A title as a record stores it, with the IMDB id and languages a search does not give.
    use crate::torrents::fixtures::{
        beside, episode_file, film as stored_film, film_file, show as stored_show, unplaced,
    };

    const GB: u64 = 1_000_000_000;

    /// A title TMDB knows: the search (`movie` or `tv`) and the query that find it, its TMDB id,
    /// its title and its release date.
    type Answer = (&'static str, &'static str, u64, &'static str, &'static str);

    const SKYFALL: Answer = ("movie", "Skyfall", 37724, "Skyfall", "2012-10-25");
    const QUANTUM: Answer = (
        "movie",
        "Quantum of Solace",
        10764,
        "Quantum of Solace",
        "2008-10-30",
    );
    const CASINO_ROYALE: Answer = (
        "movie",
        "Casino Royale",
        36557,
        "Casino Royale",
        "2006-11-14",
    );
    const SPECTRE: Answer = ("movie", "Spectre", 206647, "Spectre", "2015-10-26");
    const INCEPTION: Answer = ("movie", "Inception", 27205, "Inception", "2010-07-15");
    const SOME_SHOW: Answer = ("tv", "Some Show", 11, "Some Show", "2019-04-06");
    const OTHER_SHOW: Answer = ("tv", "Other Show", 33, "Other Show", "2015-01-01");

    /// A TMDB on loopback, which records the searches it is sent. A search for the query of one of
    /// `answers` finds that title, a search for one of `failing` fails with a 404, as one does for
    /// a rejected key, and any other search finds nothing.
    async fn tmdb(answers: &[Answer], failing: &[&str]) -> (Loopback, TmdbClient) {
        let answers = answers.to_vec();
        let failing: Vec<String> = failing.iter().map(|q| q.to_string()).collect();
        let server = serve_fn(move |request| {
            let Some((kind, query)) = search_of(request) else {
                return Reply::json(404, "{}");
            };
            if failing.contains(&query) {
                return Reply::json(404, r#"{"status_code":34}"#);
            }
            let results: Vec<String> = answers
                .iter()
                .filter(|(k, q, ..)| *k == kind && *q == query)
                .map(|(_, _, id, title, date)| {
                    format!(
                        r#"{{"id":{id},"title":"{title}","release_date":"{date}","popularity":30.0,"vote_count":900,"vote_average":8.0}}"#
                    )
                })
                .collect();
            Reply::json(200, format!(r#"{{"results":[{}]}}"#, results.join(",")))
        })
        .await;
        let client = TmdbClient::with_base_url("k".into(), server.base.clone()).unwrap();
        (server, client)
    }

    /// The kind (`movie` or `tv`) and the query of a search request.
    fn search_of(request: &str) -> Option<(String, String)> {
        let target = request.lines().next()?.split_whitespace().nth(1)?;
        let (path, params) = target.split_once('?')?;
        let kind = path.strip_prefix("/search/")?.to_string();
        let query = form_urlencoded::parse(params.as_bytes())
            .find(|(key, _)| key == "query")?
            .1
            .into_owned();
        Some((kind, query))
    }

    /// The query of each search the server was sent, in the order they arrived.
    fn searches(server: &Loopback) -> Vec<String> {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|request| search_of(request))
            .map(|(_, query)| query)
            .collect()
    }

    /// A torrent named `name` as the debrid service lists it: every file selected, and no
    /// Real-Debrid links, as TorBox lists one.
    fn torrent(name: &str, files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            id: "T1".to_string(),
            filename: name.to_string(),
            original_filename: name.to_string(),
            hash: "0123456789abcdef0123456789abcdef01234567".to_string(),
            status: "downloaded".to_string(),
            files: (1u32..)
                .zip(files)
                .map(|(id, (path, bytes))| TorrentFile {
                    id,
                    path: path.to_string(),
                    bytes: *bytes,
                    selected: 1,
                })
                .collect(),
            ..TorrentInfo::default()
        }
    }

    /// What a torrent whose files have not been placed yet holds.
    fn nothing_placed() -> Placed {
        Placed {
            titles: Vec::new(),
            files: Vec::new(),
        }
    }

    /// The files of `info` placed with nothing placed before and nothing fetched.
    async fn placed(info: &TorrentInfo, tmdb: &TmdbClient) -> Placed {
        match place_torrent(
            info,
            None,
            &nothing_placed(),
            &[],
            &Numberings::default(),
            tmdb,
            &AtomicBool::new(false),
        )
        .await
        {
            Placing::Done(placed) => placed,
            Placing::TmdbUnavailable => panic!("{}: a TMDB search failed", info.filename),
            Placing::SizesUnknown => panic!("{}: no correction was given", info.filename),
        }
    }

    /// A title as a TMDB search finds it: with no IMDB id or languages.
    fn found(kind: MediaKind, tmdb_id: u64, title: &str, year: &str) -> HeldTitle {
        HeldTitle {
            kind,
            tmdb_id,
            title: title.to_string(),
            year: Some(year.to_string()),
            imdb_id: String::new(),
            original_language: None,
            spoken_languages: None,
        }
    }

    fn skyfall() -> HeldTitle {
        found(MediaKind::Movie, 37724, "Skyfall", "2012")
    }

    fn some_show() -> HeldTitle {
        found(MediaKind::Series, 11, "Some Show", "2019")
    }

    /// A request DMM fetched a torrent for, with its IMDB id and languages.
    fn request(
        kind: MediaKind,
        tmdb_id: u64,
        title: &str,
        year: &str,
        episode: Option<(u32, u32)>,
    ) -> AcquireRequest {
        AcquireRequest {
            imdb_id: format!("tt{tmdb_id:07}"),
            tmdb_id,
            kind,
            season: episode.map(|(s, _)| s),
            episode: episode.map(|(_, e)| e),
            original_language: Some("en".to_string()),
            spoken_languages: Some(vec!["en".to_string()]),
            metadata: MediaMetadata {
                title: title.to_string(),
                year: Some(year.to_string()),
                media_type: match kind {
                    MediaKind::Movie => MediaType::Movie,
                    MediaKind::Series => MediaType::Show,
                },
                external_id: Some(format!("tmdb:{tmdb_id}")),
            },
        }
    }

    fn quality() -> QualitySummary {
        QualitySummary {
            cached: true,
            source_tier: 6000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        }
    }

    const PACK_E01: &str = "Some.Show.S01.1080p/Some.Show.S01E01.1080p.mkv";
    const PACK_E02: &str = "Some.Show.S01.1080p/Some.Show.S01E02.1080p.mkv";
    const PACK_E03: &str = "Some.Show.S01.1080p/Some.Show.S01E03.1080p.mkv";

    #[tokio::test]
    async fn a_season_pack_is_one_group_and_one_search() {
        let (server, tmdb) = tmdb(&[SOME_SHOW], &[]).await;
        // A second release of one episode and a double episode, whose codes `clean_name` leaves in
        // the title, are of the same group.
        let code = |e: u32| match e {
            12 => "S01E12v2".to_string(),
            24 => "S01E24E25".to_string(),
            e => format!("S01E{e:02}"),
        };
        let paths: Vec<String> = (1..=24)
            .map(|e| {
                format!(
                    "Some.Show.S01.1080p.WEB/Some.Show.{}.1080p.WEB.mkv",
                    code(e)
                )
            })
            .collect();
        // The pilot is the largest file, whose name `identify_torrent` searches first.
        let size = |e: u32| if e == 1 { 1_300_000_000 } else { 1_200_000_000 };
        let files: Vec<(&str, u64)> = paths
            .iter()
            .zip(1..)
            .map(|(path, e)| (path.as_str(), size(e)))
            .collect();
        let info = torrent("Some.Show.S01.1080p.WEB", &files);

        assert_eq!(name_groups(&info), vec![(0..24).collect::<Vec<usize>>()]);
        let placed = placed(&info, &tmdb).await;
        assert_eq!(placed.titles, vec![some_show()]);
        let expected: Vec<FileRecord> = paths
            .iter()
            .zip(1..)
            .map(|(path, e)| {
                let episodes: &[(u32, u32)] = if e == 24 {
                    &[(1, 24), (1, 25)]
                } else {
                    &[(1, e)]
                };
                episode_file(path, size(e), 11, episodes)
            })
            .collect();
        assert_eq!(placed.files, expected);
        // One TMDB search, of one name: the joined search for a show and a film.
        assert_eq!(searches(&server), vec!["Some Show", "Some Show"]);
    }

    /// Whether every file of `placed` is placed on an episode of the show `tmdb_id` or beside it.
    fn all_on_show(placed: &Placed, tmdb_id: u64) -> bool {
        let the_show = TitleRef {
            kind: MediaKind::Series,
            tmdb_id,
        };
        placed.files.iter().all(|f| match &f.placement {
            Placement::Episodes { tmdb_id: id, .. } => *id == tmdb_id,
            Placement::Nothing { beside } => *beside == Some(the_show),
            Placement::Film { .. } => false,
        })
    }

    /// Asserts that `info` is one group, placed on the title `identify_torrent` gives for it after
    /// the very searches `identify_torrent` makes, with TMDB knowing `answers`: the torrent is
    /// identified once, as today, and not file by file. Gives what was placed.
    async fn assert_read_as_today(info: &TorrentInfo, answers: &[Answer]) -> Placed {
        assert_eq!(name_groups(info).len(), 1, "{}", info.filename);
        let (today_server, today_tmdb) = tmdb(answers, &[]).await;
        let today = identify_torrent(info, &today_tmdb).await;
        let (server, tmdb) = tmdb(answers, &[]).await;
        let placed = placed(info, &tmdb).await;
        assert_eq!(
            placed.titles.first().map(|t| format!("tmdb:{}", t.tmdb_id)),
            today.external_id,
            "{}",
            info.filename
        );
        if let Some(title) = placed.titles.first() {
            assert_eq!(title.metadata().media_type, today.media_type);
        }
        // The two searches of one name are joined, so they arrive in either order.
        let (mut searched, mut searched_today) = (searches(&server), searches(&today_server));
        searched.sort();
        searched_today.sort();
        assert_eq!(searched, searched_today, "{}", info.filename);
        placed
    }

    /// The files of a pack whose names give no year and no episode code, placed on the show the
    /// torrent's name finds, read as one group (ruling 17).
    async fn assert_one_group_read_as_today(info: &TorrentInfo) {
        let videos = vfs::emittable_video_files(info).len();
        assert!(videos > 1, "{}", info.filename);
        let placed = assert_read_as_today(info, &[SOME_SHOW]).await;
        assert_eq!(placed.titles, vec![some_show()], "{}", info.filename);
        assert_eq!(placed.files.len(), videos, "{}", info.filename);
        assert!(all_on_show(&placed, 11), "{}: {placed:?}", info.filename);
    }

    /// Ruling 17, for an anime batch numbered with no episode code, a recap numbered `12.5`
    /// included.
    #[tokio::test]
    async fn a_pack_numbered_without_codes_is_one_group_read_as_today() {
        let mut paths: Vec<String> = (1..=24)
            .map(|e| format!("[Group] Some Show [1080p]/[Group] Some Show {e:02} [1080p].mkv"))
            .collect();
        paths.push("[Group] Some Show [1080p]/[Group] Some Show 12.5 [1080p].mkv".to_string());
        let files: Vec<(&str, u64)> = paths.iter().map(|p| (p.as_str(), 400_000_000)).collect();
        assert_one_group_read_as_today(&torrent("[Group] Some Show [1080p]", &files)).await;
    }

    /// Ruling 17, for a season and an episode run together as one number (`Some.Show.101`).
    #[tokio::test]
    async fn a_pack_numbered_like_101_is_one_group_read_as_today() {
        let paths: Vec<String> = (1..=12)
            .map(|e| format!("Some.Show.S01.720p.HDTV/Some.Show.1{e:02}.720p.HDTV.x264.mkv"))
            .collect();
        let files: Vec<(&str, u64)> = paths.iter().map(|p| (p.as_str(), 700_000_000)).collect();
        assert_one_group_read_as_today(&torrent("Some.Show.S01.720p.HDTV", &files)).await;
    }

    /// Ruling 17, for a number that leads an episode's title, as iTunes names episodes.
    #[tokio::test]
    async fn a_pack_of_numbered_episode_titles_is_one_group_read_as_today() {
        let info = torrent(
            "Some Show",
            &[
                ("Some Show/Season 1/01 Pilot.m4v", 900_000_000),
                ("Some Show/Season 1/02 Cat's in the Bag.m4v", 800_000_000),
                (
                    "Some Show/Season 1/03 And the Bag's in the River.m4v",
                    800_000_000,
                ),
                ("Some Show/Season 2/01 Seven Thirty-Seven.m4v", 850_000_000),
            ],
        );
        assert_one_group_read_as_today(&info).await;
    }

    /// Ruling 17, for a number followed by an episode's title (`Some Show 01 - Pilot.mkv`): no
    /// name gives a year or an episode code, so the torrent is one group.
    #[test]
    fn a_pack_numbered_before_its_episode_titles_is_one_group() {
        let info = torrent(
            "Some Show",
            &[
                ("Some Show/Some Show 01 - Pilot.mkv", 900_000_000),
                ("Some Show/Some Show 02 - Cat's in the Bag.mkv", 800_000_000),
                ("Some Show/Some Show 03 - Gray Matter.mkv", 800_000_000),
            ],
        );
        assert_eq!(name_groups(&info), vec![vec![0, 1, 2]]);
    }

    /// Ruling 17: an episode code that `clean_name` leaves in a name, as it leaves a code that
    /// runs on into a version or a second episode, is cut from the key, so such a file stays in its
    /// pack's group. A bare `E` code counts in a name that gives a year.
    #[test]
    fn run_on_episode_codes_are_one_group() {
        let coded = torrent(
            "Some.Show.S01",
            &[
                ("Some.Show.S01/Some.Show.S01E01.720p.mkv", 900_000_000),
                ("Some.Show.S01/Some.Show.S01E02E03.720p.mkv", 1_800_000_000),
                ("Some.Show.S01/Some.Show.S01E04v2.720p.mkv", 900_000_000),
                ("Some.Show.S01/Some.Show.1x05v2.720p.mkv", 900_000_000),
                ("Mixed/Skyfall.2012.1080p.mkv", 9 * GB),
            ],
        );
        assert_eq!(name_groups(&coded), vec![vec![0, 1, 2, 3], vec![4]]);
        let dated = torrent(
            "Some.Show.2019",
            &[
                ("Some.Show.2019/Some.Show.E01v2.2019.mkv", 900_000_000),
                ("Some.Show.2019/Some.Show.E02E03.2019.mkv", 1_800_000_000),
                ("Some.Show.2019/Some.Show.Ep04v2.2019.mkv", 900_000_000),
                ("Some.Show.2019/Some.Show.E05.2019.mkv", 900_000_000),
                ("Mixed/Skyfall.2012.1080p.mkv", 9 * GB),
            ],
        );
        assert_eq!(name_groups(&dated), vec![vec![0, 1, 2, 3], vec![4]]);
    }

    /// Ruling 17: one dated name makes one key, so a torrent of an undated film and a smaller dated
    /// one is one group, read as the film the larger file names with the dated file beside it.
    /// Ruling 23 rests on this.
    #[test]
    fn one_dated_name_beside_an_undated_film_is_one_group() {
        let info = torrent(
            "Toy.Story",
            &[
                ("Toy.Story/Toy.Story.3.mkv", 9 * GB),
                ("Toy.Story/Toy.Story.2.1999.mkv", 8 * GB),
            ],
        );
        assert_eq!(name_groups(&info), vec![vec![0, 1]]);
    }

    /// Ruling 23: a file's name shows it to be the film only when placing reads from it the film's
    /// own title, cleaned as a key is on both sides, and the film's year. Another title, another
    /// year, no year at all, or a sequel's title against its predecessor's, does not; nor does any
    /// name for a film whose year is not known.
    #[test]
    fn a_name_shows_the_film_only_with_its_own_title_and_year() {
        assert!(names_the_film(
            "Skyfall/Skyfall.2012.Alternate.Cut.mkv",
            "Skyfall",
            Some("2012")
        ));
        assert!(names_the_film(
            "Mission.Impossible.Fallout.2018.1080p.BluRay.mkv",
            "Mission: Impossible - Fallout",
            Some("2018")
        ));
        for (path, title, year) in [
            (
                "Toy.Story/Toy.Story.2.1999.mkv",
                "Toy Story 3",
                Some("2010"),
            ),
            ("Dune.1984.mkv", "Dune", Some("2021")),
            ("Looper.2012.mkv", "Skyfall", Some("2012")),
            ("Skyfall/Extended Cut.mkv", "Skyfall", Some("2012")),
            ("Toy.Story.2.1995.mkv", "Toy Story", Some("1995")),
            ("/Part 2 (1999).mkv", "Toy Story 3", Some("2010")),
            (
                "Tidal.Shift.1080p.BluRay.x264/Tidal.Shift.Returns.1080p.BluRay.x264.mkv",
                "Tidal Shift",
                Some("2010"),
            ),
            ("Skyfall.2012.mkv", "Skyfall", None),
        ] {
            assert!(!names_the_film(path, title, year), "{path}");
        }
    }

    /// Ruling 17: a group of several is searched by its key's name, so a show whose largest file is
    /// a double episode is found in a torrent of several titles.
    #[tokio::test]
    async fn a_show_whose_largest_file_is_a_double_episode_is_found_beside_another_title() {
        let (server, tmdb) = tmdb(&[SOME_SHOW, SKYFALL], &[]).await;
        const DOUBLE: &str = "Mixed/Some.Show.S01E01E02.1080p.mkv";
        const THIRD: &str = "Mixed/Some.Show.S01E03.1080p.mkv";
        const FILM: &str = "Mixed/Skyfall.2012.1080p.mkv";
        let info = torrent(
            "Mixed",
            &[
                (DOUBLE, 2_400_000_000),
                (THIRD, 1_200_000_000),
                (FILM, 9 * GB),
            ],
        );
        assert_eq!(name_groups(&info), vec![vec![0, 1], vec![2]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![some_show(), skyfall()],
                files: vec![
                    episode_file(DOUBLE, 2_400_000_000, 11, &[(1, 1), (1, 2)]),
                    episode_file(THIRD, 1_200_000_000, 11, &[(1, 3)]),
                    film_file(FILM, 9 * GB, 37724),
                ],
            }
        );
        let searched = searches(&server);
        assert!(
            searched.iter().all(|q| q == "Some Show" || q == "Skyfall"),
            "{searched:?}"
        );
    }

    /// Ruling 17: no number is cut out of a title, so films whose titles end in a number keep their
    /// names.
    #[tokio::test]
    async fn a_lone_film_whose_title_ends_in_a_number_keeps_its_name() {
        let (server, tmdb) = tmdb(
            &[
                ("movie", "Ocean's 11", 161, "Ocean's Eleven", "2001-12-07"),
                ("movie", "Ocean's 12", 163, "Ocean's Twelve", "2004-12-09"),
                ("movie", "Apollo 13", 568, "Apollo 13", "1995-06-30"),
            ],
            &[],
        )
        .await;
        const ELEVEN: &str = "Oceans.Collection/Ocean's.11.2001.1080p.BluRay.mkv";
        const TWELVE: &str = "Oceans.Collection/Ocean's.12.2004.1080p.BluRay.mkv";
        let two = torrent("Oceans.Collection", &[(ELEVEN, 9 * GB), (TWELVE, 9 * GB)]);
        assert_eq!(name_groups(&two), vec![vec![0], vec![1]]);
        assert_eq!(
            placed(&two, &tmdb).await,
            Placed {
                titles: vec![
                    found(MediaKind::Movie, 161, "Ocean's Eleven", "2001"),
                    found(MediaKind::Movie, 163, "Ocean's Twelve", "2004"),
                ],
                files: vec![
                    film_file(ELEVEN, 9 * GB, 161),
                    film_file(TWELVE, 9 * GB, 163),
                ],
            }
        );

        server.requests.lock().unwrap().clear();
        let lone = torrent("Apollo 13 (1995).mkv", &[("Apollo 13 (1995).mkv", 8 * GB)]);
        assert_eq!(
            placed(&lone, &tmdb).await,
            Placed {
                titles: vec![found(MediaKind::Movie, 568, "Apollo 13", "1995")],
                files: vec![film_file("Apollo 13 (1995).mkv", 8 * GB, 568)],
            }
        );
        assert_eq!(searches(&server), vec!["Apollo 13", "Apollo 13"]);
    }

    /// Ruling 17: a torrent none of whose names gives a year or an episode code is one group, read
    /// exactly as today: undated films are not told apart, and the largest file names the title.
    #[tokio::test]
    async fn a_torrent_whose_names_give_no_year_and_no_code_is_read_as_today() {
        // TMDB also knows the shorter titles a cut would search.
        let toy_story = [
            ("movie", "Toy Story", 862, "Toy Story", "1995-11-22"),
            ("movie", "Toy Story 2", 863, "Toy Story 2", "1999-11-24"),
            ("movie", "Toy Story 3", 10193, "Toy Story 3", "2010-06-16"),
        ];
        const SECOND: &str = "Toy.Story.Collection/Toy.Story.2.mkv";
        const THIRD: &str = "Toy.Story.Collection/Toy.Story.3.mkv";
        let sequels = torrent("Toy.Story.Collection", &[(SECOND, 7 * GB), (THIRD, 9 * GB)]);
        assert_eq!(
            assert_read_as_today(&sequels, &toy_story).await,
            Placed {
                titles: vec![found(MediaKind::Movie, 10193, "Toy Story 3", "2010")],
                files: vec![
                    beside(SECOND, 7 * GB, MediaKind::Movie, 10193),
                    film_file(THIRD, 9 * GB, 10193),
                ],
            }
        );

        let led_by_numbers = [
            ("movie", "Movies", 999, "Movies", "2010-01-01"),
            ("movie", "12 Angry Men", 389, "12 Angry Men", "1957-04-10"),
            ("movie", "21 Grams", 470, "21 Grams", "2003-09-06"),
        ];
        const ANGRY: &str = "Movies/12 Angry Men.mkv";
        const GRAMS: &str = "Movies/21 Grams.mkv";
        let numbered = torrent("Movies", &[(ANGRY, 8 * GB), (GRAMS, 9 * GB)]);
        assert_eq!(
            assert_read_as_today(&numbered, &led_by_numbers).await,
            Placed {
                titles: vec![found(MediaKind::Movie, 470, "21 Grams", "2003")],
                files: vec![
                    beside(ANGRY, 8 * GB, MediaKind::Movie, 470),
                    film_file(GRAMS, 9 * GB, 470),
                ],
            }
        );
    }

    /// Ruling 17: no number is cut out of a title, so dated films that share the words before a
    /// number stay apart, in different years or in the same one.
    #[test]
    fn dated_films_that_share_the_words_before_a_number_stay_apart() {
        let potter = torrent(
            "Harry.Potter.Collection",
            &[
                (
                    "Harry.Potter.Collection/Harry.Potter.1.Philosophers.Stone.2001.1080p.mkv",
                    9 * GB,
                ),
                (
                    "Harry.Potter.Collection/Harry.Potter.2.Chamber.of.Secrets.2002.1080p.mkv",
                    9 * GB,
                ),
            ],
        );
        assert_eq!(name_groups(&potter), vec![vec![0], vec![1]]);
        let infernal = torrent(
            "Infernal.Affairs.Trilogy",
            &[
                (
                    "Infernal.Affairs.Trilogy/Infernal.Affairs.2.2003.1080p.mkv",
                    8 * GB,
                ),
                (
                    "Infernal.Affairs.Trilogy/Infernal.Affairs.3.2003.1080p.mkv",
                    8 * GB,
                ),
            ],
        );
        assert_eq!(name_groups(&infernal), vec![vec![0], vec![1]]);
    }

    /// Ruling 17 and rule 10: beside two dated films, a file of feature size whose name gives
    /// neither a year nor an episode code is a group of its own, searched by its own name and
    /// never by its folder's.
    #[tokio::test]
    async fn a_weak_file_beside_dated_films_is_searched_by_its_own_name_only() {
        let (server, tmdb) = tmdb(
            &[
                SKYFALL,
                SPECTRE,
                ("movie", "Movies", 999, "Movies", "2010-01-01"),
                ("movie", "12 Angry Men", 389, "12 Angry Men", "1957-04-10"),
                ("movie", "21 Grams", 470, "21 Grams", "2003-09-06"),
            ],
            &[],
        )
        .await;
        const DATED: &str = "Movies/Skyfall (2012).mkv";
        const ALSO_DATED: &str = "Movies/Spectre (2015).mkv";
        const ANGRY: &str = "Movies/12 Angry Men.mkv";
        const GRAMS: &str = "Movies/21 Grams.mkv";
        let info = torrent(
            "Movies",
            &[
                (DATED, 9 * GB),
                (ALSO_DATED, 9 * GB),
                (ANGRY, 8 * GB),
                (GRAMS, 7 * GB),
            ],
        );
        assert_eq!(name_groups(&info), vec![vec![0], vec![1], vec![2], vec![3]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    skyfall(),
                    found(MediaKind::Movie, 206647, "Spectre", "2015"),
                    found(MediaKind::Movie, 389, "12 Angry Men", "1957"),
                    found(MediaKind::Movie, 470, "21 Grams", "2003"),
                ],
                files: vec![
                    film_file(DATED, 9 * GB, 37724),
                    film_file(ALSO_DATED, 9 * GB, 206647),
                    film_file(ANGRY, 8 * GB, 389),
                    film_file(GRAMS, 7 * GB, 470),
                ],
            }
        );
        let searched = searches(&server);
        assert!(!searched.iter().any(|q| q == "Movies"), "{searched:?}");
    }

    /// Rule 13 and ruling 17: in the group that holds the file a fetch checked, that file is the
    /// film's copy and the others sit beside the film, however large.
    #[tokio::test]
    async fn in_a_fetched_group_the_file_the_fetch_checked_is_the_copy() {
        let (server, tmdb) = tmdb(&[], &[]).await;
        const SECOND: &str = "Toy.Story.Collection/Toy.Story.2.mkv";
        const THIRD: &str = "Toy.Story.Collection/Toy.Story.3.mkv";
        let set = torrent("Toy.Story.Collection", &[(SECOND, 9 * GB), (THIRD, 7 * GB)]);
        let wanted = request(MediaKind::Movie, 10193, "Toy Story 3", "2010", None);
        assert_eq!(target_path(&set, &wanted).as_deref(), Some(THIRD));
        assert_eq!(
            place_torrent(
                &set,
                Some(&wanted),
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![HeldTitle::from_request(&wanted)],
                files: vec![
                    beside(SECOND, 9 * GB, MediaKind::Movie, 10193),
                    film_file(THIRD, 7 * GB, 10193),
                ],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rules 13 and 16: on a re-read, the checked file the record holds keeps its placement, and
    /// a new, larger file of its film sits beside it.
    #[tokio::test]
    async fn a_checked_file_already_placed_keeps_its_placement() {
        let (server, tmdb) = tmdb(&[], &[]).await;
        const SECOND: &str = "Toy.Story.Collection/Toy.Story.2.mkv";
        const THIRD: &str = "Toy.Story.Collection/Toy.Story.3.mkv";
        let wanted = request(MediaKind::Movie, 10193, "Toy Story 3", "2010", None);
        let known = Placed {
            titles: vec![stored_film(10193, "Toy Story 3", "2010")],
            files: vec![film_file(THIRD, 7 * GB, 10193)],
        };
        let set = torrent("Toy.Story.Collection", &[(SECOND, 9 * GB), (THIRD, 7 * GB)]);
        assert_eq!(target_path(&set, &wanted).as_deref(), Some(THIRD));
        assert_eq!(
            place_torrent(
                &set,
                Some(&wanted),
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: known.titles.clone(),
                files: vec![
                    beside(SECOND, 9 * GB, MediaKind::Movie, 10193),
                    film_file(THIRD, 7 * GB, 10193),
                ],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 16 before rule 13: a copy the torrent already holds of the fetched film stays the copy,
    /// and the new file the fetch checked sits beside it.
    #[tokio::test]
    async fn a_copy_the_torrent_holds_stays_the_copy_beside_a_new_checked_file() {
        let (_server, tmdb) = tmdb(&[], &[]).await;
        const HD: &str = "Toy.Story.3/Toy.Story.3.1080p.mkv";
        const UHD: &str = "Toy.Story.3/Toy.Story.3.2160p.mkv";
        let wanted = request(MediaKind::Movie, 10193, "Toy Story 3", "2010", None);
        let known = Placed {
            titles: vec![stored_film(10193, "Toy Story 3", "2010")],
            files: vec![film_file(HD, 7 * GB, 10193)],
        };
        let info = torrent("Toy.Story.3", &[(HD, 7 * GB), (UHD, 20 * GB)]);
        assert_eq!(target_path(&info, &wanted).as_deref(), Some(UHD));
        assert_eq!(
            place_torrent(
                &info,
                Some(&wanted),
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: known.titles.clone(),
                files: vec![
                    film_file(HD, 7 * GB, 10193),
                    beside(UHD, 20 * GB, MediaKind::Movie, 10193),
                ],
            })
        );
    }

    /// Ruling 17: one dated film with undated files beside it is one group, read as today; the
    /// files sit beside the film, and nothing searches their names.
    #[tokio::test]
    async fn a_film_with_undated_extras_is_one_group_read_as_today() {
        const FILM: &str = "Knives.Out.2019.1080p/Knives.Out.2019.1080p.mkv";
        const DELETED: &str = "Knives.Out.2019.1080p/Deleted Scenes.mkv";
        const BEHIND: &str = "Knives.Out.2019.1080p/Behind the Scenes.mkv";
        let info = torrent(
            "Knives.Out.2019.1080p",
            &[
                (FILM, 9 * GB),
                (DELETED, 400_000_000),
                (BEHIND, 900_000_000),
            ],
        );
        // TMDB also knows films named as the extras are.
        let answers = [
            ("movie", "Knives Out", 546554, "Knives Out", "2019-11-27"),
            (
                "movie",
                "Deleted Scenes",
                777,
                "Deleted Scenes",
                "2015-01-01",
            ),
            (
                "movie",
                "Behind the Scenes",
                778,
                "Behind the Scenes",
                "2016-01-01",
            ),
        ];
        assert_eq!(
            assert_read_as_today(&info, &answers).await,
            Placed {
                titles: vec![found(MediaKind::Movie, 546554, "Knives Out", "2019")],
                files: vec![
                    film_file(FILM, 9 * GB, 546554),
                    beside(DELETED, 400_000_000, MediaKind::Movie, 546554),
                    beside(BEHIND, 900_000_000, MediaKind::Movie, 546554),
                ],
            }
        );
    }

    /// Ruling 17: a coded pack with an uncoded extra is one group, so the torrent's name is again
    /// a fallback when the coded names find nothing.
    #[tokio::test]
    async fn a_coded_pack_with_a_weak_extra_is_one_group() {
        const FIRST: &str = "Some.Show.S01.720p/ss.s01e01.720p.mkv";
        const SECOND: &str = "Some.Show.S01.720p/ss.s01e02.720p.mkv";
        const GAG_REEL: &str = "Some.Show.S01.720p/Some.Show.Gag.Reel.mkv";
        let info = torrent(
            "Some.Show.S01.720p",
            &[
                (FIRST, 1_200_000_000),
                (SECOND, 1_200_000_000),
                (GAG_REEL, 300_000_000),
            ],
        );
        assert_eq!(
            assert_read_as_today(&info, &[SOME_SHOW]).await,
            Placed {
                titles: vec![some_show()],
                files: vec![
                    episode_file(FIRST, 1_200_000_000, 11, &[(1, 1)]),
                    episode_file(SECOND, 1_200_000_000, 11, &[(1, 2)]),
                    beside(GAG_REEL, 300_000_000, MediaKind::Series, 11),
                ],
            }
        );
    }

    /// Ruling 17: an episode whose title reads as a year does not split its pack, and a year after
    /// an episode code is no year of the show's.
    #[tokio::test]
    async fn a_pack_with_one_episode_title_that_reads_as_a_year_is_one_group() {
        let itunes = torrent(
            "Some Show",
            &[
                ("Some Show/Season 2/01 The Serpent's Lair.m4v", 900_000_000),
                ("Some Show/Season 2/02 In the Line of Duty.m4v", 800_000_000),
                ("Some Show/Season 2/21 1969.m4v", 800_000_000),
            ],
        );
        assert_one_group_read_as_today(&itunes).await;

        let coded = torrent(
            "Some Show S01",
            &[
                ("Some Show S01/Some Show - S01E01 - Pilot.mkv", 900_000_000),
                (
                    "Some Show S01/Some Show - S01E02 - Cat's in the Bag.mkv",
                    800_000_000,
                ),
                ("Some Show S01/Some Show - S01E05 - 1984.mkv", 800_000_000),
            ],
        );
        assert_one_group_read_as_today(&coded).await;
    }

    const ALIEN: Answer = ("movie", "Alien", 348, "Alien", "1979-05-25");
    const ALIENS: Answer = ("movie", "Aliens", 679, "Aliens", "1986-07-18");

    /// Ruling 17: in a torrent of two dated films or more, an undated file of feature size is a
    /// group of its own, searched by its own name.
    #[tokio::test]
    async fn an_undated_film_of_feature_size_in_a_set_of_dated_films_is_searched_by_its_own_name() {
        let (server, tmdb) = tmdb(
            &[
                ALIEN,
                ALIENS,
                ("movie", "Alien 3", 8077, "Alien 3", "1992-05-22"),
            ],
            &[],
        )
        .await;
        const FIRST: &str = "Alien.Collection/Alien (1979).mkv";
        const SECOND: &str = "Alien.Collection/Aliens (1986).mkv";
        const THIRD: &str = "Alien.Collection/Alien 3.mkv";
        let info = torrent(
            "Alien.Collection",
            &[(FIRST, 8 * GB), (SECOND, 9 * GB), (THIRD, 7 * GB)],
        );
        assert_eq!(name_groups(&info), vec![vec![0], vec![1], vec![2]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    found(MediaKind::Movie, 348, "Alien", "1979"),
                    found(MediaKind::Movie, 679, "Aliens", "1986"),
                    found(MediaKind::Movie, 8077, "Alien 3", "1992"),
                ],
                files: vec![
                    film_file(FIRST, 8 * GB, 348),
                    film_file(SECOND, 9 * GB, 679),
                    film_file(THIRD, 7 * GB, 8077),
                ],
            }
        );
        assert!(searches(&server).contains(&"Alien 3".to_string()));
    }

    /// Ruling 17: in a torrent of two dated films or more, an undated file smaller than a feature
    /// is placed on nothing, and its name is not searched.
    #[tokio::test]
    async fn a_small_undated_file_in_a_set_is_placed_on_nothing_without_a_search() {
        let (server, tmdb) = tmdb(
            &[
                ALIEN,
                ALIENS,
                ("movie", "Making Of", 901, "Making Of", "2010-01-01"),
            ],
            &[],
        )
        .await;
        const FIRST: &str = "Alien.Collection/Alien (1979).mkv";
        const SECOND: &str = "Alien.Collection/Aliens (1986).mkv";
        const MAKING_OF: &str = "Alien.Collection/Making Of.mkv";
        let info = torrent(
            "Alien.Collection",
            &[(FIRST, 8 * GB), (SECOND, 9 * GB), (MAKING_OF, 300_000_000)],
        );
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    found(MediaKind::Movie, 348, "Alien", "1979"),
                    found(MediaKind::Movie, 679, "Aliens", "1986"),
                ],
                files: vec![
                    film_file(FIRST, 8 * GB, 348),
                    film_file(SECOND, 9 * GB, 679),
                    unplaced(MAKING_OF, 300_000_000),
                ],
            }
        );
        let searched = searches(&server);
        assert!(!searched.iter().any(|q| q == "Making Of"), "{searched:?}");
    }

    /// Ruling 17: weak files of feature size that read the same name, here their folder's, are
    /// searched by it once.
    #[tokio::test]
    async fn the_same_weak_name_is_searched_once() {
        let (server, tmdb) = tmdb(&[SKYFALL, SPECTRE], &[]).await;
        const FIRST: &str = "Bond.Collection/Skyfall.2012.1080p.mkv";
        const SECOND: &str = "Bond.Collection/Spectre.2015.1080p.mkv";
        const NUMBERED: &str = "Bond.Collection/01 - Dr. No (1962).mkv";
        const ALSO_NUMBERED: &str = "Bond.Collection/02 - From Russia with Love (1963).mkv";
        let info = torrent(
            "Bond.Collection",
            &[
                (FIRST, 9 * GB),
                (SECOND, 9 * GB),
                (NUMBERED, 4 * GB),
                (ALSO_NUMBERED, 4 * GB),
            ],
        );
        assert_eq!(name_groups(&info).len(), 4);
        let placed = placed(&info, &tmdb).await;
        assert_eq!(
            placed.titles,
            vec![
                skyfall(),
                found(MediaKind::Movie, 206647, "Spectre", "2015")
            ]
        );
        let searched = searches(&server);
        let times = |name: &str| searched.iter().filter(|q| *q == name).count();
        // One search is the film search and the show search of one name.
        assert_eq!(times("Bond Collection"), 2, "{searched:?}");
    }

    /// Rule 10: a torrent whose files form one group is identified exactly as today, with the
    /// torrent's name and then the bare file name as fallbacks.
    #[tokio::test]
    async fn a_torrent_of_one_title_is_placed_on_what_identify_torrent_gives() {
        let (_server, tmdb) = tmdb(&[SKYFALL, SOME_SHOW], &[]).await;
        const OPENING: &str =
            "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.Alternate.Opening.1080p.mkv";
        const FEATURE: &str = "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv";
        const DOUBLE: &str = "Some.Show.S01.1080p/Some.Show.S01E02E03.1080p.mkv";
        let film = torrent(
            "Skyfall.2012.1080p.BluRay.x264",
            &[
                (OPENING, 400_000_000),
                (FEATURE, 9 * GB),
                (
                    "Skyfall.2012.1080p.BluRay.x264/Sample/skyfall.sample.mkv",
                    60_000_000,
                ),
            ],
        );
        // The double episode is the largest file. `clean_name` leaves its code in the name, which
        // then finds nothing, and the torrent's name finds the show.
        let pack = torrent(
            "Some.Show.S01.1080p",
            &[(PACK_E01, 1_200_000_000), (DOUBLE, 2_400_000_000)],
        );
        // A Real-Debrid path carries no torrent folder: the file's name finds nothing, and the
        // torrent's name finds the film.
        let by_torrent_name = torrent("Skyfall.2012.1080p.BluRay", &[("kq7zx.mkv", 9 * GB)]);
        let matched_by_nothing =
            torrent("Holiday.Videos", &[("Holiday.Videos/Day.One.mp4", 2 * GB)]);

        for (info, expected) in [
            (
                &film,
                Placed {
                    titles: vec![skyfall()],
                    files: vec![
                        beside(OPENING, 400_000_000, MediaKind::Movie, 37724),
                        film_file(FEATURE, 9 * GB, 37724),
                    ],
                },
            ),
            (
                &pack,
                Placed {
                    titles: vec![some_show()],
                    files: vec![
                        episode_file(PACK_E01, 1_200_000_000, 11, &[(1, 1)]),
                        episode_file(DOUBLE, 2_400_000_000, 11, &[(1, 2), (1, 3)]),
                    ],
                },
            ),
            (
                &by_torrent_name,
                Placed {
                    titles: vec![skyfall()],
                    files: vec![film_file("kq7zx.mkv", 9 * GB, 37724)],
                },
            ),
            (
                &matched_by_nothing,
                Placed {
                    titles: vec![],
                    files: vec![unplaced("Holiday.Videos/Day.One.mp4", 2 * GB)],
                },
            ),
        ] {
            assert_eq!(name_groups(info).len(), 1, "{}", info.filename);
            let identified = identify_torrent(info, &tmdb).await;
            assert_eq!(
                identified.external_id,
                expected
                    .titles
                    .first()
                    .map(|t| format!("tmdb:{}", t.tmdb_id)),
                "{}",
                info.filename
            );
            assert_eq!(placed(info, &tmdb).await, expected, "{}", info.filename);
        }
    }

    /// Rule 10: each group is judged by its own files. A show and a film of the same title and year
    /// leave the choice to the show guess, which the two large videos of the whole torrent would
    /// make a show.
    #[tokio::test]
    async fn two_films_get_a_placement_each() {
        let same_named_show = (
            "tv",
            "Quantum of Solace",
            999,
            "Quantum of Solace",
            "2008-03-01",
        );
        let (server, tmdb) = tmdb(&[SKYFALL, QUANTUM, same_named_show], &[]).await;
        const SKYFALL_FILE: &str = "Bond.Collection.1080p/Skyfall.2012.1080p.BluRay.mkv";
        const QUANTUM_FILE: &str = "Bond.Collection.1080p/Quantum.of.Solace.2008.1080p.BluRay.mkv";
        let info = torrent(
            "Bond.Collection.1080p",
            &[(SKYFALL_FILE, 9 * GB), (QUANTUM_FILE, 7 * GB)],
        );

        assert_eq!(name_groups(&info), vec![vec![0], vec![1]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    skyfall(),
                    found(MediaKind::Movie, 10764, "Quantum of Solace", "2008"),
                ],
                files: vec![
                    film_file(SKYFALL_FILE, 9 * GB, 37724),
                    film_file(QUANTUM_FILE, 7 * GB, 10764),
                ],
            }
        );
        let searched = searches(&server);
        assert!(
            searched
                .iter()
                .all(|q| q == "Skyfall" || q == "Quantum of Solace"),
            "{searched:?}"
        );
    }

    /// Rule 11, within one group and across two groups identified as the same film.
    #[tokio::test]
    async fn the_larger_of_two_files_of_one_film_is_the_copy() {
        let (_server, tmdb) = tmdb(&[SKYFALL, SPECTRE], &[]).await;
        const HD: &str = "Skyfall.2012/Skyfall.2012.1080p.mkv";
        const SD: &str = "Skyfall.2012/Skyfall.2012.720p.mkv";

        let one_group = torrent("Skyfall.2012", &[(SD, 3 * GB), (HD, 9 * GB)]);
        assert_eq!(name_groups(&one_group).len(), 1);
        assert_eq!(
            placed(&one_group, &tmdb).await,
            Placed {
                titles: vec![skyfall()],
                files: vec![
                    beside(SD, 3 * GB, MediaKind::Movie, 37724),
                    film_file(HD, 9 * GB, 37724),
                ],
            }
        );

        // In a torrent of two keys, the undated `Skyfall.mkv` is a group of its own, and its own
        // name finds the film the dated file's key finds.
        const DATED: &str = "Bond/Skyfall (2012).mkv";
        const SPECTRE_FILE: &str = "Bond/Spectre (2015).mkv";
        const UNDATED: &str = "Bond/Skyfall.mkv";
        let two_groups = torrent(
            "Bond",
            &[(DATED, 9 * GB), (SPECTRE_FILE, 9 * GB), (UNDATED, 3 * GB)],
        );
        assert_eq!(name_groups(&two_groups), vec![vec![0], vec![1], vec![2]]);
        assert_eq!(
            placed(&two_groups, &tmdb).await,
            Placed {
                titles: vec![
                    skyfall(),
                    found(MediaKind::Movie, 206647, "Spectre", "2015")
                ],
                files: vec![
                    film_file(DATED, 9 * GB, 37724),
                    film_file(SPECTRE_FILE, 9 * GB, 206647),
                    beside(UNDATED, 3 * GB, MediaKind::Movie, 37724),
                ],
            }
        );
    }

    /// The memory of searched names keeps the show guess with each name: a film and a show of one
    /// name in one torrent are each searched, and each finds its own title.
    #[tokio::test]
    async fn a_name_searched_for_a_film_is_searched_again_for_a_show() {
        let (_server, tmdb) = tmdb(
            &[
                SKYFALL,
                ("movie", "Fargo", 275, "Fargo", "1996-03-08"),
                ("tv", "Fargo", 60622, "Fargo", "2014-04-15"),
            ],
            &[],
        )
        .await;
        // Listed first, so its search is made first, with a show guess that reads one file.
        const FILM: &str = "Mixed/Fargo.mkv";
        const FIRST: &str = "Mixed/Fargo.S01E01.1080p.mkv";
        const SECOND: &str = "Mixed/Fargo.S01E02.1080p.mkv";
        const OTHER: &str = "Mixed/Skyfall.2012.1080p.mkv";
        let info = torrent(
            "Mixed",
            &[
                (FILM, 8 * GB),
                (FIRST, 1_200_000_000),
                (SECOND, 1_200_000_000),
                (OTHER, 9 * GB),
            ],
        );
        assert_eq!(name_groups(&info), vec![vec![0], vec![1, 2], vec![3]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    found(MediaKind::Movie, 275, "Fargo", "1996"),
                    found(MediaKind::Series, 60622, "Fargo", "2014"),
                    skyfall(),
                ],
                files: vec![
                    film_file(FILM, 8 * GB, 275),
                    episode_file(FIRST, 1_200_000_000, 60622, &[(1, 1)]),
                    episode_file(SECOND, 1_200_000_000, 60622, &[(1, 2)]),
                    film_file(OTHER, 9 * GB, 37724),
                ],
            }
        );
    }

    /// A Blu-ray folder holds one film in several large streams whose names give no title: they
    /// are one group, identified as the torrent is today, and the largest stream is the film's
    /// copy.
    #[tokio::test]
    async fn several_large_streams_of_one_film_are_one_film() {
        let (server, tmdb) = tmdb(&[INCEPTION], &[]).await;
        const MAIN: &str = "Inception.2010.1080p.BluRay.AVC/BDMV/STREAM/00000.m2ts";
        const SECOND: &str = "Inception.2010.1080p.BluRay.AVC/BDMV/STREAM/00001.m2ts";
        const THIRD: &str = "Inception.2010.1080p.BluRay.AVC/BDMV/STREAM/00002.m2ts";
        const MENU: &str = "Inception.2010.1080p.BluRay.AVC/BDMV/STREAM/00003.m2ts";
        let info = torrent(
            "Inception.2010.1080p.BluRay.AVC",
            &[
                (MAIN, 25 * GB),
                (SECOND, 1_500_000_000),
                (THIRD, 900_000_000),
                (MENU, 40_000_000),
            ],
        );

        assert_eq!(name_groups(&info), vec![vec![0, 1, 2, 3]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![found(MediaKind::Movie, 27205, "Inception", "2010")],
                files: vec![
                    film_file(MAIN, 25 * GB, 27205),
                    beside(SECOND, 1_500_000_000, MediaKind::Movie, 27205),
                    beside(THIRD, 900_000_000, MediaKind::Movie, 27205),
                    beside(MENU, 40_000_000, MediaKind::Movie, 27205),
                ],
            }
        );
        let searched = searches(&server);
        assert!(searched.iter().all(|q| q == "Inception"), "{searched:?}");
    }

    #[tokio::test]
    async fn episodes_of_two_shows_go_to_their_own_shows() {
        let (server, tmdb) = tmdb(&[SOME_SHOW, OTHER_SHOW], &[]).await;
        const SOME_E01: &str = "Mixed.Pack/Some.Show.S01E01.1080p.mkv";
        const OTHER_E05: &str = "Mixed.Pack/Other.Show.S02E05.720p.mkv";
        const SOME_E02: &str = "Mixed.Pack/Some.Show.S01E02.1080p.mkv";
        let info = torrent(
            "Mixed.Pack",
            &[
                (SOME_E01, 1_200_000_000),
                (OTHER_E05, 800_000_000),
                (SOME_E02, 1_100_000_000),
            ],
        );

        assert_eq!(name_groups(&info), vec![vec![0, 2], vec![1]]);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    some_show(),
                    found(MediaKind::Series, 33, "Other Show", "2015"),
                ],
                files: vec![
                    episode_file(SOME_E01, 1_200_000_000, 11, &[(1, 1)]),
                    episode_file(OTHER_E05, 800_000_000, 33, &[(2, 5)]),
                    episode_file(SOME_E02, 1_100_000_000, 11, &[(1, 2)]),
                ],
            }
        );
        let searched = searches(&server);
        assert!(
            searched
                .iter()
                .all(|q| q == "Some Show" || q == "Other Show"),
            "{searched:?}"
        );
    }

    /// Rule 12: a hand-added copy's file with no episode code is mapped as `observe` maps a fetched
    /// copy's (`vfs::show_episode_files`).
    #[tokio::test]
    async fn a_file_with_no_code_is_mapped_as_a_fetched_copys_is() {
        let (_server, tmdb) = tmdb(&[SOME_SHOW], &[]).await;
        const REUNION: &str = "Some.Show.S04.1080p/Season 04/E09 - The Reunion.mkv";
        const RETURN: &str = "Some.Show.S04.1080p/Season 04/E10 - The Return.mkv";
        const ABSOLUTE: &str = "[SubsPlease] Some Show - 12 (1080p) [8A1F33C2].mkv";
        let pack = torrent(
            "Some.Show.S04.1080p",
            &[(REUNION, 1_300_000_000), (RETURN, 1_200_000_000)],
        );
        let single = torrent(ABSOLUTE, &[(ABSOLUTE, 1_400_000_000)]);

        for (info, expected) in [
            (
                &pack,
                vec![
                    episode_file(REUNION, 1_300_000_000, 11, &[(4, 9)]),
                    episode_file(RETURN, 1_200_000_000, 11, &[(4, 10)]),
                ],
            ),
            (
                &single,
                vec![episode_file(ABSOLUTE, 1_400_000_000, 11, &[(1, 12)])],
            ),
        ] {
            let placed = placed(info, &tmdb).await;
            assert_eq!(placed.titles, vec![some_show()], "{}", info.filename);
            assert_eq!(placed.files, expected, "{}", info.filename);
            let as_observe_reads: Vec<(u32, u32, String)> = placed
                .files
                .iter()
                .flat_map(|f| match &f.placement {
                    Placement::Episodes { episodes, .. } => episodes
                        .iter()
                        .map(|&(s, e)| (s, e, f.path.clone()))
                        .collect(),
                    _ => Vec::new(),
                })
                .collect();
            assert_eq!(
                as_observe_reads,
                vfs::show_episode_files(info),
                "{}",
                info.filename
            );
        }
    }

    #[tokio::test]
    async fn one_that_maps_to_nothing_sits_beside_its_show() {
        let (_server, tmdb) = tmdb(&[SOME_SHOW], &[]).await;
        const RECAP: &str = "Some.Show.S01.1080p/Some.Show.S01.Recap.1080p.mkv";
        let info = torrent(
            "Some.Show.S01.1080p",
            &[
                (PACK_E01, 1_200_000_000),
                (PACK_E02, 1_200_000_000),
                (RECAP, 600_000_000),
            ],
        );

        // The recap's name gives no episode code, and the coded names have one key, so the torrent
        // is one group (ruling 17).
        assert_eq!(name_groups(&info).len(), 1);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![some_show()],
                files: vec![
                    episode_file(PACK_E01, 1_200_000_000, 11, &[(1, 1)]),
                    episode_file(PACK_E02, 1_200_000_000, 11, &[(1, 2)]),
                    beside(RECAP, 600_000_000, MediaKind::Series, 11),
                ],
            }
        );
    }

    /// Rule 14.
    #[tokio::test]
    async fn a_name_that_identifies_as_nothing_is_placed_on_nothing() {
        let (_server, tmdb) = tmdb(&[SKYFALL], &[]).await;
        const SKYFALL_FILE: &str = "Mixed/Skyfall.2012.1080p.mkv";
        const HOME_VIDEO: &str = "Mixed/Home.Video.2019.mp4";
        let info = torrent("Mixed", &[(SKYFALL_FILE, 9 * GB), (HOME_VIDEO, 2 * GB)]);

        assert_eq!(name_groups(&info).len(), 2);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![skyfall()],
                files: vec![
                    film_file(SKYFALL_FILE, 9 * GB, 37724),
                    unplaced(HOME_VIDEO, 2 * GB),
                ],
            }
        );
    }

    /// Rule 10: with several groups, a group whose own name finds nothing tries its bare file name
    /// only, since the torrent's name would place it on whatever the whole torrent is called.
    #[tokio::test]
    async fn with_several_groups_the_torrents_name_is_never_tried() {
        let (server, tmdb) = tmdb(&[SKYFALL, SPECTRE, CASINO_ROYALE], &[]).await;
        // Two dated films make several groups (ruling 17), and `xyzzy.mkv` is of feature size, so
        // it is searched by its own name.
        let info = torrent(
            "Casino.Royale.2006.1080p.BluRay",
            &[
                ("Skyfall (2012).mkv", 9 * GB),
                ("Spectre (2015).mkv", 9 * GB),
                ("xyzzy.mkv", GB),
            ],
        );

        assert_eq!(name_groups(&info).len(), 3);
        assert_eq!(
            placed(&info, &tmdb).await,
            Placed {
                titles: vec![
                    skyfall(),
                    found(MediaKind::Movie, 206647, "Spectre", "2015")
                ],
                files: vec![
                    film_file("Skyfall (2012).mkv", 9 * GB, 37724),
                    film_file("Spectre (2015).mkv", 9 * GB, 206647),
                    unplaced("xyzzy.mkv", GB),
                ],
            }
        );
        let searched = searches(&server);
        assert!(searched.contains(&"xyzzy".to_string()), "{searched:?}");
        assert!(
            !searched.iter().any(|q| q.contains("Casino")),
            "{searched:?}"
        );
    }

    /// Rule 13: the file DMM checked at the fetch, and every file of its group, is a copy of the
    /// title it was fetched for, with no search; the torrent's other groups are searched.
    #[tokio::test]
    async fn the_file_a_fetch_checked_is_a_copy_of_the_fetched_title_whatever_its_name_says() {
        let (server, tmdb) = tmdb(&[SKYFALL, QUANTUM, SOME_SHOW], &[]).await;

        // A film whose only file is named after another film.
        let wanted = request(MediaKind::Movie, 37724, "Skyfall", "2012", None);
        let misnamed = torrent(
            "Totally.Different.Film.1999.1080p",
            &[(
                "Totally.Different.Film.1999.1080p/Totally.Different.Film.1999.1080p.mkv",
                8 * GB,
            )],
        );
        assert_eq!(
            place_torrent(
                &misnamed,
                Some(&wanted),
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![HeldTitle::from_request(&wanted)],
                files: vec![film_file(
                    "Totally.Different.Film.1999.1080p/Totally.Different.Film.1999.1080p.mkv",
                    8 * GB,
                    37724
                )],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());

        // A pack fetched for an episode of a show its names do not name.
        let wanted = request(MediaKind::Series, 11, "Some Show", "2019", Some((1, 2)));
        let pack = torrent(
            "Misnamed.S01",
            &[
                ("Misnamed.S01/Misnamed.S01E01.mkv", 1_200_000_000),
                ("Misnamed.S01/Misnamed.S01E02.mkv", 1_200_000_000),
            ],
        );
        assert_eq!(
            place_torrent(
                &pack,
                Some(&wanted),
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![HeldTitle::from_request(&wanted)],
                files: vec![
                    episode_file(
                        "Misnamed.S01/Misnamed.S01E01.mkv",
                        1_200_000_000,
                        11,
                        &[(1, 1)]
                    ),
                    episode_file(
                        "Misnamed.S01/Misnamed.S01E02.mkv",
                        1_200_000_000,
                        11,
                        &[(1, 2)]
                    ),
                ],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());

        // A set fetched for one of its films: only the other film's group is searched.
        let wanted = request(MediaKind::Movie, 10764, "Quantum of Solace", "2008", None);
        let set = torrent(
            "Bond.Collection",
            &[
                ("Bond.Collection/Skyfall.2012.1080p.mkv", 9 * GB),
                ("Bond.Collection/Quantum.of.Solace.2008.1080p.mkv", 7 * GB),
            ],
        );
        assert_eq!(
            place_torrent(
                &set,
                Some(&wanted),
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![skyfall(), HeldTitle::from_request(&wanted)],
                files: vec![
                    film_file("Bond.Collection/Skyfall.2012.1080p.mkv", 9 * GB, 37724),
                    film_file(
                        "Bond.Collection/Quantum.of.Solace.2008.1080p.mkv",
                        7 * GB,
                        10764
                    ),
                ],
            })
        );
        let searched = searches(&server);
        assert!(
            !searched.is_empty() && searched.iter().all(|q| q == "Skyfall"),
            "{searched:?}"
        );
    }

    /// Rule 15: a search that fails anywhere places nothing, so a torrent is never half placed.
    #[tokio::test]
    async fn a_failed_search_places_nothing() {
        let (server, tmdb) = tmdb(&[SKYFALL], &["Quantum of Solace"]).await;
        let set = torrent(
            "Bond.Collection",
            &[
                ("Bond.Collection/Skyfall.2012.1080p.mkv", 9 * GB),
                ("Bond.Collection/Quantum.of.Solace.2008.1080p.mkv", 7 * GB),
            ],
        );
        assert_eq!(name_groups(&set).len(), 2);
        assert_eq!(
            place_torrent(
                &set,
                None,
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::TmdbUnavailable
        );
        // The first group was identified before the second one's search failed.
        assert!(searches(&server).contains(&"Skyfall".to_string()));

        // A torrent of one title, whose search fails.
        let one = torrent(
            "Quantum.of.Solace.2008.1080p",
            &[(
                "Quantum.of.Solace.2008.1080p/Quantum.of.Solace.2008.1080p.mkv",
                7 * GB,
            )],
        );
        assert_eq!(
            place_torrent(
                &one,
                None,
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::TmdbUnavailable
        );
    }

    /// Rule 15 with the circuit breaker a caller shares among its placings, in a torrent of several
    /// groups: while it is set, the first group that needs a search makes the whole placing
    /// `TmdbUnavailable` and TMDB is not asked, and a search that fails in a later group sets it.
    #[tokio::test]
    async fn the_breaker_stops_and_is_set_by_the_groups_of_a_set() {
        let (server, tmdb) = tmdb(&[SKYFALL], &["Quantum of Solace"]).await;
        let set = torrent(
            "Bond.Collection",
            &[
                ("Bond.Collection/Skyfall.2012.1080p.mkv", 9 * GB),
                ("Bond.Collection/Quantum.of.Solace.2008.1080p.mkv", 7 * GB),
            ],
        );
        assert_eq!(name_groups(&set).len(), 2);

        let down = AtomicBool::new(true);
        assert_eq!(
            place_torrent(
                &set,
                None,
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &down
            )
            .await,
            Placing::TmdbUnavailable
        );
        assert_eq!(
            searches(&server),
            Vec::<String>::new(),
            "TMDB was not asked"
        );

        let down = AtomicBool::new(false);
        assert_eq!(
            place_torrent(
                &set,
                None,
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &down
            )
            .await,
            Placing::TmdbUnavailable
        );
        assert!(searches(&server).contains(&"Quantum of Solace".to_string()));
        assert!(
            down.load(Ordering::Relaxed),
            "the second group's failed search sets the breaker"
        );
    }

    /// Rule 16: a file placed before keeps its placement, and nothing asks TMDB about it.
    #[tokio::test]
    async fn a_placed_file_is_not_placed_again() {
        let (server, tmdb) = tmdb(&[SOME_SHOW], &[]).await;
        let info = torrent(
            "Some.Show.S01.1080p",
            &[(PACK_E01, 1_200_000_000), (PACK_E02, 1_200_000_000)],
        );
        // Placed before on another show, one of them with a quality.
        let known = Placed {
            titles: vec![stored_show(99, "Another Show", "2001")],
            files: vec![
                FileRecord {
                    quality: Some(quality()),
                    ..episode_file(PACK_E01, 1_200_000_000, 99, &[(1, 1)])
                },
                beside(PACK_E02, 1_200_000_000, MediaKind::Series, 99),
            ],
        };

        assert_eq!(
            place_torrent(
                &info,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(known.clone())
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 16: a list that comes back with no file, as a lapsed TorBox entry's does, keeps every
    /// placement.
    #[tokio::test]
    async fn an_empty_file_list_changes_nothing() {
        let (server, tmdb) = tmdb(&[SOME_SHOW], &[]).await;
        let lapsed = torrent("Some.Show.S01.1080p", &[]);
        let known = Placed {
            titles: vec![stored_show(11, "Some Show", "2019")],
            files: vec![
                episode_file(PACK_E01, 1_200_000_000, 11, &[(1, 1)]),
                episode_file(PACK_E02, 1_200_000_000, 11, &[(1, 2)]),
            ],
        };

        assert_eq!(
            place_torrent(
                &lapsed,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(known.clone())
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 16: a known file stays while the list names its path, whether or not the debrid
    /// service can serve it now. A Real-Debrid list names every file of the torrent, selected or
    /// not.
    #[tokio::test]
    async fn a_list_with_files_but_no_video_keeps_the_placements() {
        let (server, tmdb) = tmdb(&[SOME_SHOW], &[]).await;
        let known = Placed {
            titles: vec![stored_show(11, "Some Show", "2019")],
            files: vec![
                episode_file(PACK_E01, 1_200_000_000, 11, &[(1, 1)]),
                episode_file(PACK_E02, 1_200_000_000, 11, &[(1, 2)]),
            ],
        };
        let mut unselected = torrent(
            "Some.Show.S01.1080p",
            &[(PACK_E01, 1_200_000_000), (PACK_E02, 1_200_000_000)],
        );
        for file in &mut unselected.files {
            file.selected = 0;
        }
        assert_eq!(
            place_torrent(
                &unselected,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(known.clone())
        );

        // One of the two can be served and the other cannot: both stay.
        unselected.files[0].selected = 1;
        assert_eq!(
            place_torrent(
                &unselected,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(known.clone())
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 16: in a list that has files, a file not seen before is placed and one no longer
    /// listed is dropped, and with it a title no file is placed on any more. A known title keeps
    /// the record's name, IMDB id and languages (rule 8).
    #[tokio::test]
    async fn a_new_file_is_placed_and_a_missing_one_dropped() {
        let (_server, tmdb) = tmdb(&[SOME_SHOW, SKYFALL], &[]).await;
        let first = FileRecord {
            quality: Some(quality()),
            ..episode_file(PACK_E01, 1_200_000_000, 11, &[(1, 1)])
        };
        const EXTRA_FILM: &str = "Some.Show.S01.1080p/Skyfall.2012.1080p.mkv";
        let known = Placed {
            titles: vec![
                stored_show(11, "Some Show", "2019"),
                stored_film(37724, "Skyfall", "2012"),
            ],
            files: vec![
                first.clone(),
                episode_file(PACK_E02, 1_200_000_000, 11, &[(1, 2)]),
                film_file(EXTRA_FILM, 9 * GB, 37724),
            ],
        };
        let info = torrent(
            "Some.Show.S01.1080p",
            &[(PACK_E01, 1_200_000_000), (PACK_E03, 1_300_000_000)],
        );
        assert_eq!(
            place_torrent(
                &info,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_show(11, "Some Show", "2019")],
                files: vec![first, episode_file(PACK_E03, 1_300_000_000, 11, &[(1, 3)])],
            })
        );
    }

    /// Rule 16 and ruling 18: the copy a torrent already holds of a film stays its copy, so a new
    /// file of the film sits beside it, smaller or larger.
    #[tokio::test]
    async fn a_new_larger_file_of_a_film_already_held_sits_beside_it() {
        let (_server, tmdb) = tmdb(&[SKYFALL], &[]).await;
        const HD: &str = "Skyfall.2012/Skyfall.2012.1080p.mkv";
        const SD: &str = "Skyfall.2012/Skyfall.2012.720p.mkv";
        const UHD: &str = "Skyfall.2012/Skyfall.2012.2160p.mkv";
        let known = Placed {
            titles: vec![stored_film(37724, "Skyfall", "2012")],
            files: vec![film_file(HD, 9 * GB, 37724)],
        };
        for (new, bytes) in [(SD, 3 * GB), (UHD, 20 * GB)] {
            let info = torrent("Skyfall.2012", &[(HD, 9 * GB), (new, bytes)]);
            assert_eq!(
                place_torrent(
                    &info,
                    None,
                    &known,
                    &[],
                    &Numberings::default(),
                    &tmdb,
                    &AtomicBool::new(false)
                )
                .await,
                Placing::Done(Placed {
                    titles: known.titles.clone(),
                    files: vec![
                        film_file(HD, 9 * GB, 37724),
                        beside(new, bytes, MediaKind::Movie, 37724),
                    ],
                }),
                "{new}"
            );
        }
    }

    /// Ruling 18: the result holds every title a kept or a new file is placed on, the kept ones as
    /// the record stores them.
    #[tokio::test]
    async fn a_re_read_returns_the_titles_of_kept_and_new_files() {
        let (server, tmdb) = tmdb(&[SKYFALL, QUANTUM, CASINO_ROYALE], &[]).await;
        let known = Placed {
            titles: vec![
                stored_film(37724, "Skyfall", "2012"),
                stored_film(10764, "Quantum of Solace", "2008"),
            ],
            files: vec![
                film_file(BOND_SKYFALL, 9 * GB, 37724),
                film_file(BOND_QUANTUM, 7 * GB, 10764),
            ],
        };
        let info = torrent(
            "Bond.Collection",
            &[
                (BOND_SKYFALL, 9 * GB),
                (BOND_QUANTUM, 7 * GB),
                (BOND_CASINO, 8 * GB),
            ],
        );
        let mut titles = known.titles.clone();
        titles.push(found(MediaKind::Movie, 36557, "Casino Royale", "2006"));
        let mut files = known.files.clone();
        files.push(film_file(BOND_CASINO, 8 * GB, 36557));
        assert_eq!(
            place_torrent(
                &info,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed { titles, files })
        );
        let searched = searches(&server);
        assert!(
            searched.iter().all(|q| q == "Casino Royale"),
            "{searched:?}"
        );
    }

    /// Rule 16, with several groups: a group whose files are all placed asks TMDB nothing.
    #[tokio::test]
    async fn a_group_whose_files_are_all_placed_is_not_searched() {
        let (server, tmdb) = tmdb(&[SOME_SHOW, SKYFALL], &[]).await;
        const EXTRA_FILM: &str = "Some.Show.S01.1080p/Skyfall.2012.1080p.mkv";
        let known = Placed {
            titles: vec![stored_show(11, "Some Show", "2019")],
            files: vec![
                episode_file(PACK_E01, 1_200_000_000, 11, &[(1, 1)]),
                episode_file(PACK_E02, 1_200_000_000, 11, &[(1, 2)]),
            ],
        };
        let info = torrent(
            "Some.Show.S01.1080p",
            &[
                (PACK_E01, 1_200_000_000),
                (PACK_E02, 1_200_000_000),
                (EXTRA_FILM, 9 * GB),
            ],
        );
        assert_eq!(name_groups(&info).len(), 2);
        let mut files = known.files.clone();
        files.push(film_file(EXTRA_FILM, 9 * GB, 37724));
        assert_eq!(
            place_torrent(
                &info,
                None,
                &known,
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_show(11, "Some Show", "2019"), skyfall()],
                files,
            })
        );
        let searched = searches(&server);
        assert!(
            !searched.is_empty() && searched.iter().all(|q| q == "Skyfall"),
            "{searched:?}"
        );
    }

    /// The file of the Skyfall release that a person said is Inception.
    const MISNAMED: &str = "Skyfall.2012.1080p/Skyfall.2012.1080p.mkv";

    /// A person's correction of the file at `path`, of `bytes`, which DMM showed as Skyfall, to
    /// `to`, with the title `to` names as the correction stores it.
    fn corrected_to(
        path: &str,
        bytes: u64,
        to: Placement,
        title: Option<HeldTitle>,
    ) -> crate::corrections::Correction {
        crate::corrections::Correction {
            title,
            was_title: Some(stored_film(37724, "Skyfall", "2012")),
            ..crate::corrections::fixtures::correction(
                path,
                bytes,
                Placement::Film { tmdb_id: 37724 },
                to,
            )
        }
    }

    /// A correction of `path`, of `bytes`, to Inception.
    fn to_inception(path: &str, bytes: u64) -> crate::corrections::Correction {
        corrected_to(
            path,
            bytes,
            Placement::Film { tmdb_id: 27205 },
            Some(stored_film(27205, "Inception", "2010")),
        )
    }

    /// Rule 6 of the re-match design: a corrected file is placed as its correction says, before
    /// its name is read, so TMDB is asked nothing, and the torrent holds the title as the
    /// correction stores it, its IMDB id and languages included (rule 4).
    #[tokio::test]
    async fn a_corrected_file_is_placed_as_its_correction_says() {
        let (server, tmdb) = tmdb(&[SKYFALL, INCEPTION], &[]).await;
        let info = torrent("Skyfall.2012.1080p", &[(MISNAMED, 9 * GB)]);
        assert_eq!(
            place_torrent(
                &info,
                None,
                &nothing_placed(),
                &[to_inception(MISNAMED, 9 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_film(27205, "Inception", "2010")],
                files: vec![film_file(MISNAMED, 9 * GB, 27205)],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 6 of the re-match design: the correction decides before the fetch request is applied.
    #[tokio::test]
    async fn a_correction_wins_over_the_fetch_request() {
        let (server, tmdb) = tmdb(&[INCEPTION], &[]).await;
        const CHECKED: &str = "Toy.Story.3/Toy.Story.3.mkv";
        let info = torrent("Toy.Story.3", &[(CHECKED, 7 * GB)]);
        let wanted = request(MediaKind::Movie, 10193, "Toy Story 3", "2010", None);
        assert_eq!(target_path(&info, &wanted).as_deref(), Some(CHECKED));
        assert_eq!(
            place_torrent(
                &info,
                Some(&wanted),
                &nothing_placed(),
                &[to_inception(CHECKED, 7 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_film(27205, "Inception", "2010")],
                files: vec![film_file(CHECKED, 7 * GB, 27205)],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 7 of the re-match design inside a fetch's group (ruling 7): when the file the fetch
    /// checked is corrected, the group's other files are still placed under the fetch request, and
    /// their names are not searched. None of them takes the corrected file's place as the film's
    /// copy: they sit beside the film, as they would with no correction.
    #[tokio::test]
    async fn the_other_files_of_a_fetched_group_stay_under_the_request() {
        // TMDB knows no Skyfall, so a search by the names would place the other file on nothing.
        let (server, tmdb) = tmdb(&[INCEPTION], &[]).await;
        const HD: &str = "Skyfall.2012.1080p/Skyfall.2012.720p.mkv";
        let info = torrent("Skyfall.2012.1080p", &[(MISNAMED, 9 * GB), (HD, 4 * GB)]);
        let wanted = request(MediaKind::Movie, 37724, "Skyfall", "2012", None);
        assert_eq!(target_path(&info, &wanted).as_deref(), Some(MISNAMED));
        assert_eq!(name_groups(&info), vec![vec![0, 1]]);
        assert_eq!(
            place_torrent(
                &info,
                Some(&wanted),
                &nothing_placed(),
                &[to_inception(MISNAMED, 9 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![
                    stored_film(27205, "Inception", "2010"),
                    HeldTitle::from_request(&wanted),
                ],
                files: vec![
                    film_file(MISNAMED, 9 * GB, 27205),
                    beside(HD, 4 * GB, MediaKind::Movie, 37724),
                ],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 7 of the re-match design inside a fetch's group (ruling 7), for a show: when the
    /// episode the fetch checked is corrected, the pack's other files are placed under the request
    /// on their own episodes, and no name is searched.
    #[tokio::test]
    async fn the_other_episodes_of_a_fetched_pack_keep_their_own_episodes() {
        let (server, tmdb) = tmdb(&[], &[]).await;
        const FIRST: &str = "Misnamed.S01/Misnamed.S01E01.mkv";
        const SECOND: &str = "Misnamed.S01/Misnamed.S01E02.mkv";
        let wanted = request(MediaKind::Series, 11, "Some Show", "2019", Some((1, 2)));
        let pack = torrent(
            "Misnamed.S01",
            &[(FIRST, 1_200_000_000), (SECOND, 1_200_000_000)],
        );
        assert_eq!(target_path(&pack, &wanted).as_deref(), Some(SECOND));
        let nothing = corrected_to(
            SECOND,
            1_200_000_000,
            Placement::Nothing { beside: None },
            None,
        );
        assert_eq!(
            place_torrent(
                &pack,
                Some(&wanted),
                &nothing_placed(),
                &[nothing],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![HeldTitle::from_request(&wanted)],
                files: vec![
                    episode_file(FIRST, 1_200_000_000, 11, &[(1, 1)]),
                    unplaced(SECOND, 1_200_000_000),
                ],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Ruling 7 of the re-match design, in another group: when the file a fetch checked is
    /// corrected away, a file of another group that a search places on the fetched film sits
    /// beside the film as it would with no correction, so the torrent holds no copy of the film.
    #[tokio::test]
    async fn a_file_of_another_group_does_not_take_the_corrected_file_s_place() {
        let (_server, tmdb) = tmdb(&[SKYFALL, QUANTUM, INCEPTION], &[]).await;
        const UHD: &str = "Bond.Collection/Skyfall.2012.2160p.mkv";
        // Names no year, so it is a group of its own, searched by its own name.
        const HD: &str = "Bond.Collection/Skyfall.1080p.mkv";
        let info = torrent(
            "Bond.Collection",
            &[(UHD, 20 * GB), (HD, 9 * GB), (BOND_QUANTUM, 7 * GB)],
        );
        let wanted = request(MediaKind::Movie, 37724, "Skyfall", "2012", None);
        assert_eq!(target_path(&info, &wanted).as_deref(), Some(UHD));
        assert_eq!(name_groups(&info), vec![vec![0], vec![1], vec![2]]);
        assert_eq!(
            place_torrent(
                &info,
                Some(&wanted),
                &nothing_placed(),
                &[to_inception(UHD, 20 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![
                    stored_film(27205, "Inception", "2010"),
                    HeldTitle::from_request(&wanted),
                    found(MediaKind::Movie, 10764, "Quantum of Solace", "2008"),
                ],
                files: vec![
                    film_file(UHD, 20 * GB, 27205),
                    beside(HD, 9 * GB, MediaKind::Movie, 37724),
                    film_file(BOND_QUANTUM, 7 * GB, 10764),
                ],
            })
        );
    }

    /// Rule 6 of the re-match design: the correction decides over what the record holds of the
    /// file, which keeps its quality, and the title nothing is placed on any more goes.
    #[tokio::test]
    async fn a_correction_wins_over_a_known_placement() {
        let (server, tmdb) = tmdb(&[SKYFALL, INCEPTION], &[]).await;
        let info = torrent("Skyfall.2012.1080p", &[(MISNAMED, 9 * GB)]);
        let known = Placed {
            titles: vec![stored_film(37724, "Skyfall", "2012")],
            files: vec![FileRecord {
                quality: Some(quality()),
                ..film_file(MISNAMED, 9 * GB, 37724)
            }],
        };
        assert_eq!(
            place_torrent(
                &info,
                None,
                &known,
                &[to_inception(MISNAMED, 9 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_film(27205, "Inception", "2010")],
                files: vec![FileRecord {
                    quality: Some(quality()),
                    ..film_file(MISNAMED, 9 * GB, 27205)
                }],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 7 of the re-match design: in a set of two films one of which is corrected, the other
    /// is searched by its own name and placed as it would be with no correction.
    #[tokio::test]
    async fn the_other_files_of_the_release_are_placed_as_today() {
        let (server, tmdb) = tmdb(&[SKYFALL, QUANTUM, INCEPTION], &[]).await;
        let info = torrent(
            "Bond.Collection",
            &[(BOND_SKYFALL, 9 * GB), (BOND_QUANTUM, 7 * GB)],
        );
        assert_eq!(name_groups(&info), vec![vec![0], vec![1]]);
        assert_eq!(
            place_torrent(
                &info,
                None,
                &nothing_placed(),
                &[to_inception(BOND_SKYFALL, 9 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![
                    stored_film(27205, "Inception", "2010"),
                    found(MediaKind::Movie, 10764, "Quantum of Solace", "2008"),
                ],
                files: vec![
                    film_file(BOND_SKYFALL, 9 * GB, 27205),
                    film_file(BOND_QUANTUM, 7 * GB, 10764),
                ],
            })
        );
        let searched = searches(&server);
        assert!(
            !searched.is_empty() && searched.iter().all(|q| q == "Quantum of Solace"),
            "{searched:?}"
        );
    }

    /// Rule 11 of the re-match design: a file corrected to nothing is placed on nothing and beside
    /// no title, and its name is not read.
    #[tokio::test]
    async fn a_file_corrected_to_nothing_is_placed_on_nothing() {
        let (server, tmdb) = tmdb(&[SKYFALL], &[]).await;
        let info = torrent("Skyfall.2012.1080p", &[(MISNAMED, 9 * GB)]);
        let nothing = corrected_to(MISNAMED, 9 * GB, Placement::Nothing { beside: None }, None);
        assert_eq!(
            place_torrent(
                &info,
                None,
                &nothing_placed(),
                &[nothing],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![],
                files: vec![unplaced(MISNAMED, 9 * GB)],
            })
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 6 of the re-match design with rule 16: a film a correction placed counts among the
    /// films the torrent holds, so a new file of it sits beside the corrected copy.
    #[tokio::test]
    async fn a_new_file_of_a_film_a_correction_gave_its_copy_sits_beside_it() {
        let (server, tmdb) = tmdb(&[SKYFALL, SPECTRE], &[]).await;
        // Named for Spectre, and Skyfall by a person's word.
        const HD: &str = "Skyfall.2012/Spectre.2015.1080p.mkv";
        const UHD: &str = "Skyfall.2012/Skyfall.2012.2160p.mkv";
        let info = torrent("Skyfall.2012", &[(HD, 9 * GB), (UHD, 20 * GB)]);
        let to_skyfall = corrected_to(
            HD,
            9 * GB,
            Placement::Film { tmdb_id: 37724 },
            Some(stored_film(37724, "Skyfall", "2012")),
        );
        assert_eq!(
            place_torrent(
                &info,
                None,
                &nothing_placed(),
                &[to_skyfall],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_film(37724, "Skyfall", "2012")],
                files: vec![
                    film_file(HD, 9 * GB, 37724),
                    beside(UHD, 20 * GB, MediaKind::Movie, 37724),
                ],
            })
        );
        let searched = searches(&server);
        assert!(!searched.iter().any(|q| q == "Spectre"), "{searched:?}");
    }

    /// Rule 16, with a correction: a listing with no file at all gives the record's files back
    /// unchanged.
    #[tokio::test]
    async fn a_listing_with_no_file_gives_the_known_files_back() {
        let (server, tmdb) = tmdb(&[SKYFALL, INCEPTION], &[]).await;
        let lapsed = torrent("Skyfall.2012.1080p", &[]);
        let known = Placed {
            titles: vec![stored_film(37724, "Skyfall", "2012")],
            files: vec![film_file(MISNAMED, 9 * GB, 37724)],
        };
        assert_eq!(
            place_torrent(
                &lapsed,
                None,
                &known,
                &[to_inception(MISNAMED, 9 * GB)],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(known.clone())
        );
        assert_eq!(searches(&server), Vec::<String>::new());
    }

    /// Rule 3 of the re-match design: TorBox lists a file at 0 bytes until it knows its size, so a
    /// correction made under other paths cannot find its file by name and size yet. Nothing of the
    /// release is placed until it can, and its names are not read. Once the size is listed the
    /// correction decides.
    #[tokio::test]
    async fn a_release_whose_correction_finds_no_file_while_a_size_is_unknown_is_not_placed() {
        let (server, tmdb) = tmdb(&[SKYFALL, INCEPTION], &[]).await;
        // Corrected under Real-Debrid's path, which holds no torrent folder.
        let correction = to_inception("Skyfall.2012.1080p.mkv", 9 * GB);
        let no_size_yet = torrent("Skyfall.2012.1080p", &[(MISNAMED, 0)]);
        assert_eq!(
            place_torrent(
                &no_size_yet,
                None,
                &nothing_placed(),
                std::slice::from_ref(&correction),
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::SizesUnknown
        );
        assert_eq!(searches(&server), Vec::<String>::new());

        let sized = torrent("Skyfall.2012.1080p", &[(MISNAMED, 9 * GB)]);
        assert_eq!(
            place_torrent(
                &sized,
                None,
                &nothing_placed(),
                &[correction],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![stored_film(27205, "Inception", "2010")],
                files: vec![film_file(MISNAMED, 9 * GB, 27205)],
            })
        );

        // A release with no correction is placed whatever sizes it lists.
        assert!(matches!(
            place_torrent(
                &no_size_yet,
                None,
                &nothing_placed(),
                &[],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(_)
        ));
    }

    /// Rule 3 of the re-match design: only a file the correction could be pairing with makes the
    /// release wait, one of the corrected file's name. A file with no size yet whose name is
    /// another is placed by its name at once, beside a correction that finds no file.
    #[tokio::test]
    async fn a_correction_that_finds_no_file_does_not_wait_for_an_unrelated_size() {
        let (server, tmdb) = tmdb(&[SKYFALL, INCEPTION], &[]).await;
        let elsewhere = to_inception("Inception.2010.1080p.mkv", 9 * GB);
        let no_size_yet = torrent("Skyfall.2012.1080p", &[(MISNAMED, 0)]);
        assert_eq!(
            place_torrent(
                &no_size_yet,
                None,
                &nothing_placed(),
                &[elsewhere],
                &Numberings::default(),
                &tmdb,
                &AtomicBool::new(false)
            )
            .await,
            Placing::Done(Placed {
                titles: vec![skyfall()],
                files: vec![film_file(MISNAMED, 0, 37724)],
            })
        );
        let searched = searches(&server);
        assert!(
            !searched.is_empty() && searched.iter().all(|q| q == "Skyfall"),
            "{searched:?}"
        );
    }

    const BOND_SKYFALL: &str = "Bond.Collection/Skyfall.2012.1080p.BluRay.mkv";
    const BOND_QUANTUM: &str = "Bond.Collection/Quantum.of.Solace.2008.1080p.BluRay.mkv";
    const BOND_CASINO: &str = "Bond.Collection/Casino.Royale.2006.1080p.BluRay.mkv";

    fn bond_set() -> TorrentInfo {
        torrent(
            "Bond.Collection",
            &[
                (BOND_CASINO, 8 * GB),
                (BOND_QUANTUM, 7 * GB),
                (BOND_SKYFALL, 9 * GB),
            ],
        )
    }

    fn target_path(info: &TorrentInfo, req: &AcquireRequest) -> Option<String> {
        fetch_target(info, req, None).map(|f| f.path.clone())
    }

    #[test]
    fn the_only_feature_is_the_target() {
        let skyfall = request(MediaKind::Movie, 37724, "Skyfall", "2012", None);
        let release = torrent(
            "Skyfall.2012.1080p.BluRay.x264",
            &[
                (
                    "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.Alternate.Opening.1080p.mkv",
                    400_000_000,
                ),
                (
                    "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv",
                    9 * GB,
                ),
                (
                    "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.srt",
                    90_000,
                ),
            ],
        );
        assert_eq!(
            target_path(&release, &skyfall).as_deref(),
            Some("Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv")
        );
        // With one feature, its name does not matter, as today.
        let misnamed = torrent(
            "Totally.Different.Film.1999",
            &[(
                "Totally.Different.Film.1999/Totally.Different.Film.1999.mkv",
                8 * GB,
            )],
        );
        assert_eq!(
            target_path(&misnamed, &skyfall).as_deref(),
            Some("Totally.Different.Film.1999/Totally.Different.Film.1999.mkv")
        );
    }

    #[test]
    fn in_a_set_the_file_named_after_the_film_is_the_target() {
        let quantum = request(MediaKind::Movie, 10764, "Quantum of Solace", "2008", None);
        assert_eq!(
            target_path(&bond_set(), &quantum).as_deref(),
            Some(BOND_QUANTUM)
        );

        // Of several files named after the film, the largest.
        let two_copies = torrent(
            "Bond.Collection",
            &[
                (BOND_SKYFALL, 9 * GB),
                ("Bond.Collection/Quantum.of.Solace.2008.2160p.mkv", 20 * GB),
                (BOND_QUANTUM, 7 * GB),
            ],
        );
        assert_eq!(
            target_path(&two_copies, &quantum).as_deref(),
            Some("Bond.Collection/Quantum.of.Solace.2008.2160p.mkv")
        );

        // A name with no year matches whatever the request's year; one with a year must agree.
        let dune = request(MediaKind::Movie, 438631, "Dune", "2021", None);
        let dunes = torrent(
            "Dune.Collection",
            &[
                ("Dune.Collection/Dune.1984.1080p.mkv", 9 * GB),
                ("Dune.Collection/Dune.2021.1080p.mkv", 8 * GB),
            ],
        );
        assert_eq!(
            target_path(&dunes, &dune).as_deref(),
            Some("Dune.Collection/Dune.2021.1080p.mkv")
        );
        let undated = torrent(
            "Dune.Collection",
            &[
                ("Dune.Collection/Dune.1080p.mkv", 9 * GB),
                ("Dune.Collection/Arrival.2016.1080p.mkv", 8 * GB),
            ],
        );
        assert_eq!(
            target_path(&undated, &dune).as_deref(),
            Some("Dune.Collection/Dune.1080p.mkv")
        );
    }

    #[test]
    fn a_set_that_names_no_file_after_the_film_has_no_target() {
        let dr_no = request(MediaKind::Movie, 646, "Dr. No", "1962", None);
        assert_eq!(target_path(&bond_set(), &dr_no), None);

        let dune = request(MediaKind::Movie, 438631, "Dune", "2021", None);
        let other_dune = torrent(
            "Dune.Collection",
            &[
                ("Dune.Collection/Dune.1984.1080p.mkv", 9 * GB),
                ("Dune.Collection/Arrival.2016.1080p.mkv", 8 * GB),
            ],
        );
        assert_eq!(target_path(&other_dune, &dune), None);
    }

    #[test]
    fn a_show_request_targets_its_episodes_file() {
        let pack = torrent(
            "Some.Show.S01.1080p",
            &[
                (PACK_E01, 1_200_000_000),
                (PACK_E02, 1_200_000_000),
                (PACK_E03, 1_200_000_000),
            ],
        );
        let second = request(MediaKind::Series, 11, "Some Show", "2019", Some((1, 2)));
        assert_eq!(target_path(&pack, &second).as_deref(), Some(PACK_E02));
        let fifth = request(MediaKind::Series, 11, "Some Show", "2019", Some((1, 5)));
        assert_eq!(target_path(&pack, &fifth), None);

        // A file with no code, under a season folder.
        let codeless = torrent(
            "Some.Show.S04.1080p",
            &[
                (
                    "Some.Show.S04.1080p/Season 04/E09 - The Reunion.mkv",
                    1_300_000_000,
                ),
                (
                    "Some.Show.S04.1080p/Season 04/E10 - The Return.mkv",
                    1_200_000_000,
                ),
            ],
        );
        let ninth = request(MediaKind::Series, 11, "Some Show", "2019", Some((4, 9)));
        assert_eq!(
            target_path(&codeless, &ninth).as_deref(),
            Some("Some.Show.S04.1080p/Season 04/E09 - The Reunion.mkv")
        );
    }

    const MONEY_HEIST: Answer = ("tv", "Money Heist", 71446, "Money Heist", "2017-05-02");

    fn money_heist() -> HeldTitle {
        found(MediaKind::Series, 71446, "Money Heist", "2017")
    }

    /// Money Heist's translation, in force.
    fn money_heist_numbering() -> Numberings {
        let row = crate::numbering::fixtures::row_in_force(
            "tt6468322",
            crate::numbering::fixtures::money_heist(),
        );
        Numberings::from_rows(&[(71446, row)])
    }

    /// The files of `info`, fetched for `fetched` or added directly, placed with the corrections
    /// `corrections` while Money Heist's translation is in force.
    async fn placed_with_money_heist(
        info: &TorrentInfo,
        fetched: Option<&AcquireRequest>,
        corrections: &[crate::corrections::Correction],
        tmdb: &TmdbClient,
    ) -> Placed {
        match place_torrent(
            info,
            fetched,
            &nothing_placed(),
            corrections,
            &money_heist_numbering(),
            tmdb,
            &AtomicBool::new(false),
        )
        .await
        {
            Placing::Done(placed) => placed,
            other => panic!("{}: {other:?}", info.filename),
        }
    }

    /// The file at `path` placed on Money Heist's TMDB `episodes`, which its name numbers
    /// otherwise.
    fn translated(path: &str, bytes: u64, episodes: &[(u32, u32)]) -> FileRecord {
        FileRecord {
            numbering: FileNumbering::Translated,
            ..episode_file(path, bytes, 71446, episodes)
        }
    }

    /// Rule 8 of the numbering design: a pack of the search's season 5, added directly, is in the
    /// search's numbering, so each file is placed on TMDB's season 3.
    #[tokio::test]
    async fn a_pack_of_part_5_is_placed_on_season_3() {
        let (_server, tmdb) = tmdb(&[MONEY_HEIST], &[]).await;
        let paths: Vec<String> = (1..=10)
            .map(|e| format!("Money.Heist.S05.1080p/Money.Heist.S05E{e:02}.1080p.mkv"))
            .collect();
        let files: Vec<(&str, u64)> = paths.iter().map(|p| (p.as_str(), GB)).collect();
        let info = torrent("Money.Heist.S05.1080p", &files);
        let placed = placed_with_money_heist(&info, None, &[], &tmdb).await;
        assert_eq!(placed.titles, vec![money_heist()]);
        let expected: Vec<FileRecord> = paths
            .iter()
            .zip(1..)
            .map(|(path, e)| translated(path, GB, &[(3, e)]))
            .collect();
        assert_eq!(placed.files, expected);
    }

    /// Netflix's cut of TMDB's season 1 is the search's seasons 1 and 2, none of whose episodes
    /// TMDB lists. A file of it added directly is read in the search's numbering and placed on no
    /// episode, beside the show.
    #[tokio::test]
    async fn a_netflix_cut_file_added_directly_is_placed_on_nothing() {
        const FILE: &str = "Money.Heist.S01E05.1080p.mkv";
        let (_server, tmdb) = tmdb(&[MONEY_HEIST], &[]).await;
        let info = torrent(FILE, &[(FILE, GB)]);
        let placed = placed_with_money_heist(&info, None, &[], &tmdb).await;
        assert_eq!(placed.titles, vec![money_heist()]);
        assert_eq!(
            placed.files,
            vec![FileRecord {
                numbering: FileNumbering::NotInTmdb,
                ..beside(FILE, GB, MediaKind::Series, 71446)
            }]
        );
    }

    /// Rule 8: a release fetched for a TMDB episode the search lacks was found by TMDB's own
    /// number, so a name TMDB also lists is read as TMDB's.
    #[tokio::test]
    async fn a_release_fetched_for_an_episode_the_search_lacks_is_read_as_named() {
        const FILE: &str = "Money.Heist.S01E05.1080p.mkv";
        let (_server, tmdb) = tmdb(&[], &[]).await;
        let info = torrent(FILE, &[(FILE, GB)]);
        let fetched = request(
            MediaKind::Series,
            71446,
            "Money Heist",
            "2017",
            Some((1, 5)),
        );
        let placed = placed_with_money_heist(&info, Some(&fetched), &[], &tmdb).await;
        assert_eq!(placed.files, vec![episode_file(FILE, GB, 71446, &[(1, 5)])]);
    }

    /// Rule 9: a corrected file is placed as its correction says, and takes no part in choosing
    /// the release's numbering. Its name `S07E01`, which the search lacks, would have the others
    /// read as TMDB's.
    #[tokio::test]
    async fn a_correction_outranks_the_translation() {
        const CORRECTED: &str = "Money.Heist.Pack/Money.Heist.S07E01.1080p.mkv";
        const OTHER: &str = "Money.Heist.Pack/Money.Heist.S05E02.1080p.mkv";
        let (_server, tmdb) = tmdb(&[MONEY_HEIST], &[]).await;
        let info = torrent("Money.Heist.Pack", &[(CORRECTED, GB), (OTHER, GB)]);
        let to = Placement::Episodes {
            tmdb_id: 71446,
            episodes: vec![(3, 1)],
        };
        let correction = crate::corrections::Correction {
            title: Some(stored_show(71446, "Money Heist", "2017")),
            ..crate::corrections::fixtures::correction(
                CORRECTED,
                GB,
                Placement::Nothing { beside: None },
                to,
            )
        };
        let placed = placed_with_money_heist(&info, None, &[correction], &tmdb).await;
        assert_eq!(
            placed.files,
            vec![
                episode_file(CORRECTED, GB, 71446, &[(3, 1)]),
                translated(OTHER, GB, &[(3, 2)]),
            ]
        );
    }

    /// The file a fetch checked is found as the check found it, without the corrected files. Read
    /// with the corrected `S07E01`, which the search lacks, the other file would be TMDB's S03E01,
    /// the episode fetched; read without it, the file is the search's S03E01, TMDB's S02E01, so
    /// the fetch names no file, and TMDB is searched for the release by its names, which place
    /// the file on the episode that reading gives.
    #[tokio::test]
    async fn the_fetched_file_is_found_without_the_corrected_files() {
        const CORRECTED: &str = "Money.Heist.Pack/Money.Heist.S07E01.1080p.mkv";
        const OTHER: &str = "Money.Heist.Pack/Money.Heist.S03E01.1080p.mkv";
        let (server, tmdb) = tmdb(&[MONEY_HEIST], &[]).await;
        let info = torrent("Money.Heist.Pack", &[(CORRECTED, GB), (OTHER, GB)]);
        let correction = crate::corrections::fixtures::correction(
            CORRECTED,
            GB,
            Placement::Nothing { beside: None },
            Placement::Nothing { beside: None },
        );
        let req = request(
            MediaKind::Series,
            71446,
            "Money Heist",
            "2017",
            Some((3, 1)),
        );
        let placed = placed_with_money_heist(&info, Some(&req), &[correction], &tmdb).await;
        assert!(
            searches(&server).contains(&"Money Heist".to_string()),
            "{:?}",
            searches(&server)
        );
        assert_eq!(
            placed.titles.iter().map(|t| t.tmdb_id).collect::<Vec<_>>(),
            [71446]
        );
        assert_eq!(
            placed.files.iter().find(|f| f.path == OTHER),
            Some(&translated(OTHER, GB, &[(2, 1)]))
        );
    }

    /// A file of the fetched show whose name gives no title is a name group of its own, and the
    /// placing reads it apart from the show's titled files, as the check does. Read with
    /// `Money.Heist.S10E01`, a number the search lacks, it would be TMDB's S05E02, which TMDB
    /// does not have; read alone it is the search's S05E02, TMDB's S03E02, the episode fetched.
    #[tokio::test]
    async fn a_file_in_a_name_group_of_its_own_is_read_as_the_check_reads_it() {
        const TITLED: &str = "Money.Heist.S10E01.1080p.mkv";
        const OTHER: &str = "Other.Show.S01E01.1080p.mkv";
        const BARE: &str = "S05E02.1080p.mkv";
        let (_server, tmdb) = tmdb(&[MONEY_HEIST], &[]).await;
        let info = torrent("Mixed.Pack", &[(TITLED, GB), (OTHER, GB), (BARE, GB)]);
        assert_eq!(
            name_groups(&info).len(),
            3,
            "each file is a group of its own"
        );
        let req = request(
            MediaKind::Series,
            71446,
            "Money Heist",
            "2017",
            Some((3, 2)),
        );
        let numbering = money_heist_numbering();
        let checked = crate::acquire::read_release(&info, &[], numbering.of(71446), Some((3, 2)));
        assert_eq!(checked.episodes_of(BARE), [(3, 2)]);
        let placed = placed_with_money_heist(&info, Some(&req), &[], &tmdb).await;
        assert_eq!(
            placed.files.iter().find(|f| f.path == BARE),
            Some(&translated(BARE, GB, &[(3, 2)]))
        );
    }

    /// The extras of a pack that carry its episodes' codes and a title of their own sit beside the
    /// show, wherever the listing puts them. Their name is searched for no title. An extra coded for
    /// an episode only the extras folder holds is that episode.
    #[tokio::test]
    async fn an_extra_with_the_code_of_an_episode_the_pack_holds_sits_beside_the_show() {
        const RICK_AND_MORTY: Answer = ("tv", "Rick and Morty", 60625, "Rick and Morty", "2013");
        let folder = "Rick and Morty Season 1 [UNCENSORED]";
        let own = |e| format!("{folder}/[pseudo] Rick and Morty S01E{e:02} [BDRip] [1080p].mkv");
        let extra = |e| format!("{folder}/Extras/Animatics - S01E{e:02} [720p] [pseudo].mkv");
        let misplaced = format!("{folder}/Extras/[pseudo] Rick and Morty S01E03 [1080p].mkv");
        let (own, extra) = ([own(1), own(2)], [extra(1), extra(2)]);
        let (mb, on) = (1_000_000, |path: &str, bytes, episode| {
            episode_file(path, bytes, 60625, &[(1, episode)])
        });
        let show = found(MediaKind::Series, 60625, "Rick and Morty", "2013");
        let aside = |path: &str| beside(path, 80 * mb, MediaKind::Series, 60625);
        let expected = [
            aside(&extra[0]),
            on(&own[0], 270 * mb, 1),
            on(&own[1], 270 * mb, 2),
            on(&misplaced, 270 * mb, 3),
            aside(&extra[1]),
        ];
        let listed: Vec<(&str, u64)> = expected
            .iter()
            .map(|f| (f.path.as_str(), f.bytes))
            .collect();
        let info = torrent(folder, &listed);
        let (server, tmdb) = tmdb(&[RICK_AND_MORTY], &[]).await;
        let placed = placed(&info, &tmdb).await;
        assert_eq!(placed.titles, [show]);
        assert_eq!(placed.files, expected);
        let searched = searches(&server);
        assert!(
            !searched.iter().any(|q| q.contains("Animatics")),
            "{searched:?}"
        );
    }

    /// In a pack of two shows an extra goes with the show whose episode it carries the code of: the
    /// one its folder is in, when both have the episode.
    #[tokio::test]
    async fn an_extra_in_a_pack_of_two_shows_goes_with_its_folders_show() {
        const SOME: &str = "Pack/Some Show/Some.Show.S01E01.mkv";
        const OTHER: &str = "Pack/Other Show/Other.Show.S01E01.mkv";
        const EXTRA: &str = "Pack/Other Show/Featurettes/Storyboards - S01E01.mkv";
        let (_server, tmdb) = tmdb(&[SOME_SHOW, OTHER_SHOW], &[]).await;
        let info = torrent("Pack", &[(SOME, GB), (OTHER, GB), (EXTRA, GB / 2)]);
        let placed = placed(&info, &tmdb).await;
        let expected = [
            episode_file(SOME, GB, 11, &[(1, 1)]),
            episode_file(OTHER, GB, 33, &[(1, 1)]),
            beside(EXTRA, GB / 2, MediaKind::Series, 33),
        ];
        assert_eq!(placed.files, expected);
    }

    /// An extra takes no part in choosing a release's numbering, and is told by the number its name
    /// and the episode's both give.
    #[tokio::test]
    async fn an_extra_is_told_from_its_episode_under_a_translation() {
        let (_server, tmdb) = tmdb(&[MONEY_HEIST], &[]).await;
        let own = "Heist.S05/Money.Heist.S05E01.1080p.mkv";
        let extra = "Heist.S05/Bonus/Making - S05E01.mkv";
        let info = torrent("Heist.S05", &[(extra, GB / 2), (own, GB)]);
        let placed = placed_with_money_heist(&info, None, &[], &tmdb).await;
        let expected = [
            beside(extra, GB / 2, MediaKind::Series, 71446),
            translated(own, GB, &[(3, 1)]),
        ];
        assert_eq!(placed.files, expected);
    }

    /// Rule 8: a release is read in one numbering for each show it holds. Some Show has no
    /// translation, so its file is read as named beside Money Heist's translated one.
    #[tokio::test]
    async fn two_shows_in_one_release_are_each_read_in_their_own_numbering() {
        const HEIST: &str = "Mixed.Pack/Money.Heist.S05E01.1080p.mkv";
        const SOME: &str = "Mixed.Pack/Some.Show.S05E01.1080p.mkv";
        let (_server, tmdb) = tmdb(&[MONEY_HEIST, SOME_SHOW], &[]).await;
        let info = torrent("Mixed.Pack", &[(HEIST, GB), (SOME, GB)]);
        let placed = placed_with_money_heist(&info, None, &[], &tmdb).await;
        assert_eq!(placed.titles, vec![money_heist(), some_show()]);
        assert_eq!(
            placed.files,
            vec![
                translated(HEIST, GB, &[(3, 1)]),
                episode_file(SOME, GB, 11, &[(5, 1)]),
            ]
        );
    }
}
