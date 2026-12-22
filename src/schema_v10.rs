//! The rows of a version 9 database read as version 10 records: an owned record or a stored
//! identification as a torrent's record, a list entry from Trakt as one from setup, and a stored
//! account move with the origin of each release. Functions over the stored JSON for the schema
//! step, which touch no table; only [`carry_unowned`] reads the clock. The rule numbers are those of
//! the design
//! `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.

use serde::Deserialize;
use serde_json::Value;

use crate::acquire::FEATURE_MIN_BYTES;
use crate::numbering::{self, Ep, FileNumbering, Numbering};
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::store::{AcquireRequest, OwnedStatus};
use crate::torrents::{
    FetchedFor, FileRecord, Files, HeldTitle, Origin, Placed, Placement, TitleRef, TorrentRecord,
};
use crate::vfs::{self, MediaMetadata};

/// An `owned_hashes` row as version 9 wrote it. A row that does not decode as one is not carried
/// over, since version 9 could not read it either.
#[derive(Deserialize)]
struct OwnedRow {
    request: AcquireRequest,
    /// A row with none read as `Manual` in version 9, which is added directly.
    #[serde(default)]
    provenance: Provenance,
    added_at: u64,
    status: OwnedStatus,
    #[serde(default)]
    provides: Vec<(u32, u32)>,
    #[serde(default)]
    quality: Option<QualitySummary>,
}

/// How version 9 recorded who asked for a copy, in an owned row and in an item of a stored account
/// move.
#[derive(Default, Deserialize)]
struct Provenance {
    entries: Vec<ProvenanceEntry>,
}

/// One entry of a version 9 provenance. Which user asked is not kept.
#[derive(Deserialize)]
enum ProvenanceEntry {
    Manual,
    Watchlist {},
    InProgress {},
}

impl Provenance {
    /// Rule 48: a copy a list or a title being watched asked for was fetched; any other was added
    /// directly.
    fn origin(&self) -> Origin {
        let asked = self.entries.iter().any(|e| {
            matches!(
                e,
                ProvenanceEntry::Watchlist {} | ProvenanceEntry::InProgress {}
            )
        });
        if asked {
            Origin::Fetched
        } else {
            Origin::AddedDirectly
        }
    }
}

/// Rule 49: the video files of `info` ([`vfs::emittable_video_files`], in the order the debrid
/// service lists them) placed for its one `title` as version 9 read them. A film's largest file is
/// its copy and the others sit beside it (rule 11). A show's file is a copy of every episode
/// [`vfs::parse_se_all`] reads from its base name, a file with no code a copy of the episode
/// [`vfs::codeless_episode_files`] maps it to, and any other sits beside the show (rule 12). Each
/// copy takes `quality`, and a file beside the title takes none, except in a show's torrent none
/// of whose files is placed on an episode. Such a torrent is a copy of unknown coverage (rule 42),
/// which version 9 gave the quality of its largest file, so its files beside the show take
/// `quality`. Rule 12 asks the scan to read a show's files the same way.
pub(crate) fn place_by_v9_reading(
    info: &TorrentInfo,
    title: &HeldTitle,
    quality: Option<&QualitySummary>,
) -> Vec<FileRecord> {
    let videos = vfs::emittable_video_files(info);
    let placements = match title.kind {
        MediaKind::Movie => film_placements(&videos, title.tmdb_id),
        // Version 9 read every number as TMDB's.
        MediaKind::Series => show_placements(info, &videos, title.tmdb_id, None, None)
            .into_iter()
            .map(|(placement, _)| placement)
            .collect(),
    };
    let unknown_coverage = title.kind == MediaKind::Series
        && !placements
            .iter()
            .any(|p| matches!(p, Placement::Episodes { .. }));
    videos
        .iter()
        .zip(placements)
        .map(|(f, placement)| FileRecord {
            path: f.path.clone(),
            bytes: f.bytes,
            quality: match placement {
                Placement::Nothing { .. } if !unknown_coverage => None,
                Placement::Nothing { .. } | Placement::Film { .. } | Placement::Episodes { .. } => {
                    quality.cloned()
                }
            },
            placement,
            numbering: FileNumbering::AsNamed,
        })
        .collect()
}

/// The placement of each of a film's `videos`: the largest is the copy, the last of equally large
/// ones as version 9's selection repoint took the largest and the account mirror takes it, and the
/// others sit beside the film.
pub(crate) fn film_placements(videos: &[&TorrentFile], tmdb_id: u64) -> Vec<Placement> {
    let copy = videos
        .iter()
        .enumerate()
        .max_by_key(|(_, f)| f.bytes)
        .map(|(i, _)| i);
    (0..videos.len())
        .map(|i| {
            if Some(i) == copy {
                Placement::Film { tmdb_id }
            } else {
                beside_title(MediaKind::Movie, tmdb_id)
            }
        })
        .collect()
}

/// The placement of each of a show's `videos`, with how its name was read: the episodes its name
/// gives, read in one numbering for those of them in one name group of `info`
/// ([`numbering::read_by_name_group`], as the check reads them) under the show's translation
/// `numbering`, for a release fetched for the episode `searched`. A file the reading gives no
/// episode sits beside the show. `videos` are every file of the one show in the release that no
/// correction names, since they choose the numbering together. With no translation each file is a
/// copy of the episode codes of its base name, else of the episode the code-less mapping of `info`
/// gives it.
pub(crate) fn show_placements(
    info: &TorrentInfo,
    videos: &[&TorrentFile],
    tmdb_id: u64,
    numbering: Option<&Numbering>,
    searched: Option<Ep>,
) -> Vec<(Placement, FileNumbering)> {
    let reading = numbering::read_by_name_group(info, videos, numbering, searched);
    videos
        .iter()
        .map(|f| {
            let episodes = reading.episodes_of(&f.path);
            let placement = if episodes.is_empty() {
                beside_title(MediaKind::Series, tmdb_id)
            } else {
                Placement::Episodes {
                    tmdb_id,
                    episodes: episodes.to_vec(),
                }
            };
            (placement, reading.numbering_of(&f.path))
        })
        .collect()
}

fn beside_title(kind: MediaKind, tmdb_id: u64) -> Placement {
    Placement::Nothing {
        beside: Some(TitleRef { kind, tmdb_id }),
    }
}

/// The titles and files of `info` under a stored identification, placed as version 9 showed them
/// ([`place_by_v9_reading`]). The title has the identification's name, year and TMDB id, and no
/// IMDB id or languages; the torrent holds it when it lists a video file (rule 5). An
/// identification with no TMDB id gives no title, and each file is a copy of nothing.
pub(crate) fn placed_as_v9(info: &TorrentInfo, metadata: &MediaMetadata) -> Placed {
    let Some(title) = held_title_of(metadata) else {
        let files = vfs::emittable_video_files(info)
            .into_iter()
            .map(|f| FileRecord {
                path: f.path.clone(),
                bytes: f.bytes,
                placement: Placement::Nothing { beside: None },
                quality: None,
                numbering: FileNumbering::AsNamed,
            })
            .collect();
        return Placed {
            titles: Vec::new(),
            files,
        };
    };
    let files = place_by_v9_reading(info, &title, None);
    let titles = if files.is_empty() {
        Vec::new()
    } else {
        vec![title]
    };
    Placed { titles, files }
}

/// The title a stored identification names, as a record holds it: its name, year and TMDB id, with
/// no IMDB id or languages, which an identification does not hold. `None` for an identification
/// with no TMDB id.
pub(crate) fn held_title_of(metadata: &MediaMetadata) -> Option<HeldTitle> {
    Some(HeldTitle {
        kind: MediaKind::from(&metadata.media_type),
        tmdb_id: vfs::tmdb_id_of(metadata)?,
        title: metadata.title.clone(),
        year: metadata.year.clone(),
        imdb_id: String::new(),
        original_language: None,
        spoken_languages: None,
    })
}

/// Rule 36, for a torrent in the account: more than one of the files the debrid service holds of
/// it (the selected ones) is a video of feature length ([`FEATURE_MIN_BYTES`]). The conversion's
/// own test, on purpose, so that a later change to the scan cannot change how an old database is
/// read.
pub(crate) fn holds_several_films(info: &TorrentInfo) -> bool {
    info.files
        .iter()
        .filter(|f| f.selected == 1 && vfs::is_video_file(&f.path) && f.bytes >= FEATURE_MIN_BYTES)
        .count()
        > 1
}

/// Rules 48 to 50: an `owned_hashes` row as the record of its torrent, which holds the one title
/// the row's request names. `has_authoritative_row` says whether the hash has an
/// `authoritative_ids` row, and `info` is the stored identification's file list, if any. `None`
/// for a row that does not decode as version 9 wrote it.
///
/// The record is fetched when the row's provenance holds a `Watchlist` or an `InProgress` entry or
/// the hash has the row. `fetched_for` is the row's request when the record is fetched, and also
/// when the request names a season or an episode, so the per-title view gives back the request the
/// row held: an account move wrote a pack added directly with its first episode in the request.
/// Its files are placed from `info` with the row's quality ([`place_by_v9_reading`]), and stay
/// unread with the row's `provides` and quality when `info` is `None`, lists no video file that can
/// be shown, or holds several films for a film's row.
pub(crate) fn convert_owned(
    row: &Value,
    has_authoritative_row: bool,
    info: Option<&TorrentInfo>,
) -> Option<TorrentRecord> {
    let row = OwnedRow::deserialize(row).ok()?;
    let origin = if has_authoritative_row {
        Origin::Fetched
    } else {
        row.provenance.origin()
    };
    let req = &row.request;
    let title = HeldTitle::from_request(req);
    let files = match info {
        Some(info) if files_can_be_placed(info, req.kind) => {
            Files::Read(place_by_v9_reading(info, &title, row.quality.as_ref()))
        }
        _ => Files::Unread {
            episodes: row.provides,
            quality: row.quality,
        },
    };
    let names_an_episode = req.season.is_some() || req.episode.is_some();
    Some(TorrentRecord {
        origin,
        added_at: row.added_at,
        first_written: None,
        status: row.status,
        fetched_for: (origin == Origin::Fetched || names_an_episode).then_some(FetchedFor {
            kind: req.kind,
            tmdb_id: req.tmdb_id,
            season: req.season,
            episode: req.episode,
        }),
        shown_only: false,
        titles: vec![title],
        files,
        re_added: None,
    })
}

/// Whether an owned record of a `kind` title has its files placed from `info` (rule 50): `info`
/// lists a video file that can be shown, and for a film it does not hold several films.
fn files_can_be_placed(info: &TorrentInfo, kind: MediaKind) -> bool {
    !vfs::emittable_video_files(info).is_empty()
        && !(kind == MediaKind::Movie && holds_several_films(info))
}

/// Rule 50: a stored identification with no owned record, an unmatched torrent or one that counts
/// for nothing (rule 7), carried so the torrent stays in the tree. The schema step decides whether
/// an identification is carried at all: it leaves out the ones the account mirror refuses for a
/// reason that stands (no video file that can be shown, a removal mark, an open staging intent),
/// which the scan records, or not, as today. The record is added directly, settled and placed by
/// [`placed_as_v9`], and takes the time it is converted, as the account mirror records a torrent
/// when it adopts it. It is shown only, and counts for nothing, when the identification has a TMDB
/// id; the scan will make it count once it finds the hash is not blacklisted.
pub(crate) fn carry_unowned(info: &TorrentInfo, metadata: &MediaMetadata) -> TorrentRecord {
    let Placed { titles, files } = placed_as_v9(info, metadata);
    TorrentRecord {
        origin: Origin::AddedDirectly,
        added_at: crate::now_unix_secs(),
        first_written: None,
        status: OwnedStatus::Verified,
        fetched_for: None,
        shown_only: vfs::tmdb_id_of(metadata).is_some(),
        titles,
        files: Files::Read(files),
        re_added: None,
    }
}

/// Rule 51: the path of the file `rec` places as the film `tmdb_id`, which the film's `selection`
/// slot names. `None` when it places none, as while its files are unread.
pub(crate) fn film_slot_path(rec: &TorrentRecord, tmdb_id: u64) -> Option<String> {
    rec.film_copy(tmdb_id).map(|f| f.path.clone())
}

/// Rule 53: a `watchlist` row whose origin is `Trakt`, with the origin `Setup`. `None` for any other
/// row, which stays as it is.
pub(crate) fn convert_list_entry(row: &Value) -> Option<Value> {
    if row.get("origin")?.as_str()? != "Trakt" {
        return None;
    }
    let mut entry = row.clone();
    entry["origin"] = Value::from("Setup");
    Some(entry)
}

/// Rule 54: whether a `blacklist` row is a `MoviePack` rejection.
pub(crate) fn is_movie_pack_row(row: &Value) -> bool {
    row.get("reason").and_then(Value::as_str) == Some("MoviePack")
}

/// Rule 55: the stored account move's state with each waiting item's `provenance` read as an owned
/// row's is when its hash has no `authoritative_ids` row, and written as `origin`. The rest of the
/// state is kept as it was. `None` for a state version 9 could not read: one that is not an
/// object, whose `waiting` is not a list, or with an item that is not an object or whose provenance
/// does not decode.
pub(crate) fn convert_move(state: &Value) -> Option<Value> {
    let mut state = state.clone();
    if let Some(waiting) = state.as_object_mut()?.get_mut("waiting") {
        for item in waiting.as_array_mut()? {
            let item = item.as_object_mut()?;
            let origin = match item.remove("provenance") {
                Some(provenance) => Provenance::deserialize(&provenance).ok()?.origin(),
                None => Origin::AddedDirectly,
            };
            item.insert("origin".to_string(), serde_json::to_value(origin).ok()?);
        }
    }
    Some(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrents::fixtures::{beside, episode_file, film_file, unplaced};
    use crate::torrents::TitleCopy;
    use crate::vfs::MediaType;
    use serde_json::json;

    const GB: u64 = 1_000_000_000;

    /// A film DMM fetched for a list, as version 9 wrote its `owned_hashes` row. Its hash has an
    /// `authoritative_ids` row.
    const FETCHED_FILM: &str = r#"{
        "request": {
            "imdb_id": "tt1074638",
            "tmdb_id": 37724,
            "kind": "Movie",
            "season": null,
            "episode": null,
            "original_language": "en",
            "spoken_languages": ["en", "tr"],
            "metadata": {
                "title": "Skyfall",
                "year": "2012",
                "media_type": "Movie",
                "external_id": "tmdb:37724"
            }
        },
        "provenance": {"entries": [{"Watchlist": {"user": "5f2a9c1e0b7d4a63"}}]},
        "added_at": 1765000000,
        "status": "Verified",
        "provides": [],
        "quality": {
            "cached": true,
            "source_tier": 6000,
            "resolution": 1080,
            "score": 120,
            "unverified": false
        }
    }"#;

    /// A season pack DMM fetched for its first episode, as version 9 wrote its row: `observe`
    /// recorded every episode its files supply. Its hash has an `authoritative_ids` row.
    const FETCHED_PACK: &str = r#"{
        "request": {
            "imdb_id": "tt0903747",
            "tmdb_id": 1396,
            "kind": "Series",
            "season": 1,
            "episode": 1,
            "original_language": "en",
            "spoken_languages": ["en", "es"],
            "metadata": {
                "title": "Breaking Bad",
                "year": "2008",
                "media_type": "Show",
                "external_id": "tmdb:1396"
            }
        },
        "provenance": {"entries": [{"Watchlist": {"user": "5f2a9c1e0b7d4a63"}}]},
        "added_at": 1765000100,
        "status": "Verified",
        "provides": [[1, 1], [1, 2], [1, 3]],
        "quality": {
            "cached": true,
            "source_tier": 5000,
            "resolution": 1080,
            "score": 95,
            "unverified": false
        }
    }"#;

    /// A complete series a user added at the debrid service, as the account mirror wrote its row
    /// in version 9: no provenance entry, no episode asked for, no languages, and `provides` read
    /// from the episode codes in file order.
    const HAND_ADDED_SERIES: &str = r#"{
        "request": {
            "imdb_id": "tt2155025",
            "tmdb_id": 63404,
            "kind": "Series",
            "season": null,
            "episode": null,
            "original_language": null,
            "spoken_languages": null,
            "metadata": {
                "title": "Taskmaster",
                "year": "2015",
                "media_type": "Show",
                "external_id": "tmdb:63404"
            }
        },
        "provenance": {"entries": []},
        "added_at": 1765000200,
        "status": "Verified",
        "provides": [[1, 1], [10, 1], [2, 1]],
        "quality": {
            "cached": true,
            "source_tier": 3000,
            "resolution": 720,
            "score": 40,
            "unverified": false
        }
    }"#;

    /// A pack a user added at the debrid service, as an account move wrote its row in the new
    /// account in version 9: still coming in, and asked for by the first episode it supplies.
    const MOVED_PACK: &str = r#"{
        "request": {
            "imdb_id": "tt0903747",
            "tmdb_id": 1396,
            "kind": "Series",
            "season": 1,
            "episode": 1,
            "original_language": null,
            "spoken_languages": null,
            "metadata": {
                "title": "Breaking Bad",
                "year": "2008",
                "media_type": "Show",
                "external_id": "tmdb:1396"
            }
        },
        "provenance": {"entries": []},
        "added_at": 1765000500,
        "status": "Pending",
        "provides": [[1, 1], [1, 2], [1, 3]],
        "quality": null
    }"#;

    /// A single episode a user added at the debrid service, as the account mirror wrote its row in
    /// version 9: its file names the episode by an absolute number and no code, so `provides` is
    /// empty.
    const HAND_ADDED_EPISODE: &str = r#"{
        "request": {
            "imdb_id": "",
            "tmdb_id": 209867,
            "kind": "Series",
            "season": null,
            "episode": null,
            "original_language": null,
            "spoken_languages": null,
            "metadata": {
                "title": "Frieren: Beyond Journey's End",
                "year": "2023",
                "media_type": "Show",
                "external_id": "tmdb:209867"
            }
        },
        "provenance": {"entries": []},
        "added_at": 1765000300,
        "status": "Verified",
        "provides": [],
        "quality": {
            "cached": true,
            "source_tier": 4000,
            "resolution": 1080,
            "score": 80,
            "unverified": false
        }
    }"#;

    /// The same episode as DMM would have fetched it for a list: `observe` recorded the episode
    /// the file names. Its hash has an `authoritative_ids` row.
    const FETCHED_EPISODE: &str = r#"{
        "request": {
            "imdb_id": "tt22248376",
            "tmdb_id": 209867,
            "kind": "Series",
            "season": 1,
            "episode": 12,
            "original_language": "ja",
            "spoken_languages": ["ja"],
            "metadata": {
                "title": "Frieren: Beyond Journey's End",
                "year": "2023",
                "media_type": "Show",
                "external_id": "tmdb:209867"
            }
        },
        "provenance": {"entries": [{"Watchlist": {"user": "5f2a9c1e0b7d4a63"}}]},
        "added_at": 1765000400,
        "status": "Verified",
        "provides": [[1, 12]],
        "quality": {
            "cached": true,
            "source_tier": 4000,
            "resolution": 1080,
            "score": 80,
            "unverified": false
        }
    }"#;

    /// A documentary series a user added at the debrid service, as the account mirror wrote its
    /// row in version 9: no file carries an episode code, so `provides` is empty, and the quality
    /// is that of its largest file.
    const HAND_ADDED_UNCODED: &str = r#"{
        "request": {
            "imdb_id": "tt5491994",
            "tmdb_id": 68595,
            "kind": "Series",
            "season": null,
            "episode": null,
            "original_language": null,
            "spoken_languages": null,
            "metadata": {
                "title": "Planet Earth II",
                "year": "2016",
                "media_type": "Show",
                "external_id": "tmdb:68595"
            }
        },
        "provenance": {"entries": []},
        "added_at": 1765000600,
        "status": "Verified",
        "provides": [],
        "quality": {
            "cached": true,
            "source_tier": 5000,
            "resolution": 2160,
            "score": 110,
            "unverified": false
        }
    }"#;

    const SKYFALL_EXTRA: &str =
        "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.Alternate.Opening.1080p.mkv";
    const SKYFALL_FEATURE: &str =
        "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv";
    const BB_DOUBLE: &str =
        "Breaking.Bad.S01.1080p.BluRay/Breaking.Bad.S01E01E02.Pilot.1080p.BluRay.mkv";
    const BB_THIRD: &str = "Breaking.Bad.S01.1080p.BluRay/Breaking.Bad.S01E03.1080p.BluRay.mkv";
    const BB_SPECIAL: &str = "Breaking.Bad.S01.1080p.BluRay/Breaking.Bad.Original.Minisodes.mkv";
    const FRIEREN_12: &str = "[SubsPlease] Sousou no Frieren - 12 (1080p) [8A1F33C2].mkv";

    fn row(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    /// A torrent as the debrid service lists it: every file selected, and no Real-Debrid links,
    /// as TorBox lists one.
    fn torrent(files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            id: "T1".to_string(),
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

    /// The Skyfall release: the feature, a smaller video beside it, a subtitle and a sample.
    fn skyfall_torrent() -> TorrentInfo {
        torrent(&[
            (SKYFALL_EXTRA, 400_000_000),
            (SKYFALL_FEATURE, 9 * GB),
            (
                "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.srt",
                90_000,
            ),
            (
                "Skyfall.2012.1080p.BluRay.x264/Sample/skyfall.sample.mkv",
                60_000_000,
            ),
        ])
    }

    /// A season pack with a file of two episodes and a special that maps to no episode.
    fn pack_torrent() -> TorrentInfo {
        torrent(&[
            (BB_DOUBLE, 2_400_000_000),
            (BB_THIRD, 1_200_000_000),
            (BB_SPECIAL, 300_000_000),
        ])
    }

    fn series_torrent() -> TorrentInfo {
        torrent(&[
            (
                "Taskmaster.Complete/Season 1/Taskmaster.S01E01.720p.mkv",
                900_000_000,
            ),
            (
                "Taskmaster.Complete/Season 10/Taskmaster.S10E01.720p.mkv",
                950_000_000,
            ),
            (
                "Taskmaster.Complete/Season 2/Taskmaster.S02E01.720p.mkv",
                920_000_000,
            ),
        ])
    }

    fn quality_of(row: &Value) -> QualitySummary {
        serde_json::from_value(row["quality"].clone()).unwrap()
    }

    fn with_quality(file: FileRecord, quality: &QualitySummary) -> FileRecord {
        FileRecord {
            quality: Some(quality.clone()),
            ..file
        }
    }

    fn skyfall() -> HeldTitle {
        HeldTitle {
            kind: MediaKind::Movie,
            tmdb_id: 37724,
            title: "Skyfall".to_string(),
            year: Some("2012".to_string()),
            imdb_id: "tt1074638".to_string(),
            original_language: Some("en".to_string()),
            spoken_languages: Some(vec!["en".to_string(), "tr".to_string()]),
        }
    }

    fn skyfall_metadata() -> MediaMetadata {
        MediaMetadata {
            title: "Skyfall".to_string(),
            year: Some("2012".to_string()),
            media_type: MediaType::Movie,
            external_id: Some("tmdb:37724".to_string()),
        }
    }

    fn breaking_bad_metadata() -> MediaMetadata {
        MediaMetadata {
            title: "Breaking Bad".to_string(),
            year: Some("2008".to_string()),
            media_type: MediaType::Show,
            external_id: Some("tmdb:1396".to_string()),
        }
    }

    /// The fields of a version 9 row the per-title view gives back, with the score every quality is
    /// written with now, whatever the row held (ruling 32 of the points plan). None of these rows
    /// states a codec.
    fn view_fields_of_row(row: &Value) -> Value {
        let mut quality = row["quality"].clone();
        if quality.is_object() {
            let of = |field: &str| quality[field].as_i64().unwrap();
            let ready = i64::from(quality["cached"].as_bool().unwrap());
            let score = ready * 1_000_000 + of("source_tier") + of("resolution") * 100;
            quality["score"] = json!(score);
        }
        json!({
            "request": row["request"],
            "provides": row["provides"],
            "quality": quality,
            "status": row["status"],
            "added_at": row["added_at"],
        })
    }

    fn view_fields(view: &TitleCopy) -> Value {
        json!({
            "request": view.request,
            "provides": view.provides,
            "quality": view.quality,
            "status": view.status,
            "added_at": view.added_at,
        })
    }

    #[test]
    fn a_fetched_film_becomes_a_record_with_its_largest_video_as_the_copy() {
        let film = row(FETCHED_FILM);
        let quality = quality_of(&film);
        let rec = convert_owned(&film, true, Some(&skyfall_torrent())).expect("a record");

        assert_eq!(
            rec,
            TorrentRecord {
                origin: Origin::Fetched,
                added_at: 1_765_000_000,
                first_written: None,
                status: OwnedStatus::Verified,
                fetched_for: Some(FetchedFor {
                    kind: MediaKind::Movie,
                    tmdb_id: 37724,
                    season: None,
                    episode: None,
                }),
                shown_only: false,
                titles: vec![skyfall()],
                // In the order the debrid service lists them; the subtitle and the sample are no
                // video files.
                files: Files::Read(vec![
                    beside(SKYFALL_EXTRA, 400_000_000, MediaKind::Movie, 37724),
                    with_quality(film_file(SKYFALL_FEATURE, 9 * GB, 37724), &quality),
                ]),
                re_added: None,
            }
        );
        assert_eq!(
            film_slot_path(&rec, 37724).as_deref(),
            Some(SKYFALL_FEATURE)
        );
        assert_eq!(film_slot_path(&rec, 10764), None);

        // Of two equally large videos, the last one listed is the copy, as the selection repoint
        // and the account mirror's quality take the largest.
        let tied = torrent(&[("Skyfall.A.mkv", 9 * GB), ("Skyfall.B.mkv", 9 * GB)]);
        assert_eq!(
            place_by_v9_reading(&tied, &skyfall(), None),
            vec![
                beside("Skyfall.A.mkv", 9 * GB, MediaKind::Movie, 37724),
                film_file("Skyfall.B.mkv", 9 * GB, 37724),
            ]
        );
    }

    #[test]
    fn a_show_pack_places_each_file_on_its_episodes() {
        let pack = row(FETCHED_PACK);
        let quality = quality_of(&pack);
        let rec = convert_owned(&pack, true, Some(&pack_torrent())).expect("a record");

        assert_eq!(
            rec.fetched_for,
            Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 1396,
                season: Some(1),
                episode: Some(1),
            })
        );
        assert_eq!(rec.titles.len(), 1);
        assert_eq!(rec.titles[0].tmdb_id, 1396);
        assert_eq!(
            rec.files,
            Files::Read(vec![
                with_quality(
                    episode_file(BB_DOUBLE, 2_400_000_000, 1396, &[(1, 1), (1, 2)]),
                    &quality
                ),
                with_quality(
                    episode_file(BB_THIRD, 1_200_000_000, 1396, &[(1, 3)]),
                    &quality
                ),
                beside(BB_SPECIAL, 300_000_000, MediaKind::Series, 1396),
            ])
        );
        assert_eq!(film_slot_path(&rec, 1396), None);

        // With no file placed on an episode the torrent is a copy of unknown coverage (rule 42),
        // and the files beside the show carry its quality.
        let uncoded = torrent(&[
            (
                "Planet.Earth.II.2016.2160p/Planet.Earth.II.Islands.2160p.mkv",
                6 * GB,
            ),
            (
                "Planet.Earth.II.2016.2160p/Planet.Earth.II.Mountains.2160p.mkv",
                5 * GB,
            ),
        ]);
        let planet_earth = HeldTitle {
            kind: MediaKind::Series,
            tmdb_id: 68595,
            title: "Planet Earth II".to_string(),
            year: Some("2016".to_string()),
            imdb_id: String::new(),
            original_language: None,
            spoken_languages: None,
        };
        assert_eq!(
            place_by_v9_reading(&uncoded, &planet_earth, Some(&quality)),
            vec![
                with_quality(
                    beside(
                        "Planet.Earth.II.2016.2160p/Planet.Earth.II.Islands.2160p.mkv",
                        6 * GB,
                        MediaKind::Series,
                        68595
                    ),
                    &quality
                ),
                with_quality(
                    beside(
                        "Planet.Earth.II.2016.2160p/Planet.Earth.II.Mountains.2160p.mkv",
                        5 * GB,
                        MediaKind::Series,
                        68595
                    ),
                    &quality
                ),
            ]
        );
        // Converted, such a torrent's view has the row's quality, and equals the row.
        let v9 = row(HAND_ADDED_UNCODED);
        let rec = convert_owned(&v9, false, Some(&uncoded)).expect("a record");
        let view = rec.copy_of(MediaKind::Series, 68595).expect("a copy");
        assert_eq!(view.quality, Some(quality_of(&v9)));
        assert_eq!(view_fields(&view), view_fields_of_row(&v9));
    }

    #[test]
    fn a_hand_added_copy_with_a_codeless_file_is_read_as_a_fetched_copy_is() {
        let episode = torrent(&[(FRIEREN_12, 1_400_000_000)]);
        let hand_added = row(HAND_ADDED_EPISODE);
        let quality = quality_of(&hand_added);

        let by_hand = convert_owned(&hand_added, false, Some(&episode)).expect("a record");
        let fetched = convert_owned(&row(FETCHED_EPISODE), true, Some(&episode)).expect("a record");

        let placed = Files::Read(vec![with_quality(
            episode_file(FRIEREN_12, 1_400_000_000, 209867, &[(1, 12)]),
            &quality,
        )]);
        assert_eq!(by_hand.origin, Origin::AddedDirectly);
        assert_eq!(by_hand.files, placed);
        assert_eq!(fetched.files, placed);
        // Version 9 read episode codes alone for a hand-added copy; the record supplies the
        // episode the file names, as the fetched copy does.
        let view = by_hand.copy_of(MediaKind::Series, 209867).expect("a copy");
        assert_eq!(view.provides, vec![(1, 12)]);
    }

    #[test]
    fn a_manual_row_and_a_row_with_no_provenance_are_added_directly() {
        let mut manual = row(FETCHED_FILM);
        manual["provenance"] = row(r#"{"entries": ["Manual"]}"#);
        let mut no_provenance = row(FETCHED_FILM);
        no_provenance.as_object_mut().unwrap().remove("provenance");

        for row in [manual, no_provenance] {
            let rec = convert_owned(&row, false, None).expect("a record");
            assert_eq!(rec.origin, Origin::AddedDirectly, "{row}");
            assert_eq!(rec.fetched_for, None, "{row}");
            let view = rec.copy_of(MediaKind::Movie, 37724).expect("a copy");
            assert_eq!(view.origin, Origin::AddedDirectly);
        }
    }

    #[test]
    fn an_in_progress_row_is_fetched() {
        for provenance in [
            r#"{"entries": [{"InProgress": {"user": "5f2a9c1e0b7d4a63"}}]}"#,
            r#"{"entries": ["Manual", {"InProgress": {"user": "5f2a9c1e0b7d4a63"}}]}"#,
        ] {
            let mut in_progress = row(FETCHED_PACK);
            in_progress["provenance"] = row(provenance);
            let rec = convert_owned(&in_progress, false, None).expect("a record");
            assert_eq!(rec.origin, Origin::Fetched, "{provenance}");
            assert_eq!(
                rec.fetched_for,
                Some(FetchedFor {
                    kind: MediaKind::Series,
                    tmdb_id: 1396,
                    season: Some(1),
                    episode: Some(1),
                }),
                "{provenance}"
            );
        }
    }

    #[test]
    fn an_empty_provenance_with_an_authoritative_row_is_fetched() {
        let mut replacement = row(FETCHED_FILM);
        replacement["provenance"] = row(r#"{"entries": []}"#);

        let rec = convert_owned(&replacement, true, None).expect("a record");
        assert_eq!(rec.origin, Origin::Fetched);
        assert_eq!(
            rec.fetched_for,
            Some(FetchedFor {
                kind: MediaKind::Movie,
                tmdb_id: 37724,
                season: None,
                episode: None,
            })
        );

        // Without the row it was added directly, and so is a manual row only with one.
        let rec = convert_owned(&replacement, false, None).expect("a record");
        assert_eq!(rec.origin, Origin::AddedDirectly);
        let mut manual = row(FETCHED_FILM);
        manual["provenance"] = row(r#"{"entries": ["Manual"]}"#);
        assert_eq!(
            convert_owned(&manual, true, None).map(|r| r.origin),
            Some(Origin::Fetched)
        );
    }

    #[test]
    fn a_record_with_no_file_list_keeps_its_title_and_episodes_unread() {
        let pack = row(FETCHED_PACK);
        let unread = Files::Unread {
            episodes: vec![(1, 1), (1, 2), (1, 3)],
            quality: Some(quality_of(&pack)),
        };
        // No stored file list; a list with no file, as a lapsed TorBox entry gives; and a list
        // with no video file that can be shown.
        let lapsed = torrent(&[]);
        let archive = torrent(&[("Breaking.Bad.S01.1080p/Breaking.Bad.S01.part1.rar", 4 * GB)]);
        for info in [None, Some(&lapsed), Some(&archive)] {
            let rec = convert_owned(&pack, true, info).expect("a record");
            assert_eq!(rec.files, unread);
            assert_eq!(rec.titles.len(), 1);
            assert_eq!(rec.titles[0].title, "Breaking Bad");
            assert!(rec.holds(MediaKind::Series, 1396));
        }
    }

    #[test]
    fn a_film_record_whose_torrent_holds_several_films_is_left_unread() {
        let film = row(FETCHED_FILM);
        let bond = || {
            torrent(&[
                ("Bond.Collection/Skyfall.2012.1080p.mkv", 9 * GB),
                ("Bond.Collection/Quantum.of.Solace.2008.1080p.mkv", 7 * GB),
            ])
        };
        assert!(holds_several_films(&bond()));
        let rec = convert_owned(&film, true, Some(&bond())).expect("a record");
        assert_eq!(
            rec.files,
            Files::Unread {
                episodes: vec![],
                quality: Some(quality_of(&film)),
            }
        );
        assert_eq!(rec.titles, vec![skyfall()]);

        // Only the files the debrid service holds count: with one of the films not selected, the
        // torrent holds one film and its files are read.
        let mut one_selected = bond();
        one_selected.files[1].selected = 0;
        assert!(!holds_several_films(&one_selected));
        let rec = convert_owned(&film, true, Some(&one_selected)).expect("a record");
        assert!(rec.files_read());

        // A smaller video beside the film is no second film.
        assert!(!holds_several_films(&skyfall_torrent()));

        // A show's record is read, however many large files its pack holds.
        assert!(holds_several_films(&pack_torrent()));
        let rec = convert_owned(&row(FETCHED_PACK), true, Some(&pack_torrent())).expect("a record");
        assert!(rec.files_read());
    }

    #[test]
    fn an_identification_with_no_owned_record_is_carried_as_shown_only() {
        let before = crate::now_unix_secs();
        let rec = carry_unowned(&skyfall_torrent(), &skyfall_metadata());
        let after = crate::now_unix_secs();

        let identified = HeldTitle {
            kind: MediaKind::Movie,
            tmdb_id: 37724,
            title: "Skyfall".to_string(),
            year: Some("2012".to_string()),
            imdb_id: String::new(),
            original_language: None,
            spoken_languages: None,
        };
        let files = vec![
            beside(SKYFALL_EXTRA, 400_000_000, MediaKind::Movie, 37724),
            film_file(SKYFALL_FEATURE, 9 * GB, 37724),
        ];
        assert!((before..=after).contains(&rec.added_at), "{}", rec.added_at);
        assert_eq!(
            rec,
            TorrentRecord {
                origin: Origin::AddedDirectly,
                added_at: rec.added_at,
                first_written: None,
                status: OwnedStatus::Verified,
                fetched_for: None,
                shown_only: true,
                titles: vec![identified.clone()],
                files: Files::Read(files.clone()),
                re_added: None,
            }
        );
        assert_eq!(
            placed_as_v9(&skyfall_torrent(), &skyfall_metadata()),
            Placed {
                titles: vec![identified],
                files,
            }
        );

        // A show's identification places the files by their episodes.
        let rec = carry_unowned(&pack_torrent(), &breaking_bad_metadata());
        assert!(rec.shown_only);
        assert_eq!(
            rec.titles
                .iter()
                .map(|t| (t.kind, t.tmdb_id))
                .collect::<Vec<_>>(),
            vec![(MediaKind::Series, 1396)]
        );
        assert_eq!(
            rec.files,
            Files::Read(vec![
                episode_file(BB_DOUBLE, 2_400_000_000, 1396, &[(1, 1), (1, 2)]),
                episode_file(BB_THIRD, 1_200_000_000, 1396, &[(1, 3)]),
                beside(BB_SPECIAL, 300_000_000, MediaKind::Series, 1396),
            ])
        );

        // A torrent that lists no video file holds no title (rule 5).
        // The step does not carry such an identification; carried, it is shown only by its TMDB id.
        let fileless = carry_unowned(&torrent(&[]), &skyfall_metadata());
        assert!(fileless.shown_only);
        assert!(fileless.titles.is_empty());
        assert_eq!(fileless.files, Files::Read(vec![]));
    }

    #[test]
    fn one_with_no_tmdb_id_as_a_record_with_no_title() {
        let unmatched = MediaMetadata {
            title: "Holiday 2019".to_string(),
            year: None,
            media_type: MediaType::Movie,
            external_id: None,
        };
        let home = torrent(&[
            ("Holiday 2019/Day.One.mp4", 2 * GB),
            ("Holiday 2019/Day.Two.mp4", 3 * GB),
        ]);
        let rec = carry_unowned(&home, &unmatched);
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert!(!rec.shown_only);
        assert!(rec.titles.is_empty());
        assert_eq!(
            rec.files,
            Files::Read(vec![
                unplaced("Holiday 2019/Day.One.mp4", 2 * GB),
                unplaced("Holiday 2019/Day.Two.mp4", 3 * GB),
            ])
        );
        assert!(rec.copies().is_empty());
    }

    #[test]
    fn the_view_of_a_converted_record_equals_the_v9_record() {
        for (json, kind, tmdb_id, info) in [
            (FETCHED_FILM, MediaKind::Movie, 37724, skyfall_torrent()),
            (FETCHED_PACK, MediaKind::Series, 1396, pack_torrent()),
        ] {
            let v9 = row(json);
            let rec = convert_owned(&v9, true, Some(&info)).expect("a record");
            let view = rec.copy_of(kind, tmdb_id).expect("a copy");
            assert_eq!(view_fields(&view), view_fields_of_row(&v9));
        }

        // The hand-added series: version 9 kept its episodes in the order of its files, and the
        // view lists the same episodes sorted.
        let v9 = row(HAND_ADDED_SERIES);
        let rec = convert_owned(&v9, false, Some(&series_torrent())).expect("a record");
        let view = rec.copy_of(MediaKind::Series, 63404).expect("a copy");
        let mut expected = view_fields_of_row(&v9);
        expected["provides"] = json!([[1, 1], [2, 1], [10, 1]]);
        assert_eq!(view_fields(&view), expected);
        assert_eq!(view.origin, Origin::AddedDirectly);

        // A pack added directly whose request names an episode keeps that episode in its request.
        let v9 = row(MOVED_PACK);
        let rec = convert_owned(&v9, false, None).expect("a record");
        let view = rec.copy_of(MediaKind::Series, 1396).expect("a copy");
        assert_eq!(view_fields(&view), view_fields_of_row(&v9));
        assert_eq!(view.origin, Origin::AddedDirectly);
    }

    #[test]
    fn a_real_debrid_file_with_no_link_is_not_one_of_the_record_s_files() {
        // Real-Debrid pairs its links with the selected files by position, and the second file has
        // none. It cannot be shown (rule 3), and version 9's tree never showed it, though the row
        // names its episode.
        let info = TorrentInfo {
            links: vec!["https://real-debrid.com/d/AAAAAAAAAAAAA".to_string()],
            ..torrent(&[(BB_DOUBLE, 2_400_000_000), (BB_THIRD, 1_200_000_000)])
        };
        let pack = row(FETCHED_PACK);
        let rec = convert_owned(&pack, true, Some(&info)).expect("a record");
        assert_eq!(
            rec.files,
            Files::Read(vec![with_quality(
                episode_file(BB_DOUBLE, 2_400_000_000, 1396, &[(1, 1), (1, 2)]),
                &quality_of(&pack)
            )])
        );
        let view = rec.copy_of(MediaKind::Series, 1396).expect("a copy");
        assert_eq!(view.provides, vec![(1, 1), (1, 2)]);
    }

    #[test]
    fn the_view_follows_the_stored_file_list_where_the_row_names_other_episodes() {
        // The stored list no longer holds the file of S01E03, which the row still names. The files
        // come from the stored list (rule 49), which is what version 9's tree showed.
        let pack = row(FETCHED_PACK);
        let relisted = torrent(&[(BB_DOUBLE, 2_400_000_000), (BB_SPECIAL, 300_000_000)]);
        let rec = convert_owned(&pack, true, Some(&relisted)).expect("a record");
        let view = rec.copy_of(MediaKind::Series, 1396).expect("a copy");
        assert_eq!(pack["provides"], json!([[1, 1], [1, 2], [1, 3]]));
        assert_eq!(view.provides, vec![(1, 1), (1, 2)]);
    }

    #[test]
    fn a_pending_row_with_a_stored_file_list_supplies_every_episode_its_files_carry() {
        // `observe` had not settled the pack, so the row names only the episode it was fetched
        // for. A stored identification means the torrent is complete, so its files are placed
        // (rule 6) and the record supplies every episode they carry.
        let pending = row(r#"{
                "request": {
                    "imdb_id": "tt0903747",
                    "tmdb_id": 1396,
                    "kind": "Series",
                    "season": 1,
                    "episode": 1,
                    "original_language": "en",
                    "spoken_languages": ["en", "es"],
                    "metadata": {
                        "title": "Breaking Bad",
                        "year": "2008",
                        "media_type": "Show",
                        "external_id": "tmdb:1396"
                    }
                },
                "provenance": {"entries": [{"Watchlist": {"user": "5f2a9c1e0b7d4a63"}}]},
                "added_at": 1765000700,
                "status": "Pending",
                "provides": [[1, 1]],
                "quality": {
                    "cached": true,
                    "source_tier": 5000,
                    "resolution": 1080,
                    "score": 95,
                    "unverified": false
                }
            }"#);
        let rec = convert_owned(&pending, true, Some(&pack_torrent())).expect("a record");
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert!(rec.files_read());
        let view = rec.copy_of(MediaKind::Series, 1396).expect("a copy");
        assert_eq!(view.status, OwnedStatus::Pending);
        assert_eq!(view.provides, vec![(1, 1), (1, 2), (1, 3)]);
    }

    #[test]
    fn a_row_that_does_not_decode_gives_nothing() {
        let film = row(FETCHED_FILM);
        let without = |key: &str| {
            let mut r = film.clone();
            r.as_object_mut().unwrap().remove(key);
            r
        };
        let with = |key: &str, value: &str| {
            let mut r = film.clone();
            r[key] = row(value);
            r
        };
        let mut wrong_request = film.clone();
        wrong_request["request"]["tmdb_id"] = json!("37724");
        for bad in [
            row("[]"),
            row("null"),
            row(r#""Skyfall""#),
            without("request"),
            without("status"),
            without("added_at"),
            with("status", r#""Settled""#),
            with("added_at", r#""yesterday""#),
            with("provenance", r#"{"entries": ["Trakt"]}"#),
            with("provenance", "{}"),
            with("provides", r#""all""#),
            with("quality", r#""1080p""#),
            wrong_request,
        ] {
            assert!(
                convert_owned(&bad, true, Some(&skyfall_torrent())).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_row_from_an_older_build_of_version_9_reads_with_its_defaults() {
        // Written before `provides`, `quality` and the request's `spoken_languages` existed.
        let old = row(r#"{
                "request": {
                    "imdb_id": "tt0903747",
                    "tmdb_id": 1396,
                    "kind": "Series",
                    "season": 1,
                    "episode": 1,
                    "original_language": "en",
                    "metadata": {
                        "title": "Breaking Bad",
                        "year": "2008",
                        "media_type": "Show",
                        "external_id": "tmdb:1396"
                    }
                },
                "provenance": {"entries": [{"InProgress": {"user": "5f2a9c1e0b7d4a63"}}]},
                "added_at": 1700000000,
                "status": "Verified"
            }"#);
        let rec = convert_owned(&old, false, None).expect("a record");
        assert_eq!(rec.origin, Origin::Fetched);
        assert_eq!(rec.titles[0].spoken_languages, None);
        assert_eq!(
            rec.files,
            Files::Unread {
                episodes: vec![],
                quality: None,
            }
        );

        // With a stored file list its files are read, and no file has a quality: neither the row
        // with none, nor a row as the build that added `provides` and `quality` wrote a fetch at
        // its add, still coming in with no episode and a null quality.
        let mut null_quality = old.clone();
        null_quality["status"] = json!("Pending");
        null_quality["provides"] = json!([]);
        null_quality["quality"] = Value::Null;
        for r in [&old, &null_quality] {
            let rec = convert_owned(r, false, Some(&pack_torrent())).expect("a record");
            assert_eq!(
                rec.files,
                Files::Read(vec![
                    episode_file(BB_DOUBLE, 2_400_000_000, 1396, &[(1, 1), (1, 2)]),
                    episode_file(BB_THIRD, 1_200_000_000, 1396, &[(1, 3)]),
                    beside(BB_SPECIAL, 300_000_000, MediaKind::Series, 1396),
                ]),
                "{r}"
            );
        }

        // A quality written before `unverified` existed reads as checked: a film fetched then, whose
        // request has no `spoken_languages` either.
        let early_quality = row(r#"{
                "request": {
                    "imdb_id": "tt1074638",
                    "tmdb_id": 37724,
                    "kind": "Movie",
                    "season": null,
                    "episode": null,
                    "original_language": "en",
                    "metadata": {
                        "title": "Skyfall",
                        "year": "2012",
                        "media_type": "Movie",
                        "external_id": "tmdb:37724"
                    }
                },
                "provenance": {"entries": [{"Watchlist": {"user": "5f2a9c1e0b7d4a63"}}]},
                "added_at": 1762000000,
                "status": "Verified",
                "provides": [],
                "quality": {"cached": true, "source_tier": 5000, "resolution": 1080, "score": 95}
            }"#);
        let rec = convert_owned(&early_quality, false, None).expect("a record");
        assert_eq!(
            rec.files,
            Files::Unread {
                episodes: vec![],
                quality: Some(QualitySummary {
                    cached: true,
                    source_tier: 5000,
                    resolution: 1080,
                    unverified: false,
                    ..Default::default()
                }),
            }
        );
    }

    #[test]
    fn a_trakt_entry_becomes_a_setup_entry_and_any_other_is_left() {
        let trakt = row(r#"{
                "user_id": "5f2a9c1e0b7d4a63",
                "media_type": "Show",
                "tmdb_id": 1396,
                "added_at": 1764000000,
                "origin": "Trakt",
                "keep_forever": true,
                "counts_from": 1764000000
            }"#);
        let mut setup = trakt.clone();
        setup["origin"] = json!("Setup");
        assert_eq!(convert_list_entry(&trakt), Some(setup));

        for origin in ["Ui", "StartedWatching", "Setup", "DirectAdd"] {
            let mut other = trakt.clone();
            other["origin"] = json!(origin);
            assert_eq!(convert_list_entry(&other), None, "{origin}");
        }
        assert_eq!(convert_list_entry(&row("[]")), None);
    }

    #[test]
    fn a_movie_pack_row_is_told_from_the_others() {
        assert!(is_movie_pack_row(&row(
            r#"{"reason": "MoviePack", "at": 1765000000}"#
        )));
        for other in [
            r#"{"reason": "WrongTitle", "at": 1765000000}"#,
            r#"{"reason": "EpisodeMissing", "at": 1765000000}"#,
            r#"{"reason": "moviepack", "at": 1765000000}"#,
            r#"{"at": 1765000000}"#,
            r#""MoviePack""#,
        ] {
            assert!(!is_movie_pack_row(&row(other)), "{other}");
        }
    }

    #[test]
    fn a_stored_move_keeps_its_items_and_gains_their_origin() {
        let item = |hash: &str, provenance: Option<&str>| {
            let mut item = row(r#"{
                    "hash": "",
                    "request": {
                        "imdb_id": "tt0903747",
                        "tmdb_id": 1396,
                        "kind": "Series",
                        "season": 1,
                        "episode": 1,
                        "original_language": "en",
                        "spoken_languages": null,
                        "metadata": {
                            "title": "Breaking Bad",
                            "year": "2008",
                            "media_type": "Show",
                            "external_id": "tmdb:1396"
                        }
                    },
                    "provides": [[1, 1], [1, 2]],
                    "quality": null,
                    "on_no_list": false,
                    "failed_adds": 1
                }"#);
            item["hash"] = json!(hash);
            if let Some(provenance) = provenance {
                item["provenance"] = row(provenance);
            }
            item
        };
        let state = |items: Vec<Value>| {
            json!({
                "waiting": items,
                "brought_over": 3,
                "given_up": 1,
                "several_films_left": 2,
            })
        };
        let with_origin = |mut item: Value, origin: &str| {
            item.as_object_mut().unwrap().remove("provenance");
            item["origin"] = json!(origin);
            item
        };

        let stored = [
            item(
                "a1",
                Some(r#"{"entries": [{"Watchlist": {"user": "u1"}}]}"#),
            ),
            item(
                "b2",
                Some(r#"{"entries": [{"InProgress": {"user": "u1"}}]}"#),
            ),
            item("c3", Some(r#"{"entries": ["Manual"]}"#)),
            item("d4", Some(r#"{"entries": []}"#)),
            item("e5", None),
        ];
        let origins = [
            "Fetched",
            "Fetched",
            "AddedDirectly",
            "AddedDirectly",
            "AddedDirectly",
        ];
        let converted = stored
            .iter()
            .cloned()
            .zip(origins)
            .map(|(item, origin)| with_origin(item, origin))
            .collect();
        assert_eq!(
            convert_move(&state(stored.to_vec())),
            Some(state(converted))
        );

        // A move with nothing waiting stays as it is.
        let done = row(r#"{"brought_over": 4, "given_up": 0}"#);
        assert_eq!(convert_move(&done), Some(done.clone()));

        // A state version 9 could not read is no move.
        for bad in [
            row("[]"),
            row(r#"{"waiting": {}}"#),
            row(r#"{"waiting": ["a1"]}"#),
            state(vec![item("a1", Some(r#"{"entries": ["Trakt"]}"#))]),
            state(vec![item("a1", Some("null"))]),
        ] {
            assert_eq!(convert_move(&bad), None, "{bad}");
        }
    }
}
