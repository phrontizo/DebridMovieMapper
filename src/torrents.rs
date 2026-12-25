//! The record of a torrent: how it arrived, the titles it holds and what each of its video files
//! is a copy of, with the view of a torrent as one title's copy (`TorrentRecord::copy_of`).

use crate::numbering::{Ep, FileNumbering};
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::store::{AcquireRequest, OwnedStatus};
use crate::tasks::media_type_of;
use crate::vfs::{MediaMetadata, MediaType};
use serde::{Deserialize, Serialize};

/// How a copy came to be in the account: DMM fetched it, or somebody added it directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// DMM fetched it for a title on a list, or replaced a copy of such a title.
    Fetched,
    /// A user added it to the debrid account without DMM, and the account mirror recorded it.
    AddedDirectly,
}

/// A title, by its kind and TMDB id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleRef {
    pub kind: MediaKind,
    pub tmdb_id: u64,
}

/// A title a torrent holds, with what the tree and the engines need of it (rule 8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldTitle {
    pub kind: MediaKind,
    pub tmdb_id: u64,
    pub title: String,
    pub year: Option<String>,
    /// Empty when not known.
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub original_language: Option<String>,
    /// TMDB's spoken languages, as on [`AcquireRequest::spoken_languages`]: `None` until they have
    /// been fetched.
    #[serde(default)]
    pub spoken_languages: Option<Vec<String>>,
}

/// The title, and for a show the episode, DMM fetched the torrent for (rule 6). For a torrent added
/// directly, only the episode a stored request named: an item an earlier build stored for an
/// account move names one, so that `observe` checks a pack by the file of its first episode.
/// Whether DMM fetched a torrent is read from [`TorrentRecord::origin`], never from this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedFor {
    pub kind: MediaKind,
    pub tmdb_id: u64,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

impl FetchedFor {
    /// The episode of the show `tmdb_id` it names: the one the release was searched by, which its
    /// file names are read against (`numbering::read`). `None` for another title, or no episode.
    pub fn episode_of(&self, tmdb_id: u64) -> Option<Ep> {
        (self.kind == MediaKind::Series && self.tmdb_id == tmdb_id)
            .then(|| self.season.zip(self.episode))
            .flatten()
    }
}

/// What one video file of a torrent is a copy of (rule 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Placement {
    /// A copy of a film.
    Film { tmdb_id: u64 },
    /// A copy of one or more episodes of a show, as `(season, episode)`; never empty.
    Episodes {
        tmdb_id: u64,
        episodes: Vec<(u32, u32)>,
    },
    /// A copy of nothing. `beside` names the title it is shown with when it belongs to one: a
    /// smaller file of a film (rule 11), or a show's file that maps to no episode (rule 12).
    Nothing {
        #[serde(default)]
        beside: Option<TitleRef>,
    },
}

impl Placement {
    /// The title the file is a copy of; `None` for a copy of nothing, as a placement on no episode
    /// is too.
    pub fn title(&self) -> Option<TitleRef> {
        match self {
            Placement::Film { tmdb_id } => Some(TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: *tmdb_id,
            }),
            Placement::Episodes { tmdb_id, episodes } => {
                (!episodes.is_empty()).then_some(TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: *tmdb_id,
                })
            }
            Placement::Nothing { .. } => None,
        }
    }
}

/// One video file of a torrent: a file that can be shown (`vfs::emittable_video_files`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    /// The file's path inside the torrent, as the debrid service lists it.
    pub path: String,
    pub bytes: u64,
    pub placement: Placement,
    /// The quality of this file as a copy (rule 4); `None` when not known.
    #[serde(default)]
    pub quality: Option<QualitySummary>,
    /// How the numbers in the file's name were read: as they are, or in a show's translation
    /// (`numbering::read`). A row written before translations has none, and reads as named.
    #[serde(default, skip_serializing_if = "FileNumbering::is_as_named")]
    pub numbering: FileNumbering,
}

/// The video files of a torrent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Files {
    /// Not read yet: what the torrent is taken to supply of its one title meanwhile (rules 6 and
    /// 50).
    Unread {
        #[serde(default)]
        episodes: Vec<(u32, u32)>,
        #[serde(default)]
        quality: Option<QualitySummary>,
    },
    /// Read and placed, in the order the debrid service lists them.
    Read(Vec<FileRecord>),
}

/// The record of one torrent in the library, kept under its hash (rule 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentRecord {
    pub origin: Origin,
    /// When the record was written (unix seconds): when the torrent was last added, which the
    /// checks of an add time from.
    pub added_at: u64,
    /// When the record was first written, kept when a lapsed re-add, an account move or the
    /// account mirror writes it again with a new `added_at` ([`Self::written_again`]). A new
    /// fetch's record goes through the same call, so it carries the time `acquire` began, a little
    /// before the record was written. `None` on a record no such writer wrote, and on one written
    /// before the field existed; [`Self::in_library_since`] reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_written: Option<u64>,
    /// `Pending` until `observe` settles the torrent.
    pub status: OwnedStatus,
    /// What DMM fetched the torrent for, kept once it has settled. For a torrent added directly,
    /// only the episode a stored request named (an item an earlier build stored for an account move
    /// names one). Whether DMM fetched the torrent is read from `origin`, never from this field.
    #[serde(default)]
    pub fetched_for: Option<FetchedFor>,
    /// The torrent is shown and counts for nothing (rule 7): no rule fetches less because of it,
    /// and none removes it.
    #[serde(default)]
    pub shown_only: bool,
    /// The titles it holds (rule 5).
    #[serde(default)]
    pub titles: Vec<HeldTitle>,
    pub files: Files,
    /// The status of the lapsed record `acquire` wrote again when it added the torrent back,
    /// while the copy is `Pending`; `None` otherwise. The listing may have missed a torrent the
    /// account still holds, so `observe` never sets such a torrent aside as a set, and settles one
    /// added directly that was `Verified` without checking it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub re_added: Option<OwnedStatus>,
}

/// A torrent as one title's copy (rule 5): the view [`TorrentRecord::copy_of`] gives of a record,
/// which the store's per-copy reads ([`crate::store::Store::all_copies`]) return. It is not
/// stored: [`TorrentRecord::single_title`] makes the record of a torrent that holds the one title
/// a copy names, with its files unread.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TitleCopy {
    pub request: AcquireRequest,
    pub origin: Origin,
    pub added_at: u64,
    pub status: OwnedStatus,
    /// (season, episode) pairs this hash supplies. Single-episode ⇒ one pair; season pack ⇒ the
    /// full set; movie ⇒ empty. Written by `observe` (from the resolved files) and by the upgrade
    /// engine's `record_staged`, and given by the episodes the scan places a torrent's files on;
    /// a `Pending` acquisition lists only the requested
    /// episode until `observe` records the full set. The union across a show's hashes is the
    /// show's owned-episode set (kills season-pack churn). On a SHOW record an EMPTY set means
    /// coverage UNKNOWN, not "supplies nothing": a mirror record whose file names `parse_se_all`
    /// could not decode. `acquire::supplies_request` treats such a copy as covering, dedup never
    /// removes it, and the scan places its files once it reads them. A record whose files are
    /// read gives the episodes its files are placed on, sorted. One that lost its episodes
    /// ([`TorrentRecord::lost_its_episodes`]) has none either, and covers nothing.
    #[serde(default)]
    pub provides: Vec<(u32, u32)>,
    /// Quality snapshot of the chosen release, for upgrade comparison. `None` on pre-SP3 records and
    /// on account-mirror records written before quality capture or for an over-ceiling file (both
    /// re-derived by `tasks::backfill_owned_quality`). Earlier builds also wrote `None` for a mirror
    /// record whose torrent listed no video file; `tasks::record_mirror_owned` now drops such a
    /// record (`Verified`, added directly, its files unread with no episodes) and doesn't mirror the
    /// torrent until its files are back. A record left `None` because its torrent has no video file
    /// to re-derive from (e.g. an older show record with `provides`) ranks unknown-lowest.
    #[serde(default)]
    pub quality: Option<QualitySummary>,
}

/// What placing a torrent's files gives: the titles and the placed files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    pub titles: Vec<HeldTitle>,
    pub files: Vec<FileRecord>,
}

impl HeldTitle {
    /// The title a request names, with its IMDB id and languages.
    pub fn from_request(req: &AcquireRequest) -> HeldTitle {
        HeldTitle {
            kind: req.kind,
            tmdb_id: req.tmdb_id,
            title: req.metadata.title.clone(),
            year: req.metadata.year.clone(),
            imdb_id: req.imdb_id.clone(),
            original_language: req.original_language.clone(),
            spoken_languages: req.spoken_languages.clone(),
        }
    }

    /// The title as the tree names it, with `tmdb:<id>` as its external id.
    pub fn metadata(&self) -> MediaMetadata {
        MediaMetadata {
            title: self.title.clone(),
            year: self.year.clone(),
            media_type: media_type_of(self.kind),
            external_id: Some(format!("tmdb:{}", self.tmdb_id)),
        }
    }

    fn is(&self, kind: MediaKind, tmdb_id: u64) -> bool {
        self.kind == kind && self.tmdb_id == tmdb_id
    }
}

impl TorrentRecord {
    /// Whether the record counts for the library: it is not [`shown_only`](Self::shown_only).
    pub fn counts(&self) -> bool {
        !self.shown_only
    }

    /// Since when the release has been in the library: when its record was first written, else
    /// `added_at`. A time of 0 counts as no time.
    pub fn in_library_since(&self) -> u64 {
        self.first_written
            .filter(|&at| at != 0)
            .unwrap_or(self.added_at)
    }

    /// Note that the record is written again at `now`, over the record it had: `added_at` becomes
    /// `now`, and `first_written` keeps [`Self::in_library_since`], unless that is 0, which counts
    /// as no time, so the record then reads as first written now.
    pub(crate) fn written_again(&mut self, now: u64) {
        let since = self.in_library_since();
        self.first_written = (since != 0).then_some(since);
        self.added_at = now;
    }

    /// Whether its files have been read and placed.
    pub fn files_read(&self) -> bool {
        matches!(self.files, Files::Read(_))
    }

    /// Whether it holds the title (rule 5).
    pub fn holds(&self, kind: MediaKind, tmdb_id: u64) -> bool {
        self.titles.iter().any(|t| t.is(kind, tmdb_id))
    }

    /// The titles it holds, as `(media type, TMDB id)`.
    pub fn title_keys(&self) -> Vec<(MediaType, u64)> {
        self.titles
            .iter()
            .map(|t| (media_type_of(t.kind), t.tmdb_id))
            .collect()
    }

    /// The file placed as the film `tmdb_id`. Should several be, the largest is the copy (rule 11).
    pub fn film_copy(&self, tmdb_id: u64) -> Option<&FileRecord> {
        self.read_files()
            .iter()
            .filter(|f| f.placement == Placement::Film { tmdb_id })
            .max_by_key(|f| f.bytes)
    }

    /// Every episode of the show `tmdb_id` a file is placed on, with that file, in file order: a
    /// file that carries two episodes gives two entries.
    pub fn episode_files(&self, tmdb_id: u64) -> Vec<(u32, u32, &FileRecord)> {
        self.read_files()
            .iter()
            .flat_map(|f| {
                let episodes: &[(u32, u32)] = match &f.placement {
                    Placement::Episodes {
                        tmdb_id: id,
                        episodes,
                    } if *id == tmdb_id => episodes.as_slice(),
                    _ => &[],
                };
                episodes.iter().map(move |&(s, e)| (s, e, f))
            })
            .collect()
    }

    /// The episodes of the show `tmdb_id` the torrent supplies, sorted and without repeats. While
    /// its files are unread, the `Unread` episodes when the show is its one title.
    pub fn episodes_of(&self, tmdb_id: u64) -> Vec<(u32, u32)> {
        let mut episodes: Vec<(u32, u32)> = match &self.files {
            Files::Unread { episodes, .. } if self.only_title_is(MediaKind::Series, tmdb_id) => {
                episodes.clone()
            }
            Files::Unread { .. } => Vec::new(),
            Files::Read(_) => self
                .episode_files(tmdb_id)
                .into_iter()
                .map(|(s, e, _)| (s, e))
                .collect(),
        };
        episodes.sort_unstable();
        episodes.dedup();
        episodes
    }

    /// The quality of the title's copy: that of the film's copy, or of the largest file placed on
    /// the show's episodes. A show with no file placed on its episodes is a copy of unknown
    /// coverage (rule 42), and has the quality of the largest file placed beside it. A file beside
    /// a film gives the film none. While its files are unread, the `Unread` quality when the title
    /// is its one title.
    pub fn quality_of(&self, kind: MediaKind, tmdb_id: u64) -> Option<&QualitySummary> {
        match &self.files {
            Files::Unread { quality, .. } => quality
                .as_ref()
                .filter(|_| self.only_title_is(kind, tmdb_id)),
            Files::Read(files) => self
                .quality_files(kind, tmdb_id)
                .into_iter()
                .map(|i| &files[i])
                .max_by_key(|f| f.bytes)?
                .quality
                .as_ref(),
        }
    }

    /// The read files, by their index, whose largest gives the copy of the title its quality
    /// ([`Self::quality_of`]): those placed as the film, or on the show's episodes; for a show with
    /// no file placed on its episodes (rule 42), the files beside it. None while the files are
    /// unread. The store writes a copy's quality to every one of them.
    pub(crate) fn quality_files(&self, kind: MediaKind, tmdb_id: u64) -> Vec<usize> {
        let files = self.read_files();
        let indexes = |wanted: &dyn Fn(&Placement) -> bool| -> Vec<usize> {
            (0..files.len())
                .filter(|&i| wanted(&files[i].placement))
                .collect()
        };
        // As `film_copy` and `episode_files` read them: a placement on no episode supplies none.
        let placed = indexes(&|p| match (kind, p) {
            (MediaKind::Movie, Placement::Film { tmdb_id: id }) => *id == tmdb_id,
            (
                MediaKind::Series,
                Placement::Episodes {
                    tmdb_id: id,
                    episodes,
                },
            ) => *id == tmdb_id && !episodes.is_empty(),
            _ => false,
        });
        if !placed.is_empty() || kind == MediaKind::Movie {
            return placed;
        }
        let beside_the_show = Placement::Nothing {
            beside: Some(TitleRef { kind, tmdb_id }),
        };
        indexes(&|p| *p == beside_the_show)
    }

    /// Whether it holds a file DMM could not place (rule 31): one placed on nothing that belongs
    /// beside no title or beside a show. A smaller file of a film, beside the film's copy, is not
    /// one, and nor is a file at one of the paths `placed_by_a_person`: a person placed it. Nor is
    /// an extra set beside a show whose episode the torrent holds in another file
    /// ([`crate::vfs::extras_beside_their_show`]): DMM knows what it is.
    pub fn holds_unplaced_file(
        &self,
        placed_by_a_person: &std::collections::HashSet<String>,
    ) -> bool {
        let placed = self.read_files().iter();
        let placed = placed.map(|f| (f.path.as_str(), &f.placement));
        let extras = crate::vfs::extras_beside_their_show(placed);
        self.read_files()
            .iter()
            .filter(|f| !placed_by_a_person.contains(&f.path))
            .filter(|f| !extras.contains(f.path.as_str()))
            .any(|f| match f.placement {
                Placement::Nothing { beside: None } => true,
                Placement::Nothing { beside: Some(t) } => t.kind == MediaKind::Series,
                Placement::Film { .. } | Placement::Episodes { .. } => false,
            })
    }

    /// Whether the copy of the show `tmdb_id` lost its episodes (rule 12 of
    /// `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`): its files are read, none
    /// is placed on an episode of the show, and one beside the show has a name that gives only
    /// episodes TMDB does not list ([`FileNumbering::NotInTmdb`]). Such a copy supplies no episode
    /// of the show. A copy whose files name no episode at all is one of unknown coverage instead
    /// (rule 42).
    pub fn lost_its_episodes(&self, tmdb_id: u64) -> bool {
        let Files::Read(files) = &self.files else {
            return false;
        };
        let beside_the_show = Placement::Nothing {
            beside: Some(TitleRef {
                kind: MediaKind::Series,
                tmdb_id,
            }),
        };
        self.episode_files(tmdb_id).is_empty()
            && files
                .iter()
                .any(|f| f.numbering == FileNumbering::NotInTmdb && f.placement == beside_the_show)
    }

    /// The title [`fetched_for`](Self::fetched_for) names when it holds that title, else its first
    /// title.
    pub fn primary(&self) -> Option<&HeldTitle> {
        self.fetched_for
            .and_then(|f| self.titles.iter().find(|t| t.is(f.kind, f.tmdb_id)))
            .or_else(|| self.titles.first())
    }

    /// The torrent as a copy of one title it holds (rule 5), whose request names the season and
    /// episode of [`fetched_for`](Self::fetched_for) when that names the same title, unless the
    /// copy [lost its episodes](Self::lost_its_episodes): it supplies no episode then, not even the
    /// one it was fetched for. `None` when it does not hold the title, or does not
    /// [count](Self::counts).
    pub fn copy_of(&self, kind: MediaKind, tmdb_id: u64) -> Option<TitleCopy> {
        if !self.counts() {
            return None;
        }
        let mut request = self.request_for(kind, tmdb_id)?;
        if kind == MediaKind::Series && self.lost_its_episodes(tmdb_id) {
            request.season = None;
            request.episode = None;
        }
        Some(TitleCopy {
            request,
            origin: self.origin,
            added_at: self.added_at,
            status: self.status,
            provides: match kind {
                MediaKind::Movie => Vec::new(),
                MediaKind::Series => self.episodes_of(tmdb_id),
            },
            quality: self.quality_of(kind, tmdb_id).cloned(),
        })
    }

    /// The request for a title it holds, with the IMDB id and languages it holds for the title,
    /// naming the season and episode of [`fetched_for`](Self::fetched_for) when that names the
    /// same title: the request of [`copy_of`](Self::copy_of), and the one the scan places a
    /// fetched torrent's files for, so both pick the same checked file (rule 34). Whether the
    /// record counts plays no part. `None` when it does not hold the title.
    pub(crate) fn request_for(&self, kind: MediaKind, tmdb_id: u64) -> Option<AcquireRequest> {
        let title = self.titles.iter().find(|t| t.is(kind, tmdb_id))?;
        let (season, episode) = match self.fetched_for {
            Some(f) if f.kind == kind && f.tmdb_id == tmdb_id => (f.season, f.episode),
            _ => (None, None),
        };
        Some(AcquireRequest {
            imdb_id: title.imdb_id.clone(),
            tmdb_id,
            kind,
            season,
            episode,
            original_language: title.original_language.clone(),
            spoken_languages: title.spoken_languages.clone(),
            metadata: title.metadata(),
        })
    }

    /// One copy per title it holds, in the order of `titles`; none when it does not
    /// [count](Self::counts).
    pub fn copies(&self) -> Vec<TitleCopy> {
        self.titles
            .iter()
            .filter_map(|t| self.copy_of(t.kind, t.tmdb_id))
            .collect()
    }

    /// The record of a torrent that holds the one title `rec` names, its files not read yet:
    /// `Unread` holds `rec`'s episodes and quality. The request gives `fetched_for` when the copy
    /// was fetched, and also when it names a season or an episode, so the copy of the title gives
    /// back the request it was written with (a pack added directly that an account move of an
    /// earlier build noted is checked by the episode its request names).
    pub fn single_title(rec: &TitleCopy) -> TorrentRecord {
        let req = &rec.request;
        let names_an_episode = req.season.is_some() || req.episode.is_some();
        TorrentRecord {
            origin: rec.origin,
            added_at: rec.added_at,
            first_written: None,
            status: rec.status,
            fetched_for: (rec.origin == Origin::Fetched || names_an_episode).then_some(
                FetchedFor {
                    kind: req.kind,
                    tmdb_id: req.tmdb_id,
                    season: req.season,
                    episode: req.episode,
                },
            ),
            shown_only: false,
            titles: vec![HeldTitle::from_request(req)],
            files: Files::Unread {
                episodes: rec.provides.clone(),
                quality: rec.quality.clone(),
            },
            re_added: None,
        }
    }

    /// The titles and files of a record whose files are read.
    pub fn placed(&self) -> Option<Placed> {
        match &self.files {
            Files::Read(files) => Some(Placed {
                titles: self.titles.clone(),
                files: files.clone(),
            }),
            Files::Unread { .. } => None,
        }
    }

    /// Ruling 25: name the read files as `info`, a debrid service's listing of the torrent, lists
    /// them. Each is matched by its path, else by its name and size, the closest pairs of a recorded
    /// and a listed file first ([`closeness`]), the exact paths first of all and each listed file
    /// to one recorded file at most. A matched file takes the listed path and keeps its placement
    /// and quality; one the listing does not hold is dropped with its placement, as a file no longer
    /// listed is (rule 16), and a title no file left is placed on or beside goes with it. A listing
    /// with no video file changes nothing. When the listing holds none of the files, or none of
    /// those it holds is placed on or beside a title, they become unread, holding what the copy of
    /// the record's one title had, so the scan places the listed files afresh (rule 9) while the
    /// record keeps its titles. Returns whether anything changed.
    pub fn name_files_as_listed(&mut self, info: &TorrentInfo) -> bool {
        let Files::Read(files) = &self.files else {
            return false;
        };
        if !info
            .files
            .iter()
            .any(|f| crate::vfs::is_video_file(&f.path))
        {
            return false;
        }
        let recorded: Vec<(&str, u64)> = files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
        let listed_at = pair_with_listing(info, &recorded);
        let named: Vec<FileRecord> = files
            .iter()
            .zip(&listed_at)
            .filter_map(|(file, at)| {
                at.map(|i| FileRecord {
                    path: info.files[i].path.clone(),
                    ..file.clone()
                })
            })
            .collect();
        if named == *files {
            return false;
        }
        if !named.iter().any(|f| placed_title(&f.placement).is_some()) {
            let (episodes, quality) = match self.titles.as_slice() {
                [only] => (
                    match only.kind {
                        MediaKind::Series => self.episodes_of(only.tmdb_id),
                        MediaKind::Movie => Vec::new(),
                    },
                    self.quality_of(only.kind, only.tmdb_id).cloned(),
                ),
                _ => (Vec::new(), None),
            };
            self.files = Files::Unread { episodes, quality };
            return true;
        }
        self.titles.retain(|t| {
            named
                .iter()
                .any(|f| placed_title(&f.placement) == Some((t.kind, t.tmdb_id)))
        });
        self.files = Files::Read(named);
        true
    }

    /// Give each read file the path `rename` puts in place of its own; `rename` returns whether it
    /// changed it. Returns whether any changed.
    pub(crate) fn rename_files(&mut self, rename: impl Fn(&mut String) -> bool) -> bool {
        let Files::Read(files) = &mut self.files else {
            return false;
        };
        let mut changed = false;
        for file in files {
            changed |= rename(&mut file.path);
        }
        changed
    }

    /// [`Self::episode_files`] without the extras: an episode a file outside the directories of
    /// extras ([`crate::vfs::in_extras_dir`]) is placed on comes with no file inside one. Only a
    /// file `listed` stands in for an extra, and one `spared` always counts.
    pub(crate) fn episode_files_but_extras(
        &self,
        tmdb_id: u64,
        listed: impl Fn(&FileRecord) -> bool,
        spared: impl Fn(&str) -> bool,
    ) -> Vec<(u32, u32, &FileRecord)> {
        let mut files = self.episode_files(tmdb_id);
        let own: std::collections::HashSet<(u32, u32)> = (files.iter())
            .filter(|(_, _, f)| !crate::vfs::in_extras_dir(&f.path) && listed(f))
            .map(|(season, episode, _)| (*season, *episode))
            .collect();
        files.retain(|(season, episode, f)| {
            !own.contains(&(*season, *episode))
                || !crate::vfs::in_extras_dir(&f.path)
                || spared(&f.path)
        });
        files
    }

    /// The record with each file in a directory of extras ([`crate::vfs::in_extras_dir`]) set beside
    /// its show, with no quality, when files outside such directories are placed on every episode of
    /// the same show it is placed on. Only the files `listed` stand in for an extra, and one `spared`
    /// stays as it is, as does an extra with an episode of its own. `None` when none is set beside.
    /// The torrent supplies the same episodes of the same shows as before.
    pub(crate) fn without_extras(
        &self,
        listed: &std::collections::HashSet<&str>,
        spared: impl Fn(&str) -> bool,
    ) -> Option<(TorrentRecord, Vec<TakenOff>)> {
        let files = self.read_files();
        let mut after = files.to_vec();
        let mut taken_off = Vec::new();
        for (file, after) in files.iter().zip(&mut after) {
            let Placement::Episodes { tmdb_id, episodes } = &file.placement else {
                continue;
            };
            if !crate::vfs::in_extras_dir(&file.path) || spared(&file.path) {
                continue;
            }
            let show = *tmdb_id;
            let own_file_of = |episode: (u32, u32)| {
                let has_it = |other: &&FileRecord| {
                    matches!(&other.placement, Placement::Episodes { tmdb_id, episodes }
                        if *tmdb_id == show && episodes.contains(&episode))
                        && listed.contains(other.path.as_str())
                        && !crate::vfs::in_extras_dir(&other.path)
                };
                files.iter().filter(has_it).max_by_key(|f| f.bytes)
            };
            let own: Option<Vec<TakenOff>> = (episodes.iter())
                .map(|&episode| {
                    Some(TakenOff {
                        show,
                        episode,
                        extra: file.path.clone(),
                        own: own_file_of(episode)?.path.clone(),
                    })
                })
                .collect();
            let Some(own) = own.filter(|own| !own.is_empty()) else {
                continue;
            };
            taken_off.extend(own);
            after.quality = None;
            after.numbering = FileNumbering::AsNamed;
            after.placement = Placement::Nothing {
                beside: Some(TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: show,
                }),
            };
        }
        (!taken_off.is_empty()).then(|| {
            let record = TorrentRecord {
                files: Files::Read(after),
                ..self.clone()
            };
            (record, taken_off)
        })
    }

    /// Its read files; none while they are unread.
    pub(crate) fn read_files(&self) -> &[FileRecord] {
        match &self.files {
            Files::Read(files) => files,
            Files::Unread { .. } => &[],
        }
    }

    /// Whether the title `kind` `tmdb_id` is its one title, so that `Unread` episodes and quality
    /// are that title's.
    fn only_title_is(&self, kind: MediaKind, tmdb_id: u64) -> bool {
        matches!(self.titles.as_slice(), [only] if only.is(kind, tmdb_id))
    }
}

/// An episode an extra is taken off ([`TorrentRecord::without_extras`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TakenOff {
    pub show: u64,
    pub episode: (u32, u32),
    /// The extra's path.
    pub extra: String,
    /// The path of the torrent's own file of the episode, which keeps it.
    pub own: String,
}

/// The title a file of this placement is a copy of or belongs beside, as `(kind, TMDB id)`; none
/// for a file that is a copy of nothing and belongs beside no title.
fn placed_title(placement: &Placement) -> Option<(MediaKind, u64)> {
    match placement {
        Placement::Film { tmdb_id } => Some((MediaKind::Movie, *tmdb_id)),
        Placement::Episodes { tmdb_id, .. } => Some((MediaKind::Series, *tmdb_id)),
        Placement::Nothing { beside } => beside.map(|t| (t.kind, t.tmdb_id)),
    }
}

/// The file of `info` that each of `files`, a recorded file's `(path, bytes)`, is, by its index in
/// `info.files`, in the order of `files`: the one listed at its path, else one of its name and
/// size, the closest pairs of a recorded and a listed file first ([`closeness`]), the exact paths
/// first of all and each listed file to one recorded file at most. So neither the record's order
/// nor the listing's decides which of two files of one name and size takes which. A file still
/// unmatched is the one listed file of its size whose name differs only in "and" for "&"
/// ([`name_key`]).
pub(crate) fn pair_with_listing(info: &TorrentInfo, files: &[(&str, u64)]) -> Vec<Option<usize>> {
    let mut taken = vec![false; info.files.len()];
    let mut listed_at: Vec<Option<usize>> = vec![None; files.len()];
    for (at, (path, _)) in listed_at.iter_mut().zip(files) {
        if let Some(i) = info.files.iter().position(|l| l.path == *path) {
            if !taken[i] {
                taken[i] = true;
                *at = Some(i);
            }
        }
    }
    // Every pair of a file still unmatched and a listed file still free of one name and size,
    // the closest paired first.
    let mut pairs: Vec<((std::cmp::Reverse<usize>, usize), usize, usize)> = Vec::new();
    for (k, (path, bytes)) in files.iter().enumerate() {
        if listed_at[k].is_some() {
            continue;
        }
        for (i, listed) in info.files.iter().enumerate() {
            if taken[i] || listed.bytes != *bytes {
                continue;
            }
            if let Some(key) = closeness(&listed.path, path) {
                pairs.push((key, k, i));
            }
        }
    }
    pairs.sort();
    for (_, k, i) in pairs {
        if listed_at[k].is_none() && !taken[i] {
            taken[i] = true;
            listed_at[k] = Some(i);
        }
    }
    for (k, (path, bytes)) in files.iter().enumerate() {
        if listed_at[k].is_some() {
            continue;
        }
        if let Some(i) = listed_with_and(info, path, *bytes).filter(|&i| !taken[i]) {
            taken[i] = true;
            listed_at[k] = Some(i);
        }
    }
    listed_at
}

/// The file name of `path` as TorBox may list it: with "and" for "&", which it writes once it has
/// fetched a torrent again.
fn name_key(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.replace('&', "and")
}

/// The file of `info` that is a record's file at `path`, of `bytes` ([`matching_file`]): the one
/// listed at that path, else one of the same name and size, since another debrid service lists the
/// same torrent's files under other folders (Real-Debrid without the torrent's own folder, TorBox
/// with it).
pub(crate) fn listed_file<'a>(
    info: &'a TorrentInfo,
    path: &str,
    bytes: u64,
) -> Option<&'a TorrentFile> {
    matching_file(info, path, bytes).map(|i| &info.files[i])
}

/// The index of the listed file of `info` that is a record's file at `path`, of `bytes`: the one
/// listed at that path, else, of the files of that name and size, the closest ([`closeness`]), the
/// first in the listing's order of those as close; else the one listed with "and" for "&"
/// ([`name_key`]). So two episodes of one file name and size in two
/// seasons' folders are each found under their own folder, whatever order the listing gives them
/// in, and a file at the torrent's root is not taken for one of its name in a folder.
fn matching_file(info: &TorrentInfo, path: &str, bytes: u64) -> Option<usize> {
    if let Some(i) = info.files.iter().position(|f| f.path == path) {
        return Some(i);
    }
    info.files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.bytes == bytes)
        .filter_map(|(i, f)| closeness(&f.path, path).map(|key| (key, i)))
        .min()
        .map(|(_, i)| i)
        .or_else(|| listed_with_and(info, path, bytes))
}

/// The index of the one listed file of `info`, of `bytes`, whose name is that of `path` with "and"
/// for "&" ([`name_key`]); `None` when there is none or more than one.
fn listed_with_and(info: &TorrentInfo, path: &str, bytes: u64) -> Option<usize> {
    let name = name_key(path);
    let mut found = (info.files.iter().enumerate())
        .filter(|(_, f)| f.bytes == bytes && name_key(&f.path) == name)
        .map(|(i, _)| i);
    found.next().filter(|_| found.next().is_none())
}

/// How close the listed path `listed` is to the recorded path `recorded` of a file of the same
/// size, as a key that sorts the closest first: the trailing path components the two share, the
/// file's name first, the more the closer; then how many components their depths differ by, the
/// fewer the closer. `None` when their file names differ.
pub(crate) fn closeness(listed: &str, recorded: &str) -> Option<(std::cmp::Reverse<usize>, usize)> {
    let shared = listed
        .rsplit('/')
        .zip(recorded.rsplit('/'))
        .take_while(|(a, b)| a == b)
        .count();
    let depth_gap = listed
        .split('/')
        .count()
        .abs_diff(recorded.split('/').count());
    (shared > 0).then_some((std::cmp::Reverse(shared), depth_gap))
}

/// Every copy the records give, each with its torrent's hash: a torrent that holds several titles
/// appears once per title.
pub fn copies(records: &[(String, TorrentRecord)]) -> Vec<(String, TitleCopy)> {
    records
        .iter()
        .flat_map(|(hash, rec)| rec.copies().into_iter().map(|c| (hash.clone(), c)))
        .collect()
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub(crate) fn film(tmdb_id: u64, title: &str, year: &str) -> HeldTitle {
        held(MediaKind::Movie, tmdb_id, title, year)
    }

    pub(crate) fn show(tmdb_id: u64, title: &str, year: &str) -> HeldTitle {
        held(MediaKind::Series, tmdb_id, title, year)
    }

    fn held(kind: MediaKind, tmdb_id: u64, title: &str, year: &str) -> HeldTitle {
        HeldTitle {
            kind,
            tmdb_id,
            title: title.to_string(),
            year: Some(year.to_string()),
            imdb_id: format!("tt{tmdb_id:07}"),
            original_language: Some("en".to_string()),
            spoken_languages: None,
        }
    }

    pub(crate) fn film_file(path: &str, bytes: u64, tmdb_id: u64) -> FileRecord {
        file(path, bytes, Placement::Film { tmdb_id })
    }

    pub(crate) fn episode_file(
        path: &str,
        bytes: u64,
        tmdb_id: u64,
        episodes: &[(u32, u32)],
    ) -> FileRecord {
        file(
            path,
            bytes,
            Placement::Episodes {
                tmdb_id,
                episodes: episodes.to_vec(),
            },
        )
    }

    pub(crate) fn beside(path: &str, bytes: u64, kind: MediaKind, tmdb_id: u64) -> FileRecord {
        file(
            path,
            bytes,
            Placement::Nothing {
                beside: Some(TitleRef { kind, tmdb_id }),
            },
        )
    }

    pub(crate) fn unplaced(path: &str, bytes: u64) -> FileRecord {
        file(path, bytes, Placement::Nothing { beside: None })
    }

    fn file(path: &str, bytes: u64, placement: Placement) -> FileRecord {
        FileRecord {
            path: path.to_string(),
            bytes,
            placement,
            quality: None,
            numbering: FileNumbering::AsNamed,
        }
    }

    /// A settled torrent added at the debrid service directly, its files read.
    pub(crate) fn added_directly(titles: Vec<HeldTitle>, files: Vec<FileRecord>) -> TorrentRecord {
        TorrentRecord {
            origin: Origin::AddedDirectly,
            added_at: 1_700_000_000,
            first_written: None,
            status: OwnedStatus::Verified,
            fetched_for: None,
            shown_only: false,
            titles,
            files: Files::Read(files),
            re_added: None,
        }
    }

    /// A settled torrent DMM fetched for `for_title`, its files read.
    pub(crate) fn fetched(
        for_title: &HeldTitle,
        titles: Vec<HeldTitle>,
        files: Vec<FileRecord>,
    ) -> TorrentRecord {
        TorrentRecord {
            origin: Origin::Fetched,
            fetched_for: Some(FetchedFor {
                kind: for_title.kind,
                tmdb_id: for_title.tmdb_id,
                season: None,
                episode: None,
            }),
            ..added_directly(titles, files)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn quality(resolution: u16, source_tier: i64) -> QualitySummary {
        QualitySummary {
            cached: true,
            source_tier,
            resolution,
            unverified: false,
            ..Default::default()
        }
    }

    /// A whole `TitleCopy` as JSON, for comparing two of them: `TitleCopy` has no `PartialEq`,
    /// and `MediaMetadata`'s compares only the TMDB id when both have one.
    fn as_json(rec: &TitleCopy) -> serde_json::Value {
        serde_json::to_value(rec).unwrap()
    }

    #[test]
    fn a_record_round_trips_through_json() {
        let skyfall = film(37724, "Skyfall", "2012");
        let read = TorrentRecord {
            status: OwnedStatus::Pending,
            first_written: Some(1_600_000_000),
            fetched_for: Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 1396,
                season: Some(1),
                episode: Some(2),
            }),
            shown_only: true,
            ..fetched(
                &skyfall,
                vec![skyfall.clone(), show(1396, "Breaking Bad", "2008")],
                vec![
                    FileRecord {
                        quality: Some(quality(1080, 6000)),
                        ..film_file("Skyfall/Skyfall.mkv", 9_000, 37724)
                    },
                    beside("Skyfall/Extras.mkv", 800, MediaKind::Movie, 37724),
                    episode_file("BB/S01E01E02.mkv", 2_000, 1396, &[(1, 1), (1, 2)]),
                    beside("BB/Special.mkv", 500, MediaKind::Series, 1396),
                    unplaced("Home.Video.mkv", 300),
                ],
            )
        };
        let unread = TorrentRecord {
            files: Files::Unread {
                episodes: vec![(2, 3)],
                quality: Some(quality(720, 3000)),
            },
            ..added_directly(vec![show(1396, "Breaking Bad", "2008")], vec![])
        };
        for rec in [read, unread] {
            let json = serde_json::to_string(&rec).unwrap();
            let back: TorrentRecord = serde_json::from_str(&json).unwrap();
            assert_eq!(back, rec, "{json}");
        }
    }

    #[test]
    fn a_record_written_without_the_later_fields_reads_with_their_defaults() {
        let rec: TorrentRecord = serde_json::from_str(
            r#"{
                "origin": "AddedDirectly",
                "added_at": 1700000000,
                "status": "Verified",
                "files": {"Read": [
                    {"path": "Home.Video.mkv", "bytes": 300, "placement": {"Nothing": {}}}
                ]}
            }"#,
        )
        .unwrap();
        assert_eq!(rec.fetched_for, None);
        assert_eq!(rec.first_written, None);
        assert_eq!(rec.in_library_since(), 1_700_000_000);
        assert!(!rec.shown_only);
        assert!(rec.titles.is_empty());
        assert_eq!(
            rec.files,
            Files::Read(vec![unplaced("Home.Video.mkv", 300)])
        );

        let title: HeldTitle = serde_json::from_str(
            r#"{"kind": "Movie", "tmdb_id": 37724, "title": "Skyfall", "year": "2012"}"#,
        )
        .unwrap();
        assert_eq!(title.imdb_id, "");
        assert_eq!(title.original_language, None);
        assert_eq!(title.spoken_languages, None);

        let unread: Files = serde_json::from_str(r#"{"Unread": {}}"#).unwrap();
        assert_eq!(
            unread,
            Files::Unread {
                episodes: vec![],
                quality: None
            }
        );
    }

    /// A file stored before names were read in a show's translation reads as named, and a file
    /// read as named is stored as before, without the field. One read otherwise keeps how.
    #[test]
    fn a_file_record_without_the_field_reads_as_named() {
        let stored: FileRecord = serde_json::from_str(
            r#"{"path": "BB/S01E01.mkv", "bytes": 2000, "quality": null,
                "placement": {"Episodes": {"tmdb_id": 1396, "episodes": [[1, 1]]}}}"#,
        )
        .unwrap();
        assert_eq!(stored.numbering, FileNumbering::AsNamed);
        assert_eq!(
            stored,
            episode_file("BB/S01E01.mkv", 2_000, 1396, &[(1, 1)])
        );
        assert!(!serde_json::to_string(&stored)
            .unwrap()
            .contains("numbering"));
        for numbering in [FileNumbering::Translated, FileNumbering::NotInTmdb] {
            let read = FileRecord {
                numbering,
                ..stored.clone()
            };
            let json = serde_json::to_string(&read).unwrap();
            assert_eq!(serde_json::from_str::<FileRecord>(&json).unwrap(), read);
        }
    }

    /// Rule 25's guard: a record written again takes a new `added_at` and keeps since when the
    /// release has been in the library, through any number of writings. A time of 0 counts as no
    /// time, so such a record reads as first written at its new writing.
    #[test]
    fn a_record_written_again_keeps_since_when_it_is_in_the_library() {
        let mut rec = TorrentRecord {
            added_at: 100,
            ..added_directly(vec![], vec![])
        };
        rec.written_again(500);
        assert_eq!((rec.added_at, rec.in_library_since()), (500, 100));
        rec.written_again(900);
        assert_eq!((rec.added_at, rec.in_library_since()), (900, 100));

        let mut legacy = TorrentRecord {
            added_at: 0,
            ..added_directly(vec![], vec![])
        };
        legacy.written_again(500);
        assert_eq!((legacy.added_at, legacy.in_library_since()), (500, 500));
        legacy.written_again(900);
        assert_eq!((legacy.added_at, legacy.in_library_since()), (900, 500));

        let zero = TorrentRecord {
            first_written: Some(0),
            added_at: 300,
            ..added_directly(vec![], vec![])
        };
        assert_eq!(zero.in_library_since(), 300);
    }

    #[test]
    fn a_torrent_of_two_films_gives_a_copy_per_film() {
        let skyfall = film(37724, "Skyfall", "2012");
        let quantum = film(10764, "Quantum of Solace", "2008");
        let rec = added_directly(
            vec![skyfall.clone(), quantum.clone()],
            vec![
                film_file("Bond/Skyfall.mkv", 9_000, 37724),
                film_file("Bond/Quantum.of.Solace.mkv", 7_000, 10764),
            ],
        );

        assert!(rec.files_read());
        let views = rec.copies();
        assert_eq!(views.len(), 2);
        for (view, title) in views.iter().zip([&skyfall, &quantum]) {
            assert_eq!(view.request.kind, MediaKind::Movie);
            assert_eq!(view.request.tmdb_id, title.tmdb_id);
            assert_eq!(view.request.imdb_id, title.imdb_id);
            assert_eq!(view.request.metadata.title, title.title);
            assert_eq!(view.request.metadata.year, title.year);
            assert_eq!(view.request.metadata.media_type, MediaType::Movie);
            assert_eq!(
                view.request.metadata.external_id,
                Some(format!("tmdb:{}", title.tmdb_id))
            );
            assert_eq!(view.origin, Origin::AddedDirectly);
            assert!(view.provides.is_empty());
        }
        assert_eq!(
            rec.film_copy(10764).map(|f| f.path.as_str()),
            Some("Bond/Quantum.of.Solace.mkv")
        );
        assert!(rec.holds(MediaKind::Movie, 10764));
        assert!(!rec.holds(MediaKind::Series, 10764));
        assert_eq!(
            rec.title_keys(),
            vec![(MediaType::Movie, 37724), (MediaType::Movie, 10764)]
        );

        let all = copies(&[("abc".to_string(), rec)]);
        let keys: Vec<(&str, u64)> = all
            .iter()
            .map(|(hash, view)| (hash.as_str(), view.request.tmdb_id))
            .collect();
        assert_eq!(keys, vec![("abc", 37724), ("abc", 10764)]);
    }

    /// Rule 4: quality is recorded per copy, so the films of one torrent do not share the reading
    /// of its largest file.
    #[test]
    fn each_film_has_the_quality_of_its_own_file() {
        let rec = added_directly(
            vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
            ],
            vec![
                FileRecord {
                    quality: Some(quality(2160, 8000)),
                    ..film_file("Bond/Skyfall.mkv", 60_000, 37724)
                },
                FileRecord {
                    quality: Some(quality(720, 3000)),
                    ..film_file("Bond/Quantum.of.Solace.mkv", 2_000, 10764)
                },
            ],
        );
        assert_eq!(
            rec.copy_of(MediaKind::Movie, 37724).unwrap().quality,
            Some(quality(2160, 8000))
        );
        assert_eq!(
            rec.copy_of(MediaKind::Movie, 10764).unwrap().quality,
            Some(quality(720, 3000))
        );
    }

    #[test]
    fn the_view_of_a_single_title_torrent_equals_the_record_it_was_made_from() {
        let skyfall = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt1074638".to_string(),
                tmdb_id: 37724,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                original_language: Some("en".to_string()),
                spoken_languages: Some(vec!["en".to_string(), "tr".to_string()]),
                metadata: MediaMetadata {
                    title: "Skyfall".to_string(),
                    year: Some("2012".to_string()),
                    media_type: MediaType::Movie,
                    external_id: Some("tmdb:37724".to_string()),
                },
            },
            origin: Origin::Fetched,
            added_at: 1_700_000_000,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(quality(1080, 6000)),
        };
        let pack = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt0903747".to_string(),
                tmdb_id: 1396,
                kind: MediaKind::Series,
                season: None,
                episode: None,
                original_language: Some("en".to_string()),
                spoken_languages: None,
                metadata: MediaMetadata {
                    title: "Breaking Bad".to_string(),
                    year: Some("2008".to_string()),
                    media_type: MediaType::Show,
                    external_id: Some("tmdb:1396".to_string()),
                },
            },
            origin: Origin::AddedDirectly,
            added_at: 1_700_000_100,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1), (1, 2), (1, 3)],
            quality: None,
        };
        let episode = TitleCopy {
            request: AcquireRequest {
                season: Some(2),
                episode: Some(5),
                ..pack.request.clone()
            },
            origin: Origin::Fetched,
            added_at: 1_700_000_200,
            status: OwnedStatus::Pending,
            provides: vec![(2, 5)],
            quality: Some(quality(720, 3000)),
        };
        // A pack added directly that an account move of an earlier build noted: its request names
        // the pack's first episode, by which `observe` checks it.
        let moved_pack = TitleCopy {
            request: AcquireRequest {
                season: Some(1),
                episode: Some(1),
                ..pack.request.clone()
            },
            status: OwnedStatus::Pending,
            ..pack.clone()
        };

        // A pack added directly whose request names no episode was fetched for nothing.
        assert_eq!(TorrentRecord::single_title(&pack).fetched_for, None);
        // A request added directly that names a season and no episode keeps the season.
        let season_only = TitleCopy {
            request: AcquireRequest {
                season: Some(2),
                ..pack.request.clone()
            },
            ..pack.clone()
        };
        let season_view = TorrentRecord::single_title(&season_only)
            .copy_of(MediaKind::Series, 1396)
            .unwrap()
            .request;
        assert_eq!((season_view.season, season_view.episode), (Some(2), None));

        for rec in [skyfall, pack, episode, moved_pack] {
            let record = TorrentRecord::single_title(&rec);
            assert!(!record.files_read());
            assert_eq!(record.placed(), None);
            let view = record
                .copy_of(rec.request.kind, rec.request.tmdb_id)
                .expect("a copy of its one title");
            assert_eq!(as_json(&view), as_json(&rec));
        }
    }

    #[test]
    fn a_show_copy_provides_the_episodes_its_files_are_placed_on() {
        let rec = added_directly(
            vec![
                show(1396, "Breaking Bad", "2008"),
                show(1399, "Game of Thrones", "2011"),
            ],
            vec![
                episode_file("BB/S01E03.mkv", 3_000, 1396, &[(1, 3)]),
                FileRecord {
                    quality: Some(quality(1080, 3000)),
                    ..episode_file("BB/S01E01E02.mkv", 5_000, 1396, &[(1, 1), (1, 2)])
                },
                episode_file("BB/S01E03.720p.mkv", 1_000, 1396, &[(1, 3)]),
                beside("BB/Pilot.Commentary.mkv", 9_000, MediaKind::Series, 1396),
                episode_file("GoT/S01E04.mkv", 8_000, 1399, &[(1, 4)]),
            ],
        );

        let view = rec.copy_of(MediaKind::Series, 1396).unwrap();
        assert_eq!(view.provides, vec![(1, 1), (1, 2), (1, 3)]);
        let by_file: Vec<(u32, u32, &str)> = rec
            .episode_files(1396)
            .into_iter()
            .map(|(s, e, f)| (s, e, f.path.as_str()))
            .collect();
        assert_eq!(
            by_file,
            vec![
                (1, 3, "BB/S01E03.mkv"),
                (1, 1, "BB/S01E01E02.mkv"),
                (1, 2, "BB/S01E01E02.mkv"),
                (1, 3, "BB/S01E03.720p.mkv"),
            ]
        );
        // The largest file placed on the show's episodes gives the copy its quality: neither the
        // larger file beside the show nor the other show's file does.
        assert_eq!(view.quality, Some(quality(1080, 3000)));
    }

    /// Rule 42: a show whose files are all placed beside it, with no episode read, is a copy of
    /// unknown coverage, and it has the quality of its largest file, as such a copy has today.
    #[test]
    fn a_show_with_every_file_beside_it_has_the_quality_of_its_largest_file() {
        let rec = added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![
                FileRecord {
                    quality: Some(quality(720, 3000)),
                    ..beside("BB/Pilot.mkv", 2_000, MediaKind::Series, 1396)
                },
                FileRecord {
                    quality: Some(quality(1080, 6000)),
                    ..beside("BB/Cats in the Bag.mkv", 3_000, MediaKind::Series, 1396)
                },
            ],
        );
        assert_eq!(
            rec.quality_of(MediaKind::Series, 1396),
            Some(&quality(1080, 6000))
        );
        let view = rec.copy_of(MediaKind::Series, 1396).unwrap();
        assert!(view.provides.is_empty());
        assert_eq!(view.quality, Some(quality(1080, 6000)));

        // A file beside a film gives the film no quality.
        let film_beside = added_directly(
            vec![film(37724, "Skyfall", "2012")],
            vec![FileRecord {
                quality: Some(quality(1080, 6000)),
                ..beside("Skyfall/Alternate.Cut.mkv", 900, MediaKind::Movie, 37724)
            }],
        );
        assert_eq!(film_beside.quality_of(MediaKind::Movie, 37724), None);
    }

    /// Rule 42 in a torrent of several titles: each show whose files all sit beside it has the
    /// quality of its own largest file, and a file beside a film with the show's TMDB id is not
    /// one of them.
    #[test]
    fn each_show_with_every_file_beside_it_has_the_quality_of_its_own_largest_file() {
        let rec = added_directly(
            vec![
                show(1396, "Breaking Bad", "2008"),
                show(1399, "Game of Thrones", "2011"),
                film(1396, "Same Number", "1998"),
            ],
            vec![
                FileRecord {
                    quality: Some(quality(720, 3000)),
                    ..beside("BB/Pilot.mkv", 2_000, MediaKind::Series, 1396)
                },
                FileRecord {
                    quality: Some(quality(1080, 3000)),
                    ..beside("BB/Cats in the Bag.mkv", 3_000, MediaKind::Series, 1396)
                },
                FileRecord {
                    quality: Some(quality(2160, 8000)),
                    ..beside("GoT/Winter Is Coming.mkv", 6_000, MediaKind::Series, 1399)
                },
                FileRecord {
                    quality: Some(quality(1080, 6000)),
                    ..film_file("Same.Number.mkv", 9_000, 1396)
                },
                FileRecord {
                    quality: Some(quality(480, 0)),
                    ..beside("Same.Number.Extras.mkv", 8_000, MediaKind::Movie, 1396)
                },
            ],
        );
        assert_eq!(
            rec.quality_of(MediaKind::Series, 1396),
            Some(&quality(1080, 3000))
        );
        assert_eq!(
            rec.quality_of(MediaKind::Series, 1399),
            Some(&quality(2160, 8000))
        );
        assert_eq!(
            rec.quality_of(MediaKind::Movie, 1396),
            Some(&quality(1080, 6000))
        );
    }

    /// `quality_files` names the files `quality_of` reads the copy's quality from, which the store
    /// writes a quality to: a file placed on no episode supplies none, so a show whose only such
    /// file sits with files beside it reads the files beside it, as `episode_files` does.
    #[test]
    fn quality_files_names_the_files_quality_of_reads() {
        let rec = added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![
                FileRecord {
                    placement: Placement::Episodes {
                        tmdb_id: 1396,
                        episodes: Vec::new(),
                    },
                    quality: Some(quality(2160, 9000)),
                    ..beside("BB/Extras.mkv", 9_000, MediaKind::Series, 1396)
                },
                FileRecord {
                    quality: Some(quality(720, 3000)),
                    ..beside("BB/Pilot.mkv", 2_000, MediaKind::Series, 1396)
                },
            ],
        );
        assert_eq!(rec.quality_files(MediaKind::Series, 1396), vec![1]);
        assert_eq!(
            rec.quality_of(MediaKind::Series, 1396),
            Some(&quality(720, 3000))
        );
        assert!(rec.episode_files(1396).is_empty());
    }

    #[test]
    fn unread_files_supply_only_the_record_s_one_title() {
        let pack = TorrentRecord {
            files: Files::Unread {
                episodes: vec![(1, 2), (1, 1), (1, 2)],
                quality: Some(quality(1080, 3000)),
            },
            ..added_directly(vec![show(1396, "Breaking Bad", "2008")], vec![])
        };
        assert_eq!(pack.episodes_of(1396), vec![(1, 1), (1, 2)]);
        assert_eq!(
            pack.quality_of(MediaKind::Series, 1396),
            Some(&quality(1080, 3000))
        );
        // Another show, or a film with the same TMDB id, gets nothing from it.
        assert!(pack.episodes_of(1399).is_empty());
        assert_eq!(pack.quality_of(MediaKind::Movie, 1396), None);

        // Of two titles, neither is the one the `Unread` episodes and quality belong to.
        let two = TorrentRecord {
            titles: vec![
                show(1396, "Breaking Bad", "2008"),
                show(1399, "Game of Thrones", "2011"),
            ],
            ..pack.clone()
        };
        assert!(two.episodes_of(1396).is_empty());
        assert_eq!(two.quality_of(MediaKind::Series, 1396), None);
    }

    /// Rule 31: a file DMM could not place is one placed on nothing that belongs beside no title or
    /// beside a show; a smaller file of a film, beside the film's copy, is not one, and nor is a
    /// file a person placed on nothing.
    #[test]
    fn a_file_beside_a_film_is_not_an_unplaced_file_and_one_beside_a_show_is() {
        let none = std::collections::HashSet::new();
        let skyfall = || film(37724, "Skyfall", "2012");
        let skyfall_file = || film_file("Skyfall/Skyfall.mkv", 9_000, 37724);

        let with_a_second_file = added_directly(
            vec![skyfall()],
            vec![
                skyfall_file(),
                beside("Skyfall/Alternate.Cut.mkv", 900, MediaKind::Movie, 37724),
            ],
        );
        assert!(!with_a_second_file.holds_unplaced_file(&none));

        let with_a_special = added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![
                episode_file("BB/S01E01.mkv", 2_000, 1396, &[(1, 1)]),
                beside("BB/Special.mkv", 900, MediaKind::Series, 1396),
            ],
        );
        assert!(with_a_special.holds_unplaced_file(&none));

        // An extra of an episode the torrent holds is left out on purpose.
        let with_an_extra = |code: &str| {
            let extra = format!("BB/Extras/Making {code}.mkv");
            let files = vec![
                episode_file("BB/S01E01.mkv", 2_000, 1396, &[(1, 1)]),
                beside(&extra, 900, MediaKind::Series, 1396),
            ];
            added_directly(vec![show(1396, "Breaking Bad", "2008")], files)
        };
        assert!(!with_an_extra("S01E01").holds_unplaced_file(&none));
        assert!(with_an_extra("S01E02").holds_unplaced_file(&none));

        let with_a_home_video = added_directly(
            vec![skyfall()],
            vec![skyfall_file(), unplaced("Home.Video.mkv", 300)],
        );
        assert!(with_a_home_video.holds_unplaced_file(&none));
        let set_to_nothing = ["Home.Video.mkv".to_string()].into();
        assert!(!with_a_home_video.holds_unplaced_file(&set_to_nothing));
    }

    /// A debrid service's listing of a torrent's `files`, `(path, bytes)`, each selected.
    fn listing(files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            files: (1u32..)
                .zip(files)
                .map(|(id, (path, bytes))| TorrentFile {
                    id,
                    path: path.to_string(),
                    bytes: *bytes,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Ruling 25: a record a move brought from Real-Debrid, which lists a torrent's files without
    /// its folder, takes the paths TorBox lists them under, each file matched by its name and its
    /// size, with its placement and its quality. Of two files with one name and size, each takes
    /// a listed file of its own. Listed at the same paths, nothing changes.
    #[test]
    fn a_record_takes_the_paths_the_new_listing_gives_its_files() {
        let with = |q, f: FileRecord| FileRecord {
            quality: Some(q),
            ..f
        };
        let mut rec = added_directly(
            vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
            ],
            vec![
                with(quality(2160, 8000), film_file("/Skyfall.mkv", 9_000, 37724)),
                with(quality(720, 3000), film_file("/Quantum.mkv", 7_000, 10764)),
                beside("/Extras/Clip.mkv", 800, MediaKind::Movie, 37724),
                beside("/More/Clip.mkv", 800, MediaKind::Movie, 37724),
            ],
        );
        let torbox = listing(&[
            ("Bond/Quantum.mkv", 7_000),
            ("Bond/Skyfall.mkv", 9_000),
            ("Bond/Extras/Clip.mkv", 800),
            ("Bond/More/Clip.mkv", 800),
        ]);

        assert!(rec.name_files_as_listed(&torbox));

        let named = added_directly(
            rec.titles.clone(),
            vec![
                with(
                    quality(2160, 8000),
                    film_file("Bond/Skyfall.mkv", 9_000, 37724),
                ),
                with(
                    quality(720, 3000),
                    film_file("Bond/Quantum.mkv", 7_000, 10764),
                ),
                beside("Bond/Extras/Clip.mkv", 800, MediaKind::Movie, 37724),
                beside("Bond/More/Clip.mkv", 800, MediaKind::Movie, 37724),
            ],
        );
        assert_eq!(rec, named);
        assert!(
            !rec.name_files_as_listed(&torbox),
            "named as listed already"
        );
        assert_eq!(rec, named);
    }

    /// TorBox lists "&" as "and" once it has fetched a torrent again: such a file is found by that
    /// name and its size. One of another size or name is not, nor one two listed files could be.
    #[test]
    fn a_file_listed_with_and_for_an_ampersand_is_found() {
        let listed = listing(&[
            ("L/Love and Robots_S01E02.mkv", 200),
            ("L/Love and Robots_S01E01.mkv", 100),
            ("L/A/Twin and One.mkv", 300),
            ("L/B/Twin and One.mkv", 300),
            ("L/Cover and Back.mkv", 401),
            ("L/Other.mkv", 500),
        ]);
        let recorded = [
            ("L/Love & Robots_S01E01.mkv", 100),
            ("L/Love & Robots_S01E02.mkv", 200),
            ("L/A/Twin & One.mkv", 300),
            ("L/Cover & Back.mkv", 400),
            ("L/One & Other.mkv", 500),
        ];
        assert_eq!(
            pair_with_listing(&listed, &recorded),
            [Some(1), Some(0), None, None, None]
        );
        // One file asked for alone is found the same way.
        for ((path, bytes), at) in recorded.iter().zip([Some(1), Some(0), None, None, None]) {
            assert_eq!(matching_file(&listed, path, *bytes), at, "{path}");
        }
    }

    /// Ruling 25 with two files of one name and size in different folders, as the episodes of two
    /// seasons can be: each is matched to the listed file under the same folders, whatever order
    /// the new listing gives them in, and keeps its own placement and quality. `listed_file`, which
    /// finds one file at a time, finds each its own too.
    #[test]
    fn files_of_one_name_and_size_are_told_apart_by_their_folders() {
        let with = |q, f: FileRecord| FileRecord {
            quality: Some(q),
            ..f
        };
        let mut rec = added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![
                with(
                    quality(1080, 6000),
                    episode_file("/S01/E01.mkv", 2_000, 1396, &[(1, 1)]),
                ),
                with(
                    quality(720, 3000),
                    episode_file("/S02/E01.mkv", 2_000, 1396, &[(2, 1)]),
                ),
            ],
        );
        let torbox = listing(&[("Show/S02/E01.mkv", 2_000), ("Show/S01/E01.mkv", 2_000)]);
        for (recorded, listed) in [
            ("/S01/E01.mkv", "Show/S01/E01.mkv"),
            ("/S02/E01.mkv", "Show/S02/E01.mkv"),
        ] {
            assert_eq!(
                listed_file(&torbox, recorded, 2_000).map(|f| f.path.as_str()),
                Some(listed)
            );
        }

        assert!(rec.name_files_as_listed(&torbox));

        assert_eq!(
            rec.files,
            Files::Read(vec![
                with(
                    quality(1080, 6000),
                    episode_file("Show/S01/E01.mkv", 2_000, 1396, &[(1, 1)]),
                ),
                with(
                    quality(720, 3000),
                    episode_file("Show/S02/E01.mkv", 2_000, 1396, &[(2, 1)]),
                ),
            ])
        );
    }

    /// Ruling 25 with two files of one name and size, one at the torrent's root and one in a
    /// folder, both sharing only their name with the folder-less path the other service gives the
    /// root file: the closest paths are paired first, so the file in the folder takes the listed
    /// file under that folder and the root file the one at the root, whatever order the record and
    /// the listing give them in. `listed_file` finds each its own too.
    #[test]
    fn the_closest_paths_are_paired_first() {
        let mut rec = added_directly(
            vec![film(37724, "Skyfall", "2012")],
            vec![
                film_file("/Skyfall.mkv", 9_000, 37724),
                beside("/Extras/Skyfall.mkv", 9_000, MediaKind::Movie, 37724),
            ],
        );
        let torbox = listing(&[
            ("Bond/Extras/Skyfall.mkv", 9_000),
            ("Bond/Skyfall.mkv", 9_000),
        ]);
        for (recorded, listed) in [
            ("/Skyfall.mkv", "Bond/Skyfall.mkv"),
            ("/Extras/Skyfall.mkv", "Bond/Extras/Skyfall.mkv"),
        ] {
            assert_eq!(
                listed_file(&torbox, recorded, 9_000).map(|f| f.path.as_str()),
                Some(listed)
            );
        }

        assert!(rec.name_files_as_listed(&torbox));

        assert_eq!(
            rec.files,
            Files::Read(vec![
                film_file("Bond/Skyfall.mkv", 9_000, 37724),
                beside("Bond/Extras/Skyfall.mkv", 9_000, MediaKind::Movie, 37724),
            ])
        );
    }

    /// A record whose only files the new listing holds are placed on nothing and beside no title
    /// would hold no title once the others went: its files become unread instead, and it keeps its
    /// titles, as when the listing holds none of its files.
    #[test]
    fn a_record_whose_listed_files_hold_no_title_has_them_read_afresh() {
        let skyfall = film(37724, "Skyfall", "2012");
        let mut rec = added_directly(
            vec![skyfall.clone()],
            vec![
                FileRecord {
                    quality: Some(quality(1080, 6000)),
                    ..film_file("/Skyfall.mkv", 9_000, 37724)
                },
                unplaced("/Home.Video.mkv", 300),
            ],
        );

        assert!(rec.name_files_as_listed(&listing(&[("Bond/Home.Video.mkv", 300)])));

        assert_eq!(rec.titles, vec![skyfall]);
        assert_eq!(
            rec.files,
            Files::Unread {
                episodes: vec![],
                quality: Some(quality(1080, 6000)),
            }
        );
    }

    /// Ruling 25: a recorded file the new listing does not hold is dropped with its placement, as a
    /// file no longer listed is (rule 16), and a title no file left holds goes with it; the other
    /// files keep theirs. A listing with no video file in it changes nothing.
    #[test]
    fn a_recorded_file_the_new_listing_does_not_hold_is_dropped() {
        let mut rec = added_directly(
            vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
            ],
            vec![
                film_file("/Skyfall.mkv", 9_000, 37724),
                film_file("/Quantum.mkv", 7_000, 10764),
            ],
        );
        let as_it_was = rec.clone();
        assert!(!rec.name_files_as_listed(&listing(&[("Bond/Bond.nfo", 1)])));
        assert_eq!(rec, as_it_was, "a listing with no video changes nothing");

        assert!(rec.name_files_as_listed(&listing(&[("Bond/Skyfall.mkv", 9_000)])));

        assert_eq!(
            rec,
            added_directly(
                vec![film(37724, "Skyfall", "2012")],
                vec![film_file("Bond/Skyfall.mkv", 9_000, 37724)],
            )
        );
    }

    /// A record none of whose files the new listing holds keeps its titles, and its files become
    /// unread, so the scan places what is listed afresh (rule 9) and the torrent is never left
    /// holding nothing; the copy of its one title keeps its episodes and quality meanwhile. A
    /// record whose files are unread has no paths to name.
    #[test]
    fn a_record_none_of_whose_files_is_listed_has_them_read_afresh() {
        let bb = show(1396, "Breaking Bad", "2008");
        let mut rec = added_directly(
            vec![bb.clone()],
            vec![FileRecord {
                quality: Some(quality(1080, 6000)),
                ..episode_file("/BB.S01E01.mkv", 2_000, 1396, &[(1, 1)])
            }],
        );

        assert!(rec.name_files_as_listed(&listing(&[("Other/Film.mkv", 5_000)])));

        assert_eq!(rec.titles, vec![bb]);
        assert_eq!(
            rec.files,
            Files::Unread {
                episodes: vec![(1, 1)],
                quality: Some(quality(1080, 6000)),
            }
        );
        assert!(!rec.name_files_as_listed(&listing(&[("Other/Film.mkv", 5_000)])));
    }

    /// Rule 7: a torrent that counts for nothing is shown and is no title's copy.
    #[test]
    fn a_record_that_is_only_shown_gives_no_copy() {
        let rec = TorrentRecord {
            shown_only: true,
            ..added_directly(
                vec![film(37724, "Skyfall", "2012")],
                vec![film_file("Skyfall/Skyfall.mkv", 9_000, 37724)],
            )
        };
        assert!(!rec.counts());
        assert!(rec.copies().is_empty());
        assert!(rec.copy_of(MediaKind::Movie, 37724).is_none());
        assert!(copies(&[("abc".to_string(), rec.clone())]).is_empty());
        // The tree still shows it.
        assert_eq!(rec.placed().map(|p| p.files.len()), Some(1));
    }

    /// A record that is only shown still names the request its files are placed for, the one its
    /// copy gives once it counts.
    #[test]
    fn a_record_that_is_only_shown_still_names_its_request() {
        let bb = show(1396, "Breaking Bad", "2008");
        let fetched_bb = TorrentRecord {
            fetched_for: Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 1396,
                season: Some(1),
                episode: Some(2),
            }),
            ..fetched(
                &bb,
                vec![bb.clone()],
                vec![episode_file("BB/S01E02.mkv", 2_000, 1396, &[(1, 2)])],
            )
        };
        let shown = TorrentRecord {
            shown_only: true,
            ..fetched_bb.clone()
        };
        let request = shown
            .request_for(MediaKind::Series, 1396)
            .expect("a request");
        assert_eq!((request.season, request.episode), (Some(1), Some(2)));
        assert_eq!(request.imdb_id, bb.imdb_id);
        assert_eq!(request.original_language, bb.original_language);
        assert_eq!(request.metadata, bb.metadata());
        assert!(shown.copy_of(MediaKind::Series, 1396).is_none());
        let counted = fetched_bb.copy_of(MediaKind::Series, 1396).unwrap().request;
        assert_eq!(
            serde_json::to_value(&counted).unwrap(),
            serde_json::to_value(&request).unwrap()
        );
        assert!(shown.request_for(MediaKind::Movie, 1396).is_none());
    }

    /// Rule 7: a torrent of which DMM could place no file has a record, and the tree shows it, but
    /// it is no title's copy.
    #[test]
    fn a_record_with_no_title_gives_no_copy() {
        let rec = added_directly(vec![], vec![unplaced("Home.Video.mkv", 300)]);
        assert!(rec.counts());
        assert!(rec.copies().is_empty());
        assert!(rec.primary().is_none());
        assert!(copies(&[("abc".to_string(), rec.clone())]).is_empty());
        // The tree still shows it.
        assert_eq!(
            rec.placed(),
            Some(Placed {
                titles: vec![],
                files: vec![unplaced("Home.Video.mkv", 300)],
            })
        );
    }

    #[test]
    fn the_primary_title_is_the_one_it_was_fetched_for() {
        let skyfall = film(37724, "Skyfall", "2012");
        let quantum = film(10764, "Quantum of Solace", "2008");
        let both = vec![skyfall.clone(), quantum.clone()];
        let files = vec![
            film_file("Bond/Skyfall.mkv", 9_000, 37724),
            film_file("Bond/Quantum.of.Solace.mkv", 7_000, 10764),
        ];

        let rec = fetched(&quantum, both.clone(), files.clone());
        assert_eq!(rec.primary(), Some(&quantum));

        // Added directly, or fetched for a title it does not hold: its first title.
        assert_eq!(
            added_directly(both.clone(), files.clone()).primary(),
            Some(&skyfall)
        );
        let dr_no = film(646, "Dr. No", "1962");
        assert_eq!(
            fetched(&dr_no, both.clone(), files.clone()).primary(),
            Some(&skyfall)
        );

        // Only the title it was fetched for carries the episode it was fetched for.
        let bb = show(1396, "Breaking Bad", "2008");
        let rec = TorrentRecord {
            fetched_for: Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 1396,
                season: Some(1),
                episode: Some(1),
            }),
            ..fetched(
                &bb,
                vec![skyfall.clone(), bb.clone()],
                vec![
                    film_file("Skyfall.mkv", 9_000, 37724),
                    episode_file("BB/S01E01.mkv", 2_000, 1396, &[(1, 1)]),
                ],
            )
        };
        assert_eq!(rec.primary(), Some(&bb));
        let episode = rec.copy_of(MediaKind::Series, 1396).unwrap().request;
        assert_eq!((episode.season, episode.episode), (Some(1), Some(1)));
        let other = rec.copy_of(MediaKind::Movie, 37724).unwrap().request;
        assert_eq!((other.season, other.episode), (None, None));
    }

    /// A copy lost its episodes when its files are read, none is placed on an episode of the show,
    /// and one of them names only episodes TMDB does not list. Its view then names no episode it
    /// was fetched for, so it supplies none to the episode monitor; the request the scan places
    /// its files by keeps it. A copy of unknown coverage, whose files name no episode, has not.
    #[test]
    fn a_copy_that_lost_its_episodes_names_no_episode() {
        let heist = show(71446, "Money Heist", "2017");
        let netflix_cut = FileRecord {
            numbering: FileNumbering::NotInTmdb,
            ..beside("MH/S02E01.mkv", 1_000, MediaKind::Series, 71446)
        };
        let fetched_for_s02e01 = |files: Vec<FileRecord>| TorrentRecord {
            fetched_for: Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 71446,
                season: Some(2),
                episode: Some(1),
            }),
            ..fetched(&heist, vec![heist.clone()], files)
        };
        let asked = |rec: &TorrentRecord| {
            let request = rec.copy_of(MediaKind::Series, 71446).unwrap().request;
            (request.season, request.episode)
        };

        let lost = fetched_for_s02e01(vec![netflix_cut.clone()]);
        assert!(lost.lost_its_episodes(71446));
        assert_eq!(asked(&lost), (None, None));
        let placing = lost.request_for(MediaKind::Series, 71446).unwrap();
        assert_eq!((placing.season, placing.episode), (Some(2), Some(1)));
        assert!(!lost.lost_its_episodes(1396), "it holds no other show");

        let part_3 = FileRecord {
            numbering: FileNumbering::Translated,
            ..episode_file("MH/S03E01.mkv", 1_000, 71446, &[(2, 1)])
        };
        let placing_one = fetched_for_s02e01(vec![netflix_cut.clone(), part_3]);
        assert!(!placing_one.lost_its_episodes(71446));
        assert_eq!(asked(&placing_one), (Some(2), Some(1)));

        let unknown = fetched_for_s02e01(vec![beside(
            "MH/Finale.mkv",
            1_000,
            MediaKind::Series,
            71446,
        )]);
        assert!(!unknown.lost_its_episodes(71446));
        assert_eq!(asked(&unknown), (Some(2), Some(1)));

        let unread = TorrentRecord {
            files: Files::Unread {
                episodes: Vec::new(),
                quality: None,
            },
            ..lost.clone()
        };
        assert!(!unread.lost_its_episodes(71446));
    }
}
