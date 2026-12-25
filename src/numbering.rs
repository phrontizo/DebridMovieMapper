//! The two numberings of a show's episodes. DMM numbers episodes as TMDB does; the release search
//! and most release names follow IMDb's numbering. This module draws the translation between them
//! from Cinemeta's list and TMDB's, turns an episode into the number to search for, and reads a
//! release's file names in the numbering they use. It does no I/O.

use crate::cinemeta::CinemetaShow;
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::tmdb_client::SeasonEpisode;
use crate::vfs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// A season and an episode in it.
pub type Ep = (u32, u32);

/// The translation of a show the search numbers differently. Never built for one numbered alike
/// ([`draw`]). "The search's" numbers are IMDb's.
///
/// Season 0 takes no part on either side: neither list holds a special, except as the episode a
/// regular one of the search's is at TMDB. A special's number is therefore kept as it is, and a
/// new special is no change of the translation.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Numbering {
    /// Each episode of the search's with the TMDB episode it is, or `None` when TMDB lists no such
    /// episode (another cut, or one TMDB does not have). In order, each number once, and no TMDB
    /// episode twice.
    search: Vec<(Ep, Option<Ep>)>,
    /// The episodes TMDB lists, in order.
    tmdb: Vec<Ep>,
}

/// What two lists of a show's episodes give ([`draw`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Drawn {
    /// No episode has another number at TMDB, so nothing is to be translated.
    Alike,
    Differs(Numbering),
    /// The lists do not fit together, so they give no translation. One read before them stays in
    /// use (`crate::renumber`).
    Unusable(Problem),
}

/// Why a show's lists give no translation.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Problem {
    /// Two of the search's episodes name one TMDB episode, or one of its numbers is listed for two
    /// of them.
    SameEpisodeTwice,
    /// None of the search's episodes names an episode TMDB lists.
    NothingMatches,
    /// The record says it is of the show with this TMDB id.
    AnotherShow(u64),
}

/// What is stored of a show's translation, under the show's TMDB id. A show numbered alike has a
/// row with no translation, so that it is not read again at every run.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct NumberingRow {
    /// The IMDb id the translation was read under.
    pub imdb_id: String,
    /// When it was read, in unix seconds.
    pub fetched_at: u64,
    /// What the last read gave: `None` for a show numbered alike. A bad answer, such as lists that
    /// do not fit together, leaves what a read before it gave under the same IMDb id.
    pub read: Option<Numbering>,
    /// The translation in use. It differs from `read` while the show's copies are still placed by
    /// the one before.
    pub in_force: Option<Numbering>,
    /// Why the last answer gave no translation, when its lists do not fit together.
    pub problem: Option<Problem>,
}

/// The translations in force, of every show. A show numbered alike has none here, and neither has
/// one whose copies are not placed by its translation yet.
#[derive(Default, Clone, Debug)]
pub struct Numberings {
    /// The show's TMDB id -> its IMDb id and its translation. Few shows have one, so a lookup by
    /// IMDb id goes through them all.
    shows: BTreeMap<u64, (String, Numbering)>,
}

impl Numberings {
    /// What `rows`, each with its show's TMDB id, have in force.
    pub(crate) fn from_rows(rows: &[(u64, NumberingRow)]) -> Self {
        let mut all = Self::default();
        for (show, row) in rows {
            all.set(*show, row);
        }
        all
    }

    /// Take over what the show's new `row` has in force.
    pub(crate) fn set(&mut self, show: u64, row: &NumberingRow) {
        match &row.in_force {
            Some(numbering) => {
                let translation = (row.imdb_id.clone(), numbering.clone());
                self.shows.insert(show, translation);
            }
            None => {
                self.shows.remove(&show);
            }
        }
    }

    /// The translation of the show with this TMDB id.
    pub fn of(&self, show: u64) -> Option<&Numbering> {
        self.shows.get(&show).map(|(_, numbering)| numbering)
    }

    /// The IMDb id the translation of the show with this TMDB id was read under.
    pub fn imdb_id_of(&self, show: u64) -> Option<&str> {
        self.shows.get(&show).map(|(imdb_id, _)| imdb_id.as_str())
    }

    /// The translation of the show with this IMDb id. Were two shows to have one id and a
    /// translation each, it is that of the lower TMDB id.
    pub fn by_imdb(&self, imdb_id: &str) -> Option<&Numbering> {
        self.shows
            .values()
            .find(|(id, _)| id == imdb_id)
            .map(|(_, numbering)| numbering)
    }

    /// The shows whose translation differs from the one `earlier` has, by TMDB id.
    pub(crate) fn changed_since(&self, earlier: &Numberings) -> BTreeSet<u64> {
        self.shows
            .keys()
            .chain(earlier.shows.keys())
            .copied()
            .filter(|&show| self.of(show) != earlier.of(show))
            .collect()
    }
}

/// The TMDB seasons a release holds by the seasons its name gives ([`Numbering::named_seasons`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NamedSeasons {
    /// Every episode TMDB lists in this season. For a name read in TMDB's numbering this is only
    /// what the name says: nothing checks that TMDB has the season.
    Whole(u32),
    /// Some of this TMDB season's episodes, and none of another season's.
    PartOf(u32),
    /// Several seasons, from the first to the last.
    Several(u32, u32),
    /// The search's season of this number, none of whose episodes TMDB lists.
    NotInTmdb(u32),
}

/// How the numbers in a file's name were read.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum FileNumbering {
    /// The file's episodes are the ones its name gives, or its name gives none.
    #[default]
    AsNamed,
    /// The file's episodes have other numbers at TMDB than its name gives.
    Translated,
    /// The name gives episodes of the search's numbering that TMDB does not list, so the file has
    /// no episode.
    NotInTmdb,
}

impl FileNumbering {
    /// Whether the file's episodes are the ones its name gives, as a stored file says by leaving
    /// the field out.
    pub fn is_as_named(&self) -> bool {
        *self == FileNumbering::AsNamed
    }
}

/// Whether Cinemeta's `show` has as many episodes in each season as TMDB, whose seasons `tmdb`
/// gives as `(season, episodes)`. Specials are left out, and so is a season with no episode yet.
pub fn same_counts(show: &CinemetaShow, tmdb: &[(u32, u32)]) -> bool {
    let episodes: BTreeSet<Ep> = show
        .episodes
        .iter()
        .map(|e| (e.season, e.episode))
        .filter(is_regular)
        .collect();
    let mut counts: BTreeMap<u32, u32> = BTreeMap::new();
    for (season, _) in episodes {
        *counts.entry(season).or_default() += 1;
    }
    let at_tmdb: BTreeMap<u32, u32> = tmdb
        .iter()
        .copied()
        .filter(|&(season, episodes)| season > 0 && episodes > 0)
        .collect();
    counts == at_tmdb
}

/// Whether `ep` is no special.
fn is_regular(ep: &Ep) -> bool {
    ep.0 > 0
}

/// The [`Problem::AnotherShow`] of a record `show` that names another TMDB id than `tmdb_id`. One
/// that names none has none.
pub(crate) fn another_show(show: &CinemetaShow, tmdb_id: u64) -> Option<Problem> {
    show.tmdb_id
        .filter(|id| *id != tmdb_id)
        .map(Problem::AnotherShow)
}

/// The translation between the search's numbering of the show `tmdb_id`, which Cinemeta's `show`
/// gives, and TMDB's, whose every episode `tmdb` lists, specials included.
pub fn draw(show: &CinemetaShow, tmdb_id: u64, tmdb: &[SeasonEpisode]) -> Drawn {
    if let Some(problem) = another_show(show, tmdb_id) {
        return Drawn::Unusable(problem);
    }
    let by_id: HashMap<u64, Ep> = tmdb.iter().map(|e| (e.id, (e.season, e.episode))).collect();
    let mut search: BTreeMap<Ep, Option<Ep>> = BTreeMap::new();
    for e in &show.episodes {
        let ep = (e.season, e.episode);
        if !is_regular(&ep) {
            continue;
        }
        let same = e.tmdb_episode_id.and_then(|id| by_id.get(&id).copied());
        let known = search.entry(ep).or_default();
        if known.is_some() && same.is_some() && *known != same {
            return Drawn::Unusable(Problem::SameEpisodeTwice);
        }
        *known = known.or(same);
    }
    let mut named = HashSet::new();
    if !search.values().flatten().all(|ep| named.insert(*ep)) {
        return Drawn::Unusable(Problem::SameEpisodeTwice);
    }
    if named.is_empty() {
        return Drawn::Unusable(Problem::NothingMatches);
    }
    if search
        .iter()
        .all(|(ep, same)| same.is_none_or(|same| same == *ep))
    {
        return Drawn::Alike;
    }
    let tmdb: BTreeSet<Ep> = by_id.into_values().filter(is_regular).collect();
    Drawn::Differs(Numbering {
        search: search.into_iter().collect(),
        tmdb: tmdb.into_iter().collect(),
    })
}

impl Numbering {
    /// The number to search for the TMDB episode `ep` by: the search's episode that is `ep`, or
    /// `ep` itself when none is.
    pub fn asked_as(&self, ep: Ep) -> Ep {
        self.counterpart(ep).unwrap_or(ep)
    }

    /// Whether the search has the TMDB episode `ep`, under any number.
    pub fn has_counterpart(&self, ep: Ep) -> bool {
        self.counterpart(ep).is_some()
    }

    /// Whether one pack can hold the TMDB season `tmdb_season`: its episodes do not lie in two of
    /// the search's seasons. True as well of a season the search has no episode of.
    pub fn one_search_season(&self, tmdb_season: u32) -> bool {
        let seasons: BTreeSet<u32> = self
            .search
            .iter()
            .filter(|(_, same)| same.is_some_and(|(season, _)| season == tmdb_season))
            .map(|((season, _), _)| *season)
            .collect();
        seasons.len() <= 1
    }

    /// The TMDB seasons held by a release whose name gives the seasons `first` to `last`, found by
    /// a search for the TMDB episode `searched`.
    ///
    /// The numbering of the name is chosen from its seasons as [`read`] chooses one from a
    /// release's episodes; a name in TMDB's is taken at its word. In the search's numbering, a
    /// season none of whose episodes TMDB lists counts as a season of its own, under its own
    /// number: alone it is [`NamedSeasons::NotInTmdb`]. The numbers of [`NamedSeasons::Several`]
    /// are TMDB's, unless two seasons have one number between them (such a season 2 beside TMDB's
    /// season 2): then they are the name's.
    pub fn named_seasons(&self, first: u32, last: u32, searched: Option<Ep>) -> NamedSeasons {
        let episodes: Vec<(Ep, Option<Ep>)> = self
            .search
            .iter()
            .filter(|((season, _), _)| (first..=last).contains(season))
            .copied()
            .collect();
        let the_searchs = last > 0
            && (first.max(1)..=last).all(|s| episodes.iter().any(|((season, _), _)| *season == s))
            && self.are_the_searchs(&episodes, searched);
        if !the_searchs {
            return if first == last {
                NamedSeasons::Whole(first)
            } else {
                NamedSeasons::Several(first, last)
            };
        }
        let held: HashSet<Ep> = episodes.iter().filter_map(|(_, same)| *same).collect();
        // Each season with whether it is one TMDB does not list.
        let mut seasons: BTreeSet<(u32, bool)> = BTreeSet::new();
        for named in first..=last {
            if named == 0 {
                seasons.insert((0, false));
                continue;
            }
            let at_tmdb: BTreeSet<u32> = episodes
                .iter()
                .filter(|((season, _), _)| *season == named)
                .filter_map(|(_, same)| same.map(|(season, _)| season))
                .collect();
            if at_tmdb.is_empty() {
                seasons.insert((named, true));
            }
            // A special among a season's episodes is no second season.
            let only_specials = at_tmdb.iter().all(|season| *season == 0);
            seasons.extend(
                at_tmdb
                    .into_iter()
                    .filter(|season| *season > 0 || only_specials)
                    .map(|season| (season, false)),
            );
        }
        let (Some(&(low, unlisted)), Some(&(high, _))) = (seasons.first(), seasons.last()) else {
            return NamedSeasons::Several(first, last);
        };
        if seasons.len() == 1 {
            if unlisted {
                return NamedSeasons::NotInTmdb(low);
            }
            let mut listed = self.tmdb.iter().filter(|(s, _)| *s == low).peekable();
            return if listed.peek().is_some() && listed.all(|ep| held.contains(ep)) {
                NamedSeasons::Whole(low)
            } else {
                NamedSeasons::PartOf(low)
            };
        }
        if low == high {
            NamedSeasons::Several(first, last)
        } else {
            NamedSeasons::Several(low, high)
        }
    }

    /// The search's episode that is the TMDB episode `ep`.
    fn counterpart(&self, ep: Ep) -> Option<Ep> {
        self.search
            .iter()
            .find(|(_, same)| *same == Some(ep))
            .map(|(asked, _)| *asked)
    }

    /// Whether a release's numbers are the search's when the search has every one of them.
    /// `numbers` gives each with its TMDB episode, and `searched` is the episode the release was
    /// found for.
    ///
    /// They are, unless `searched` was asked for by TMDB's own number. Even then they are when
    /// TMDB lacks one of them and one of them, the same or another, has a different number at
    /// TMDB. If TMDB also lists the number such a file is named by, reading it as TMDB's would put
    /// the file in another episode's place. Where no file would move, as in a pack of a cut with
    /// more episodes than TMDB's, the numbers are taken as TMDB's.
    fn are_the_searchs(&self, numbers: &[(Ep, Option<Ep>)], searched: Option<Ep>) -> bool {
        let tmdb_lacks_one = || numbers.iter().any(|(ep, _)| !self.tmdb.contains(ep));
        let one_moves = || {
            numbers
                .iter()
                .any(|(ep, same)| same.is_some_and(|same| same != *ep))
        };
        !self.asked_by_tmdbs_number(searched) || (tmdb_lacks_one() && one_moves())
    }

    /// Whether the search for the TMDB episode `searched` asked for TMDB's own number, because the
    /// search has no such episode. A special is asked for by the same number in both, which says
    /// nothing.
    fn asked_by_tmdbs_number(&self, searched: Option<Ep>) -> bool {
        searched.is_some_and(|ep| is_regular(&ep) && !self.has_counterpart(ep))
    }
}

/// The episodes of a show's files, read in one numbering for all of them ([`read`]), or of the
/// name groups of a release's files read apart ([`read_by_name_group`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Reading {
    files: Vec<FileReading>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct FileReading {
    path: String,
    bytes: u64,
    /// The file's episodes, in TMDB's numbers and in its name's order.
    episodes: Vec<Ep>,
    /// The number the name gives for each of `episodes`.
    written: Vec<Ep>,
    numbering: FileNumbering,
}

/// Reads the episodes of `videos`, the files of one show in the release `info`, in one numbering for
/// all of them (rule 8 of `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`).
/// `numbering` is the show's translation, and `searched` the TMDB episode the release was fetched
/// for.
///
/// A file's numbers are its name's codes ([`vfs::parse_se_all`]), else the one
/// [`vfs::codeless_episode_files`] maps it to. A coded file in a directory of extras
/// ([`vfs::in_extras_dir`]) has only the numbers no file outside such a directory is coded for, of
/// `videos` or of its own name group ([`crate::placing::name_groups`]): a clip about an episode
/// carries its code, and an episode in the wrong folder is the only file that does.
///
/// The release is in the search's numbering when the search has every one of the numbers, specials
/// aside, and a search by TMDB's own number for `searched` does not say otherwise
/// ([`Numbering::are_the_searchs`]). Each number is then translated, and one with no TMDB episode is
/// left out. In every other case, and with no `numbering`, the numbers are TMDB's. A special keeps
/// its number either way.
pub fn read(
    info: &TorrentInfo,
    videos: &[&TorrentFile],
    numbering: Option<&Numbering>,
    searched: Option<Ep>,
) -> Reading {
    let codeless: HashMap<String, Ep> = vfs::codeless_episode_files(info)
        .into_iter()
        .map(|(season, episode, path)| (path, (season, episode)))
        .collect();
    let coded = |f: &TorrentFile| vfs::parse_se_all(f.path.rsplit('/').next().unwrap_or(&f.path));
    let mut named: Vec<(&TorrentFile, Vec<Ep>)> = videos
        .iter()
        .map(|&f| {
            let mut numbers = coded(f);
            if numbers.is_empty() {
                numbers.extend(codeless.get(&f.path));
            }
            (f, numbers)
        })
        .collect();
    if videos.iter().any(|f| vfs::in_extras_dir(&f.path)) {
        // By the names alone: an episode a person moved the show's own file away from is not left
        // to an extra either.
        let groups = crate::placing::name_groups(info);
        for (file, numbers) in &mut named {
            if numbers.is_empty() || !vfs::in_extras_dir(&file.path) {
                continue;
            }
            let of_its_group = (groups.iter())
                .find(|group| group.iter().any(|&i| info.files[i].path == file.path))
                .into_iter()
                .flatten()
                .map(|&i| &info.files[i]);
            let outside: HashSet<Ep> = of_its_group
                .chain(videos.iter().copied())
                .filter(|f| !vfs::in_extras_dir(&f.path))
                .flat_map(coded)
                .collect();
            numbers.retain(|ep| !outside.contains(ep));
        }
    }
    let translation = numbering.and_then(|n| {
        let search: HashMap<Ep, Option<Ep>> = n.search.iter().copied().collect();
        // `None` when the search lacks one of the numbers.
        let numbers = named
            .iter()
            .flat_map(|(_, numbers)| numbers)
            .filter(|ep| is_regular(ep))
            .map(|ep| Some((*ep, *search.get(ep)?)))
            .collect::<Option<Vec<_>>>()?;
        n.are_the_searchs(&numbers, searched).then_some(search)
    });
    // A special is in no translation, so it keeps its number.
    let at_tmdb = |ep: Ep| match &translation {
        Some(search) => search.get(&ep).copied().unwrap_or(Some(ep)),
        None => Some(ep),
    };
    let files = named
        .into_iter()
        .map(|(file, numbers)| {
            let (episodes, written): (Vec<Ep>, Vec<Ep>) = numbers
                .iter()
                .filter_map(|&ep| Some((at_tmdb(ep)?, ep)))
                .unzip();
            let numbering = if episodes == numbers {
                FileNumbering::AsNamed
            } else if episodes.is_empty() {
                FileNumbering::NotInTmdb
            } else {
                FileNumbering::Translated
            };
            FileReading {
                path: file.path.clone(),
                bytes: file.bytes,
                episodes,
                written,
                numbering,
            }
        })
        .collect();
    Reading { files }
}

/// Reads `videos`, the files of one show in the release `info`, as [`read`] does, but each part of
/// them in a name group of its own ([`crate::placing::name_groups`]) apart from the rest: another
/// title's file, or one whose name gives no title, does not choose the numbering of the show's
/// titled files, nor they its. A file in no group is read with the others in none. With no
/// translation every file is read on its own anyway, so this is [`read`].
pub(crate) fn read_by_name_group(
    info: &TorrentInfo,
    videos: &[&TorrentFile],
    numbering: Option<&Numbering>,
    searched: Option<Ep>,
) -> Reading {
    if numbering.is_none() {
        return read(info, videos, None, searched);
    }
    let groups = crate::placing::name_groups(info);
    let group_of = |file: &TorrentFile| {
        groups
            .iter()
            .position(|group| group.iter().any(|&i| info.files[i].path == file.path))
    };
    let mut parts: Vec<(Option<usize>, Vec<&TorrentFile>)> = Vec::new();
    for &file in videos {
        let group = group_of(file);
        match parts.iter_mut().find(|(g, _)| *g == group) {
            Some((_, part)) => part.push(file),
            None => parts.push((group, vec![file])),
        }
    }
    let readings = parts
        .into_iter()
        .map(|(_, part)| read(info, &part, numbering, searched))
        .collect();
    Reading::joined(readings, videos)
}

impl Reading {
    /// One reading of the files the `parts` read apart, in the order of `listing`: a release whose
    /// names point to several titles, each group read in a numbering of its own.
    fn joined(parts: Vec<Reading>, listing: &[&TorrentFile]) -> Reading {
        let mut files: Vec<FileReading> = parts.into_iter().flat_map(|r| r.files).collect();
        files.sort_by_key(|f| listing.iter().position(|l| l.path == f.path));
        Reading { files }
    }

    /// The TMDB episodes of the file at `path`, in its name's order: none for a file that names
    /// none TMDB lists, or that was not read.
    pub fn episodes_of(&self, path: &str) -> &[Ep] {
        self.file(path).map_or(&[], |f| &f.episodes)
    }

    /// How the numbers in the name of the file at `path` were read.
    pub fn numbering_of(&self, path: &str) -> FileNumbering {
        self.file(path).map(|f| f.numbering).unwrap_or_default()
    }

    /// Every episode the files hold, as `(season, episode, file_path)` in their order, each once,
    /// from the first file that has it and is no clip about it ([`crate::selection::is_a_clip`]).
    /// Without a translation, and with files of about one size, this is what
    /// [`vfs::show_episode_files`] gives.
    ///
    /// The files are those of a listing. Whether an admin keeps one or placed it by a correction is
    /// not known here. That costs little: the caller sets a corrected file's own episodes beside
    /// these ([`crate::acquire::episode_files_as_corrected`]), nobody keeps a file of a release that
    /// is being fetched, and where one is taken for a clip a larger file of the episode is checked
    /// and gets the slot, which the scan then moves to the kept one.
    pub fn episode_files(&self) -> Vec<(u32, u32, String)> {
        use crate::selection::{is_a_clip, OnAnEpisode, SizePerEpisode};
        let each = || {
            let files = self.files.iter();
            files.flat_map(|f| f.episodes.iter().map(move |&ep| (ep, f)))
        };
        let on_it = |f: &FileReading| OnAnEpisode {
            size: SizePerEpisode::new(f.bytes, f.episodes.len()),
            listed: true,
            spared: false,
        };
        let mut of_each: HashMap<Ep, Vec<OnAnEpisode>> = HashMap::new();
        for (ep, f) in each() {
            of_each.entry(ep).or_default().push(on_it(f));
        }
        let mut seen = HashSet::new();
        each()
            .filter(|(ep, f)| !is_a_clip(on_it(f), of_each[ep].iter().copied()))
            .filter(|(ep, _)| seen.insert(*ep))
            .map(|((season, episode), f)| (season, episode, f.path.clone()))
            .collect()
    }

    /// The number the name of the file at `path` gives for its TMDB episode `placed`; `placed`
    /// itself for an episode the file does not have.
    pub fn as_written(&self, path: &str, placed: Ep) -> Ep {
        self.file(path)
            .and_then(|f| {
                let i = f.episodes.iter().position(|ep| *ep == placed)?;
                f.written.get(i).copied()
            })
            .unwrap_or(placed)
    }

    fn file(&self, path: &str) -> Option<&FileReading> {
        self.files.iter().find(|f| f.path == path)
    }
}

/// Translations the tests of every module share.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::{Ep, Numbering, NumberingRow};

    /// Money Heist: TMDB id 71446, IMDb id `tt6468322`.
    ///
    /// TMDB has three seasons of 15, 16 and 10 episodes, and the search has five of 13, 9, 8, 8 and
    /// 10. The search's seasons 1 and 2 are Netflix's cut of what TMDB lists as season 1, so none
    /// of their 22 episodes has a TMDB counterpart. Its S03E01..08 are TMDB's S02E01..08, its
    /// S04E01..08 are S02E09..16, and its S05E01..10 are S03E01..10.
    pub(crate) fn money_heist() -> Numbering {
        let season = |season: u32, episodes: u32, at_tmdb: Option<Ep>| {
            (1..=episodes).map(move |e| {
                let same = at_tmdb.map(|(s, first)| (s, first + e - 1));
                ((season, e), same)
            })
        };
        Numbering {
            search: season(1, 13, None)
                .chain(season(2, 9, None))
                .chain(season(3, 8, Some((2, 1))))
                .chain(season(4, 8, Some((2, 9))))
                .chain(season(5, 10, Some((3, 1))))
                .collect(),
            tmdb: [(1, 15), (2, 16), (3, 10)]
                .into_iter()
                .flat_map(|(s, episodes)| (1..=episodes).map(move |e| (s, e)))
                .collect(),
        }
    }

    /// A show of these episodes, each as (the search's number, TMDB's), the search's in order.
    pub(crate) fn of_pairs(pairs: &[(Ep, Ep)]) -> Numbering {
        Numbering {
            search: pairs.iter().map(|&(ep, same)| (ep, Some(same))).collect(),
            tmdb: pairs.iter().map(|&(_, same)| same).collect(),
        }
    }

    /// A show of these episodes of the search's, in order, each with the TMDB episode it is, or
    /// `None` for one TMDB does not list; TMDB lists the episodes named, in that order.
    pub(crate) fn of_search(pairs: &[(Ep, Option<Ep>)]) -> Numbering {
        Numbering {
            search: pairs.to_vec(),
            tmdb: pairs.iter().filter_map(|&(_, same)| same).collect(),
        }
    }

    /// A row whose translation `in_force` was read under `imdb_id`.
    pub(crate) fn row_in_force(imdb_id: &str, in_force: Numbering) -> NumberingRow {
        NumberingRow {
            imdb_id: imdb_id.into(),
            fetched_at: 1,
            read: Some(in_force.clone()),
            in_force: Some(in_force),
            problem: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::money_heist;
    use super::*;
    use crate::cinemeta::CinemetaEpisode;

    const MONEY_HEIST: u64 = 71446;

    fn show(tmdb_id: Option<u64>, episodes: &[(u32, u32, Option<u64>)]) -> CinemetaShow {
        CinemetaShow {
            tmdb_id,
            episodes: episodes
                .iter()
                .map(|&(season, episode, tmdb_episode_id)| CinemetaEpisode {
                    season,
                    episode,
                    tmdb_episode_id,
                })
                .collect(),
        }
    }

    fn listed(episodes: &[(u64, u32, u32)]) -> Vec<SeasonEpisode> {
        episodes
            .iter()
            .map(|&(id, season, episode)| SeasonEpisode {
                id,
                season,
                episode,
            })
            .collect()
    }

    fn numbering(search: &[(Ep, Option<Ep>)], tmdb: &[Ep]) -> Numbering {
        Numbering {
            search: search.to_vec(),
            tmdb: tmdb.to_vec(),
        }
    }

    /// Money Heist as TMDB lists it, with two specials. An episode's id is its season times 100
    /// plus its number.
    fn money_heist_at_tmdb() -> Vec<SeasonEpisode> {
        [(0, 2), (1, 15), (2, 16), (3, 10)]
            .into_iter()
            .flat_map(|(season, episodes)| {
                (1..=episodes).map(move |episode| SeasonEpisode {
                    id: u64::from(season * 100 + episode),
                    season,
                    episode,
                })
            })
            .collect()
    }

    /// Money Heist as Cinemeta lists it, with the ids of [`money_heist_at_tmdb`]. The 22 episodes
    /// of Netflix's cut carry ids TMDB does not list.
    fn money_heist_at_cinemeta() -> CinemetaShow {
        let season = |season: u32, episodes: u64, first_id: u64| {
            (0..episodes).map(move |i| (season, i as u32 + 1, Some(first_id + i)))
        };
        let episodes: Vec<_> = season(1, 13, 9001)
            .chain(season(2, 9, 9101))
            .chain(season(3, 8, 201))
            .chain(season(4, 8, 209))
            .chain(season(5, 10, 301))
            .chain([(0, 1, Some(1))])
            .collect();
        show(Some(MONEY_HEIST), &episodes)
    }

    fn release(paths: &[&str]) -> TorrentInfo {
        TorrentInfo {
            files: paths
                .iter()
                .enumerate()
                .map(|(i, path)| TorrentFile {
                    id: i as u32,
                    path: (*path).to_string(),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// A release with one file for each of `codes`, named as `S03E09.mkv`.
    fn release_of(codes: &[Ep]) -> TorrentInfo {
        let names: Vec<String> = codes.iter().map(|&ep| file_name(ep)).collect();
        release(&names.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn file_name((season, episode): Ep) -> String {
        format!("Show.S{season:02}E{episode:02}.mkv")
    }

    fn season(season: u32, episodes: std::ops::RangeInclusive<u32>) -> Vec<Ep> {
        episodes.map(|e| (season, e)).collect()
    }

    fn read_all(
        info: &TorrentInfo,
        numbering: Option<&Numbering>,
        searched: Option<Ep>,
    ) -> Reading {
        read(info, &vfs::emittable_video_files(info), numbering, searched)
    }

    /// The reading of a release with one file for each of `codes`: each file's episodes and how
    /// they were read.
    fn read_codes(codes: &[Ep], searched: Option<Ep>) -> Vec<(Vec<Ep>, FileNumbering)> {
        let reading = read_all(&release_of(codes), Some(&money_heist()), searched);
        codes
            .iter()
            .map(|&code| {
                let path = file_name(code);
                (
                    reading.episodes_of(&path).to_vec(),
                    reading.numbering_of(&path),
                )
            })
            .collect()
    }

    /// What [`read_codes`] gives for files that each have the one episode of `episodes`.
    fn each(episodes: &[Ep], numbering: FileNumbering) -> Vec<(Vec<Ep>, FileNumbering)> {
        episodes.iter().map(|&ep| (vec![ep], numbering)).collect()
    }

    /// A coded file in a directory of extras has the episodes no file outside one is coded for,
    /// each on its own, and in a folder of extras that holds every file each keeps its code.
    #[test]
    fn a_file_among_extras_has_only_the_episodes_no_other_file_is_coded_for() {
        let paths = [
            "Show/Deleted.Scenes/Clip - S01E01.mkv",
            "Show/Show.S01E01.mkv",
            "Show/Extras/Show.S01E01E02.mkv",
        ];
        let reading = read_all(&release(&paths), None, None);
        let episodes = paths.map(|path| reading.episodes_of(path));
        let [clip, own, misplaced]: [&[Ep]; 3] = [&[], &[(1, 1)], &[(1, 2)]];
        assert_eq!(episodes, [clip, own, misplaced]);
        for path in ["Extras/Extras.S01E01.mkv", "Extras/Extras.S01E02.mkv"] {
            let both = ["Extras/Extras.S01E01.mkv", "Extras/Extras.S01E02.mkv"];
            let reading = read_all(&release(&both), None, None);
            assert_eq!(reading.episodes_of(path).len(), 1, "{path}");
        }
    }

    /// The order of the two lists is no part of the translation, so a list that comes in another
    /// order is no change.
    #[test]
    fn draw_gives_money_heists_translation() {
        let (mut show, mut tmdb) = (money_heist_at_cinemeta(), money_heist_at_tmdb());
        assert_eq!(
            draw(&show, MONEY_HEIST, &tmdb),
            Drawn::Differs(money_heist())
        );
        show.episodes.reverse();
        tmdb.reverse();
        assert_eq!(
            draw(&show, MONEY_HEIST, &tmdb),
            Drawn::Differs(money_heist())
        );
    }

    #[test]
    fn draw_refuses_one_tmdb_episode_named_twice() {
        let tmdb = listed(&[(11, 1, 1), (12, 1, 2), (13, 1, 3)]);
        let twice = Drawn::Unusable(Problem::SameEpisodeTwice);
        let two_numbers = show(
            None,
            &[(1, 1, Some(11)), (2, 1, Some(12)), (2, 2, Some(12))],
        );
        assert_eq!(draw(&two_numbers, 7, &tmdb), twice);
        let one_number = show(None, &[(2, 1, Some(11)), (2, 1, Some(12))]);
        assert_eq!(draw(&one_number, 7, &tmdb), twice);

        // One episode listed twice over, or a second time with an id TMDB lacks, is still one.
        let repeated = show(
            None,
            &[
                (2, 1, Some(99)),
                (2, 1, Some(11)),
                (2, 1, Some(11)),
                (2, 1, None),
            ],
        );
        assert_eq!(
            draw(&repeated, 7, &tmdb),
            Drawn::Differs(numbering(
                &[((2, 1), Some((1, 1)))],
                &[(1, 1), (1, 2), (1, 3)]
            ))
        );
    }

    /// A record that names no show is taken for the one asked for.
    #[test]
    fn draw_refuses_a_record_of_another_show() {
        let mut show = money_heist_at_cinemeta();
        let tmdb = money_heist_at_tmdb();
        show.tmdb_id = Some(1396);
        assert_eq!(
            draw(&show, MONEY_HEIST, &tmdb),
            Drawn::Unusable(Problem::AnotherShow(1396))
        );
        show.tmdb_id = None;
        assert_eq!(
            draw(&show, MONEY_HEIST, &tmdb),
            Drawn::Differs(money_heist())
        );
    }

    /// The search's own special says nothing of the numbering, so one that matches is no match.
    #[test]
    fn draw_refuses_a_list_where_nothing_matches() {
        let tmdb = listed(&[(1, 0, 1), (11, 1, 1), (12, 1, 2)]);
        let nothing = Drawn::Unusable(Problem::NothingMatches);
        for episodes in [
            &[][..],
            &[(1, 1, None), (1, 2, None)],
            &[(1, 1, Some(91)), (2, 1, Some(92))],
            &[(0, 1, Some(1)), (2, 1, None)],
        ] {
            assert_eq!(
                draw(&show(None, episodes), 7, &tmdb),
                nothing,
                "{episodes:?}"
            );
        }
        assert_eq!(draw(&show(None, &[(1, 1, Some(11))]), 7, &[]), nothing);
    }

    #[test]
    fn a_stale_id_in_a_show_numbered_alike_changes_nothing() {
        let tmdb = listed(&[(11, 1, 1), (12, 1, 2), (21, 2, 1)]);
        let stale = show(
            Some(7),
            &[
                (1, 1, Some(11)),
                (1, 2, Some(99)),
                (2, 1, Some(21)),
                (2, 2, None),
            ],
        );
        assert_eq!(draw(&stale, 7, &tmdb), Drawn::Alike);
    }

    #[test]
    fn an_episode_tmdb_calls_a_special_maps_to_the_special() {
        let tmdb = listed(&[(5, 0, 5), (11, 1, 1), (12, 1, 2)]);
        let show = show(None, &[(1, 1, Some(11)), (1, 2, Some(5)), (1, 3, Some(12))]);
        let Drawn::Differs(numbering) = draw(&show, 7, &tmdb) else {
            panic!("not a translation");
        };
        assert_eq!(numbering.asked_as((0, 5)), (1, 2));
        assert!(numbering.has_counterpart((0, 5)));
        let info = release_of(&[(1, 1), (1, 2), (1, 3)]);
        assert_eq!(
            read_all(&info, Some(&numbering), None).episode_files(),
            vec![
                (1, 1, file_name((1, 1))),
                (0, 5, file_name((1, 2))),
                (1, 2, file_name((1, 3))),
            ]
        );
        // The special beside a season is no second season.
        assert_eq!(numbering.named_seasons(1, 1, None), NamedSeasons::Whole(1));
    }

    /// A special of the search's that TMDB lists as an episode is left out, so it neither
    /// translates nor makes a translation inconsistent, and a special TMDB adds changes nothing.
    #[test]
    fn specials_are_no_part_of_a_translation() {
        let (mut show, mut tmdb) = (money_heist_at_cinemeta(), money_heist_at_tmdb());
        show.episodes.push(CinemetaEpisode {
            season: 0,
            episode: 2,
            tmdb_episode_id: Some(201),
        });
        tmdb.push(SeasonEpisode {
            id: 3,
            season: 0,
            episode: 3,
        });
        assert_eq!(
            draw(&show, MONEY_HEIST, &tmdb),
            Drawn::Differs(money_heist())
        );
        assert_eq!(money_heist().asked_as((0, 1)), (0, 1));
    }

    /// Specials are not counted, nor a season with no episode yet, and an episode listed twice
    /// counts once.
    #[test]
    fn same_counts_compares_the_seasons_from_1_up() {
        let show = show(
            None,
            &[
                (0, 1, None),
                (1, 1, None),
                (1, 2, None),
                (1, 2, None),
                (2, 1, None),
            ],
        );
        assert!(same_counts(&show, &[(1, 2), (2, 1)]));
        assert!(same_counts(&show, &[(3, 0), (2, 1), (1, 2), (0, 9)]));
        assert!(!same_counts(&show, &[(1, 2), (2, 2)]));
        assert!(!same_counts(&show, &[(1, 2)]));
        assert!(!same_counts(&show, &[(1, 2), (2, 1), (3, 1)]));
        assert!(!same_counts(
            &money_heist_at_cinemeta(),
            &[(1, 15), (2, 16), (3, 10)]
        ));
    }

    #[test]
    fn asked_as_gives_the_searchs_number() {
        let numbering = money_heist();
        for (ep, asked) in [
            ((3, 9), (5, 9)),
            ((2, 1), (3, 1)),
            ((2, 9), (4, 1)),
            // Neither has a counterpart: the first is of the other cut, the second is unknown.
            ((1, 14), (1, 14)),
            ((4, 1), (4, 1)),
        ] {
            assert_eq!(numbering.asked_as(ep), asked, "{ep:?}");
            assert_eq!(numbering.has_counterpart(ep), ep != asked, "{ep:?}");
        }
    }

    #[test]
    fn one_search_season_is_false_for_a_season_the_search_splits() {
        let numbering = money_heist();
        assert!(numbering.one_search_season(3));
        assert!(!numbering.one_search_season(2));
        // None of its episodes has a counterpart.
        assert!(numbering.one_search_season(1));
    }

    #[test]
    fn named_seasons_gives_tmdbs_seasons() {
        use NamedSeasons::{NotInTmdb, PartOf, Several, Whole};
        let numbering = money_heist();
        let found_by = Some((2, 1));
        for (first, last, searched, expected) in [
            (3, 4, found_by, Whole(2)),
            (3, 3, found_by, PartOf(2)),
            (4, 4, None, PartOf(2)),
            (5, 5, found_by, Whole(3)),
            (4, 5, found_by, Several(2, 3)),
            (3, 5, found_by, Several(2, 3)),
            // The other cut's seasons are seasons of their own, which TMDB does not have.
            (1, 5, found_by, Several(1, 3)),
            (1, 2, found_by, Several(1, 2)),
            // One of them alone holds nothing of the TMDB season of its number.
            (1, 1, Some((3, 1)), NotInTmdb(1)),
            (2, 2, Some((3, 1)), NotInTmdb(2)),
            (2, 2, None, NotInTmdb(2)),
            // TMDB's season 2 and the other cut's: one number for two seasons, so the name's stay.
            (2, 3, found_by, Several(2, 3)),
            // Found by a number of TMDB's, so the name's seasons are TMDB's.
            (1, 1, Some((1, 1)), Whole(1)),
            (2, 2, Some((1, 1)), Whole(2)),
            (3, 3, Some((1, 1)), Whole(3)),
            (1, 3, Some((1, 1)), Several(1, 3)),
            // TMDB has no season 4 or 5, so the name is in the search's numbering all the same.
            (5, 5, Some((1, 1)), Whole(3)),
            (3, 4, Some((1, 1)), Whole(2)),
            (1, 5, Some((1, 1)), Several(1, 3)),
            // The search has no season 6.
            (6, 6, found_by, Whole(6)),
            (1, 6, found_by, Several(1, 6)),
            (1, 6, Some((1, 1)), Several(1, 6)),
            // The specials keep their number.
            (0, 0, found_by, Whole(0)),
            (0, 5, found_by, Several(0, 3)),
        ] {
            assert_eq!(
                numbering.named_seasons(first, last, searched),
                expected,
                "S{first:02}-S{last:02} found by {searched:?}"
            );
        }
    }

    /// One of the search's seasons can be two of TMDB's.
    #[test]
    fn one_named_season_can_be_several() {
        let numbering = numbering(
            &[((1, 1), Some((1, 1))), ((1, 2), Some((2, 1)))],
            &[(1, 1), (2, 1)],
        );
        assert_eq!(
            numbering.named_seasons(1, 1, None),
            NamedSeasons::Several(1, 2)
        );
        // TMDB alone has a season 2.
        assert_eq!(numbering.named_seasons(2, 2, None), NamedSeasons::Whole(2));
    }

    #[test]
    fn a_pack_in_the_searchs_numbering_is_translated() {
        assert_eq!(
            read_codes(&season(3, 1..=8), Some((2, 1))),
            each(&season(2, 1..=8), FileNumbering::Translated)
        );
        // Parts 3 to 5 in one release, added directly.
        let parts = [season(3, 1..=8), season(4, 1..=8), season(5, 1..=10)].concat();
        let episodes = [season(2, 1..=16), season(3, 1..=10)].concat();
        assert_eq!(
            read_codes(&parts, None),
            each(&episodes, FileNumbering::Translated)
        );
    }

    #[test]
    fn a_file_the_search_has_and_tmdb_lacks_has_no_episode() {
        let none = (vec![], FileNumbering::NotInTmdb);
        assert_eq!(read_codes(&[(2, 1)], Some((2, 1))), vec![none.clone()]);
        // Beside files that have one.
        assert_eq!(
            read_codes(&[(2, 9), (3, 1)], None),
            vec![none, (vec![(2, 1)], FileNumbering::Translated)]
        );
    }

    #[test]
    fn a_release_found_by_a_number_of_tmdbs_stays_as_named() {
        assert_eq!(
            read_codes(&[(1, 1)], Some((1, 1))),
            each(&[(1, 1)], FileNumbering::AsNamed)
        );
        // Its other files too, while both numberings have every number in it.
        assert_eq!(
            read_codes(&[(1, 1), (3, 1)], Some((1, 1))),
            each(&[(1, 1), (3, 1)], FileNumbering::AsNamed)
        );
    }

    /// A complete set fetched for S01E01, which the search has no counterpart of. TMDB has no
    /// seasons 4 and 5, so the names are the search's, and its part 3 is not taken for part 5.
    #[test]
    fn a_set_with_an_episode_tmdb_lacks_is_translated_whatever_it_was_fetched_for() {
        let unlisted = [season(1, 1..=13), season(2, 1..=9)].concat();
        let set = [
            unlisted.clone(),
            season(3, 1..=8),
            season(4, 1..=8),
            season(5, 1..=10),
        ]
        .concat();
        let expected = [
            vec![(vec![], FileNumbering::NotInTmdb); unlisted.len()],
            each(&season(2, 1..=16), FileNumbering::Translated),
            each(&season(3, 1..=10), FileNumbering::Translated),
        ]
        .concat();
        for searched in [Some((1, 1)), Some((2, 1)), None] {
            assert_eq!(read_codes(&set, searched), expected, "{searched:?}");
        }
    }

    /// The numbers in the names come before what the release was fetched for, and an episode TMDB
    /// lacks decides only when the search has every number.
    #[test]
    fn a_number_the_search_lacks_outweighs_one_tmdb_lacks() {
        for codes in [
            // TMDB alone has S01E14, and the search alone S04E01.
            vec![(1, 14), (4, 1)],
            // Neither has S06E01.
            vec![(4, 1), (6, 1)],
        ] {
            for searched in [Some((1, 1)), Some((2, 1)), None] {
                assert_eq!(
                    read_codes(&codes, searched),
                    each(&codes, FileNumbering::AsNamed),
                    "{codes:?} {searched:?}"
                );
            }
        }
    }

    /// Each file of `codes` read as named in a release fetched for `searched`.
    fn assert_as_named(numbering: &Numbering, codes: &[Ep], searched: Ep) {
        let reading = read_all(&release_of(codes), Some(numbering), Some(searched));
        for &code in codes {
            let path = file_name(code);
            assert_eq!(reading.episodes_of(&path), [code]);
            assert_eq!(reading.numbering_of(&path), FileNumbering::AsNamed);
        }
    }

    /// A pack of the search's cut of a season, which has more episodes than TMDB's. No file of it
    /// has another number at TMDB, so it fills TMDB's episodes of the same numbers.
    #[test]
    fn a_pack_of_a_longer_cut_stays_as_named() {
        let (mut search, mut tmdb) = (Vec::new(), Vec::new());
        search.extend(season(1, 1..=13).into_iter().map(|ep| (ep, None)));
        search.extend((1..=4).map(|e| ((2, e), Some((2, e)))));
        search.extend((1..=4).map(|e| ((3, e), Some((2, e + 4)))));
        tmdb.extend(season(1, 1..=10));
        tmdb.extend(season(2, 1..=8));
        let numbering = numbering(&search, &tmdb);
        assert_as_named(&numbering, &season(1, 1..=13), (1, 1));
        let found_by = Some((1, 1));
        assert_eq!(
            numbering.named_seasons(1, 1, found_by),
            NamedSeasons::Whole(1)
        );
        // Seasons 2 and 3 are TMDB's season 2, whose second half a set would move.
        assert_eq!(
            numbering.named_seasons(2, 3, found_by),
            NamedSeasons::Whole(2)
        );
    }

    /// A season numbered alike but for a stale id and an episode TMDB does not have yet, in a show
    /// another season of which is numbered differently.
    #[test]
    fn a_stale_id_does_not_take_an_episode_from_its_pack() {
        let mut search = vec![((1, 1), Some((1, 1))), ((2, 1), Some((1, 2)))];
        search.extend(season(3, 1..=10).into_iter().map(|ep| {
            let same = (ep != (3, 5) && ep != (3, 10)).then_some(ep);
            (ep, same)
        }));
        let tmdb = [vec![(1, 1), (1, 2)], season(3, 1..=9)].concat();
        assert_as_named(&numbering(&search, &tmdb), &season(3, 1..=10), (3, 5));
    }

    /// TMDB has the season a name gives, though not every episode the search has in it: the name
    /// is read as the files are.
    #[test]
    fn a_season_tmdb_has_in_part_is_read_as_its_files_are() {
        let numbering = numbering(
            &[
                ((1, 1), None),
                ((2, 1), Some((1, 2))),
                ((2, 2), Some((2, 1))),
            ],
            &[(1, 1), (1, 2), (2, 1)],
        );
        let reading = read_all(
            &release_of(&[(2, 1), (2, 2)]),
            Some(&numbering),
            Some((1, 1)),
        );
        assert_eq!(reading.episodes_of(&file_name((2, 1))), [(1, 2)]);
        assert_eq!(reading.episodes_of(&file_name((2, 2))), [(2, 1)]);
        assert_eq!(
            numbering.named_seasons(2, 2, Some((1, 1))),
            NamedSeasons::Several(1, 2)
        );
    }

    #[test]
    fn a_release_with_an_episode_the_search_lacks_stays_as_named() {
        for codes in [
            // TMDB has S01E14 and S01E15, and S03E09; the search has neither.
            season(1, 1..=15),
            season(3, 1..=9),
            // In neither numbering.
            vec![(5, 11)],
            vec![(5, 10), (5, 11)],
        ] {
            assert_eq!(
                read_codes(&codes, Some((2, 1))),
                each(&codes, FileNumbering::AsNamed),
                "{codes:?}"
            );
        }
    }

    #[test]
    fn a_special_does_not_choose_the_numbering() {
        let codes = [season(3, 1..=8), vec![(0, 1)]].concat();
        let expected = [
            each(&season(2, 1..=8), FileNumbering::Translated),
            each(&[(0, 1)], FileNumbering::AsNamed),
        ]
        .concat();
        assert_eq!(read_codes(&codes, Some((2, 1))), expected);
        // Nor does the search for one, which has the same number in both.
        assert_eq!(read_codes(&codes, Some((0, 1))), expected);
    }

    #[test]
    fn a_file_of_two_episodes_takes_those_tmdb_has() {
        let numbering = numbering(
            &[
                ((1, 1), None),
                ((1, 2), Some((1, 1))),
                ((1, 3), Some((1, 2))),
                ((1, 4), Some((2, 1))),
            ],
            &[(1, 1), (1, 2), (2, 1)],
        );
        let (lacking, split) = ("Show.S01E01E02.mkv", "Show.S01E03E04.mkv");
        let reading = read_all(&release(&[lacking, split]), Some(&numbering), None);
        assert_eq!(reading.episodes_of(lacking), [(1, 1)]);
        assert_eq!(reading.numbering_of(lacking), FileNumbering::Translated);
        assert_eq!(reading.as_written(lacking, (1, 1)), (1, 2));
        // Two episodes in two of TMDB's seasons.
        assert_eq!(reading.episodes_of(split), [(1, 2), (2, 1)]);
        assert_eq!(reading.numbering_of(split), FileNumbering::Translated);
    }

    /// A file whose numbers are the same in both numberings needs no other name in the tree.
    #[test]
    fn a_number_that_is_the_same_in_both_is_as_named() {
        let numbering = numbering(
            &[
                ((1, 1), Some((1, 1))),
                ((1, 2), None),
                ((2, 1), Some((1, 2))),
            ],
            &[(1, 1), (1, 2)],
        );
        let (same, moved, both) = (
            "Show.S01E01.mkv",
            "Show.S02E01.mkv",
            "Show.S01E01E02.Cut.mkv",
        );
        let reading = read_all(&release(&[same, moved, both]), Some(&numbering), None);
        assert_eq!(reading.episodes_of(same), [(1, 1)]);
        assert_eq!(reading.numbering_of(same), FileNumbering::AsNamed);
        assert_eq!(reading.episodes_of(moved), [(1, 2)]);
        assert_eq!(reading.numbering_of(moved), FileNumbering::Translated);
        // Its name gives an episode it does not have.
        assert_eq!(reading.episodes_of(both), [(1, 1)]);
        assert_eq!(reading.numbering_of(both), FileNumbering::Translated);
    }

    /// The number of a file with no code is the one its name and folder give
    /// (`vfs::codeless_episode_files`), and a file that names no episode chooses nothing.
    #[test]
    fn a_file_with_no_code_is_read_too() {
        let (ninth, recap) = ("Show/Season 05/E09 - End.mkv", "Show/Season 05/Recap.mkv");
        let reading = read_all(&release(&[ninth, recap]), Some(&money_heist()), None);
        assert_eq!(reading.episodes_of(ninth), [(3, 9)]);
        assert_eq!(reading.numbering_of(ninth), FileNumbering::Translated);
        assert_eq!(reading.as_written(ninth, (3, 9)), (5, 9));
        assert_eq!(reading.episodes_of(recap), []);
        assert_eq!(reading.numbering_of(recap), FileNumbering::AsNamed);
        assert_eq!(reading.episode_files(), vec![(3, 9, ninth.to_string())]);
    }

    /// Only the given files are read, so one of another show does not choose the numbering.
    #[test]
    fn a_file_left_out_chooses_nothing() {
        let info = release_of(&[(5, 1), (7, 1)]);
        let reading = read(&info, &[&info.files[0]], Some(&money_heist()), None);
        assert_eq!(reading.episode_files(), vec![(3, 1, file_name((5, 1)))]);
        // A file the reading does not have has no episode.
        assert_eq!(reading.episodes_of(&file_name((7, 1))), []);
        assert_eq!(
            reading.numbering_of(&file_name((7, 1))),
            FileNumbering::AsNamed
        );
    }

    #[test]
    fn as_written_gives_the_number_in_the_name() {
        let numbering = money_heist();
        let reading = read_all(&release(&["S05E09.mkv"]), Some(&numbering), Some((3, 9)));
        assert_eq!(reading.episodes_of("S05E09.mkv"), [(3, 9)]);
        assert_eq!(reading.as_written("S05E09.mkv", (3, 9)), (5, 9));
        // An episode the file does not have, and a file the reading does not have.
        assert_eq!(reading.as_written("S05E09.mkv", (3, 8)), (3, 8));
        assert_eq!(reading.as_written("S05E10.mkv", (3, 9)), (3, 9));

        let reading = read_all(&release(&["S01E01.mkv"]), Some(&numbering), Some((1, 1)));
        assert_eq!(reading.as_written("S01E01.mkv", (1, 1)), (1, 1));
    }

    /// Two files of one episode: the first has it, as in `vfs::show_episode_files`.
    #[test]
    fn an_episode_is_given_once() {
        let (a, b) = ("A/Show.S05E01.mkv", "B/Show.S05E01.mkv");
        let reading = read_all(&release(&[a, b]), Some(&money_heist()), None);
        assert_eq!(reading.episode_files(), vec![(3, 1, a.to_string())]);
        assert_eq!(reading.episodes_of(b), [(3, 1)]);
    }

    /// Ruling 119 of the points plan: a clip listed before the episode it is about is not the file
    /// that has it, so no fetch or upgrade checks a release by the clip or puts a slot on it.
    #[test]
    fn a_clip_listed_first_does_not_have_the_episode() {
        let (clip, episode) = ("S01E01.Inside.the.Episode.mkv", "S01E01.mkv");
        for (bytes, has_it) in [(120_000_000, episode), (500_000_000, clip)] {
            let mut info = release(&[clip, episode, "S01E02.mkv"]);
            info.files[0].bytes = bytes;
            assert_eq!(
                read_all(&info, None, None).episode_files(),
                [(1, 1, has_it.to_string()), (1, 2, "S01E02.mkv".to_string())]
            );
        }
    }

    /// Ruling 125 of the points plan: what tells a clip is the size for each episode a file carries,
    /// and a size of 0 says nothing.
    #[test]
    fn a_file_is_measured_by_what_it_holds_of_an_episode() {
        let (all, single) = ("S01E01E02E03E04E05.mkv", "S01E01.mkv");
        for (listed, has_it) in [
            ([(single, 900), (all, 4_000)], single),
            ([(single, 100), (all, 4_000)], all),
            ([(single, 0), (all, 4_000)], single),
            ([(single, 100), (all, 0)], single),
        ] {
            let mut info = release(&listed.map(|(path, _)| path));
            for (file, (_, mb)) in info.files.iter_mut().zip(listed) {
                file.bytes = mb * 1_000_000;
            }
            let files = read_all(&info, None, None).episode_files();
            let first = files.iter().find(|(_, e, _)| *e == 1).unwrap();
            assert_eq!(first.2, has_it, "{listed:?}");
        }
    }

    /// The listings are those the tests of `vfs.rs` and `placing.rs` map to episodes.
    #[test]
    fn with_no_numbering_a_release_reads_as_before() {
        for (paths, count) in [
            (
                &[
                    "Some Show - 409 - A Title.mkv",
                    "Some Show - 410 - Another.mkv",
                ][..],
                2,
            ),
            (&["Show.S01E01E02.1080p.mkv"], 2),
            (
                &[
                    "A/Show.S01E01.mkv",
                    "B/Show.S01E01.mkv",
                    "A/Show.S01E02E03.mkv",
                    "B/Show.S01E03.mkv",
                ],
                3,
            ),
            (
                &[
                    "[Group] Show (Season 1-2) [1080p]/[Group] Show - 13.mkv",
                    "[Group] Show (Season 1-2) [1080p]/[Group] Show - 14.mkv",
                ],
                0,
            ),
            (&["Doc/Some.Doc.1of2.mkv", "Doc/Some.Doc.2of2.mkv"], 2),
            (&["Doc/Some.Doc.1of2.mkv", "Doc/Some.Doc.2of3.mkv"], 0),
            (
                &[
                    "Show.S04/Season 04/E09 - The Reunion.mkv",
                    "Show.S04/Season 04/E10 - The Return.mkv",
                ],
                2,
            ),
            (&["[SubsPlease] Some Show - 12 (1080p) [8A1F33C2].mkv"], 1),
            // A file with no code before, between and after coded ones, and one that names none.
            (
                &[
                    "Show.S04/E09 - The Reunion.mkv",
                    "Show.S04/Show.S04E01E02.mkv",
                    "Show.S04/E03 - Third.mkv",
                    "Show.S04/Show.S04E02.mkv",
                    "Show.S04/Show.S04.Recap.mkv",
                    "Show.S04/Show.S04.nfo",
                    "Show.S04/Show.S00E01.mkv",
                ],
                5,
            ),
            // A code-less file of an episode a coded one has maps nothing.
            (&["Show.S04/E01 - First.mkv", "Show.S04/Show.S04E01.mkv"], 1),
            (&[], 0),
        ] {
            let mut info = release(paths);
            let reading = read_all(&info, None, Some((1, 1)));
            let files = reading.episode_files();
            assert_eq!(files, vfs::show_episode_files(&info), "{paths:?}");
            assert_eq!(files.len(), count, "{paths:?}");
            for path in paths {
                assert_eq!(reading.numbering_of(path), FileNumbering::AsNamed, "{path}");
            }

            // An unselected file is none of the release's.
            if let Some(first) = info.files.first_mut() {
                first.selected = 0;
            }
            assert_eq!(
                read_all(&info, None, None).episode_files(),
                vfs::show_episode_files(&info),
                "{paths:?} without the first"
            );
        }
    }
}
