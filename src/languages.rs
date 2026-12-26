//! What the sound and subtitle languages of a file in the library mean (rules 12 to 20, 30, 34 and
//! 35 of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`): the tracks
//! read from a file are judged against the current settings and its title's languages each time the
//! answer is used. No I/O but [`keep`]'s, which writes an admin's decision to keep a file and gives
//! the file its slots.

use crate::acquire::{audio_unchecked, lang_req};
use crate::app_state::AppState;
use crate::config::{AudioReq, QualityPrefs, SubReq};
use crate::error::AppError;
use crate::points::{AKind, Channels, Codec, Picture, Points, Sound};
use crate::probe::{
    is_known_language_code, lang_eq, to_iso639_2, verify, wanted_sound, LangReq, Track, Verify,
    Video,
};
use crate::release::{Container, NamedKinds, NamedSound, QualitySummary, ReleaseInfo};
use crate::scraper::MediaKind;
use crate::store::{episode_slot, movie_slot, AcquireRequest, OwnedStatus, SelectionEntry};
use crate::torrents::{FileRecord, Files, HeldTitle, Origin, Placement, TitleRef, TorrentRecord};
use crate::users::UserRecord;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What was read from one file. The tracks are stored and not what they mean, so a changed setting
/// or a file moved to another title needs no new read (rule 14).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Reading {
    /// When the tracks were read. A later read that finds the same ones and adds the video or their
    /// sound leaves it (`Store::put_reading`).
    pub at: u64,
    /// The file's size, which with its name finds the file again in another debrid service's list.
    pub bytes: u64,
    /// Empty when the file was read and its tracks could not be parsed.
    pub tracks: Vec<Track>,
    /// When the upgrade engine last searched for a replacement and found nothing it could take
    /// (rule 30).
    #[serde(default)]
    pub searched_at: Option<u64>,
    /// `None` when the file was read before DMM read the picture: the job reads it once more
    /// ([`files_to_see`]), and its tracks stay valid meanwhile (rule 16 of the points design).
    #[serde(default)]
    pub video: Option<Video>,
    /// The tracks were read for the format and the channels of the sound too. `false` when the file
    /// was read before DMM read them: the job reads it once more, as for the picture (rule 39 of
    /// the points design). A track read for them may still say neither.
    #[serde(default)]
    pub sound_read: bool,
    /// The tracks were read for which of them is a commentary too ([`Track::commentary`]). `false`
    /// when the file was read before DMM read that ([`Self::may_hide_a_commentary`]).
    #[serde(default)]
    pub commentary_read: bool,
    /// The streams were read for what the container leaves out too: whether DD+ is Atmos, and the
    /// picture of HEVC. `false` when the file was read before DMM read them ([`Self::may_hide_atmos`],
    /// [`Self::may_hide_its_picture`]). A stream read for it may still not say.
    #[serde(default)]
    pub streams_read: bool,
    /// When the file was read last, where a later read left `at` as it was. `None` when `at` says
    /// it, and on a row of a build that did not store it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_at: Option<u64>,
}

impl Reading {
    /// When the file was read last, whatever for. `at` is when its languages became known.
    pub(crate) fn last_read(&self) -> u64 {
        self.last_read_at.unwrap_or(self.at)
    }

    /// Whether the file at `path` was read for everything `points` can judge it by: for its picture,
    /// and for its sound while that can make a difference (rules 19 and 40 of the points design),
    /// with whether its DD+ is Atmos while those two differ. Until then nothing is replaced, moved
    /// or deleted for what the file counts as.
    pub(crate) fn is_read_for(&self, path: &str, points: &Points) -> bool {
        self.video.is_some()
            && (self.sound_read || !points.sound_matters())
            && !(self.may_hide_atmos(path) && points.atmos_matters())
    }

    /// Whether this is enough to judge the file at `path` of a release the upgrade pass has staged:
    /// it was read for all that `points` can judge it by ([`Self::is_read_for`]), and hides neither
    /// its picture nor a commentary, by which a dub could pass. The release is not in the library yet, so no copy
    /// waits for the read of its file that is made where this is not enough.
    pub(crate) fn judges_a_staged_file(&self, path: &str, points: &Points) -> bool {
        self.is_read_for(path, points)
            && !self.may_hide_a_commentary(path)
            && !self.may_hide_its_picture()
    }

    /// Whether the file at `path` was read before DMM read which of its sound tracks is a
    /// commentary, and can hold one: the probe finds one only in an MKV, and one sound track alone
    /// is none. The job then reads it once more ([`files_to_see`]). No copy in the library waits
    /// for that read: until then every sound track counts as a sound of the film.
    fn may_hide_a_commentary(&self, path: &str) -> bool {
        !self.commentary_read
            && Container::from_name(path) == Container::Mkv
            && sound(&self.tracks).nth(1).is_some()
    }

    /// Whether the file at `path` was read for its sound before DMM read whether DD+ is Atmos, and
    /// has a DD+ track of which only its name could say it. In an MKV the sound itself says it. The
    /// job then reads the file once more ([`files_to_see`]).
    pub(crate) fn may_hide_atmos(&self, path: &str) -> bool {
        !self.streams_read
            && Container::from_name(path) == Container::Mkv
            && sound(&self.tracks).any(|t| t.format == Some(Sound::DdPlus))
    }

    /// Whether the file was read for its picture before DMM read that from an HEVC stream, and its
    /// container said nothing of it. The job then reads it once more ([`files_to_see`]). Few such
    /// files are anything but SDR, so no copy in the library waits for that read: until then the
    /// file has the picture its names give.
    fn may_hide_its_picture(&self) -> bool {
        let unsaid = |v: &Video| v.codec == Some(Codec::Hevc) && v.picture.is_none();
        !self.streams_read && self.video.as_ref().is_some_and(unsaid)
    }
}

/// Every stored reading: by lowercased hash, then path. `None` is a row that does not decode: its
/// file is read again, and until then it is due (rule 11).
pub type Readings = HashMap<String, HashMap<String, Option<Reading>>>;

/// An admin's decision to keep one file whatever its languages are (rules 33 to 37).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Keep {
    /// The admin's user id.
    pub by: String,
    /// Their name when they chose it, which a page still shows once the user is gone.
    pub by_name: String,
    pub at: u64,
    /// The file's size, which with its name finds the file again in another debrid service's list.
    pub bytes: u64,
    /// The slots of the film or episodes the decision has ended for (rule 37).
    #[serde(default)]
    pub ended_for: Vec<String>,
    /// The slots of the film or episodes the file was placed on when it was kept, empty for none.
    /// A pick ends the decision by these when the copy has no record to place the file by (ruling
    /// AH of the unread-files plan), so a copy that returns does not take back a slot a later pick
    /// took.
    #[serde(default)]
    pub slots: Vec<String>,
}

/// Every stored decision to keep a file: by lowercased hash, then path. `None` is a row that does
/// not decode: it keeps nothing (ruling AG of the unread-files plan), and the file is judged by its
/// languages.
pub type Keeps = HashMap<String, HashMap<String, Option<Keep>>>;

/// What a file counts as wherever copies are compared (rule 12).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Standing {
    /// The check passes. `stated` is false when it passes only by a sound track that states no
    /// language or whose language is assumed (rule 15).
    Passed {
        stated: bool,
    },
    /// Every sound track states a language the probe knows, and none is wanted.
    WrongSound,
    Unchecked(Why),
    /// Readable, and no reading yet (rule 16).
    Due,
    /// An admin keeps the file, so its languages are not judged (rule 34).
    Kept,
    /// Nothing to judge it by: a container the probe cannot parse. Its stored `unverified` decides.
    Unjudged,
}

/// Why a file that was read counts as unchecked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// The wanted subtitles are missing.
    Subtitles,
    /// The sound fails, but one of its tracks has an assumed language (rule 13) or a tag that names
    /// no language the probe knows, and may be in the wanted one.
    AssumedSound,
    /// There is no sound track, or no track could be read, at the check of its fetch or since.
    Tracks,
    /// The languages of the file's title were never fetched, so the wanted sound is not known.
    LanguageUnknown,
}

/// The files of `record` that the reading job reads for their languages, whether it has read them
/// yet or not (rule 1; [`files_to_see`] gives those it reads for their picture):
/// each file placed as a film or on an episode whose container the probe can parse, in a `Verified`
/// record that counts. A torrent DMM fetched that holds a single copy has none, since the check of
/// its fetch read that copy, unless `stored`, the readings of the torrent, hold a row that does not
/// decode and none of that copy (rule 11). Once the scan has placed a file, it is never
/// [`Standing::Due`] unless the job reads it for its languages.
pub fn files_to_read<'a>(
    record: &'a TorrentRecord,
    stored: Option<&HashMap<String, Option<Reading>>>,
) -> Vec<&'a FileRecord> {
    let mut copies = settled_copies(record);
    if record.origin == Origin::Fetched && copies.len() < 2 {
        // A damaged row keeps the path of another debrid service's list, so it may be this file's
        // whatever path it names (`Store::name_languages_as_listed`).
        let damaged = stored.is_some_and(|rows| rows.values().any(Option::is_none));
        let read = |f: &FileRecord| stored?.get(&f.path)?.as_ref();
        copies.retain(|f| damaged && read(f).is_none());
    }
    copies.retain(|f| Container::from_name(&f.path).is_verifiable());
    copies
}

/// The files of `record` that the reading job still has to read for their picture or their sound
/// (rules 16 and 39 of the points design): each file placed as a film or on an episode whose
/// container the probe can parse, in a `Verified` record that counts, that `stored`, the readings of
/// the torrent, hold no reading of or one with no video or not read for its sound. The one copy of
/// a torrent DMM fetched is among them. A file that is due for its languages ([`files_to_read`]) is
/// too, and so is one whose DD+ [may be Atmos](Reading::may_hide_atmos). No comparison waits for one
/// that [may hide a commentary](Reading::may_hide_a_commentary) or [its
/// picture](Reading::may_hide_its_picture). One read answers them all.
pub fn files_to_see<'a>(
    record: &'a TorrentRecord,
    stored: Option<&HashMap<String, Option<Reading>>>,
) -> Vec<&'a FileRecord> {
    let reading_of = |f: &FileRecord| stored?.get(&f.path)?.as_ref();
    let is_read = |f: &FileRecord| {
        reading_of(f).is_some_and(|r| {
            let hides_some = r.may_hide_atmos(&f.path)
                || r.may_hide_a_commentary(&f.path)
                || r.may_hide_its_picture();
            r.video.is_some() && r.sound_read && !hides_some
        })
    };
    let mut copies = settled_copies(record);
    copies.retain(|f| Container::from_name(&f.path).is_verifiable() && !is_read(f));
    copies
}

/// The files placed as a film or on an episode in `record`, when it is `Verified` and counts.
fn settled_copies(record: &TorrentRecord) -> Vec<&FileRecord> {
    if !record.counts() || record.status != OwnedStatus::Verified {
        return Vec::new();
    }
    let files = record.read_files().iter();
    files.filter(|f| f.placement.title().is_some()).collect()
}

/// What a file with these tracks counts as for `req`, the current settings with the languages of the
/// title it is placed on. The check is a fetch's own ([`verify`]), but a file in the library is not
/// failed on weak evidence. `language_unknown` is `AcquisitionEngine::audio_unchecked`: the title's
/// languages were never fetched, so a pass says nothing about the sound.
pub fn judge(tracks: &[Track], req: &LangReq, language_unknown: bool) -> Standing {
    match verify(tracks, req) {
        Verify::Inconclusive => Standing::Unchecked(Why::Tracks),
        _ if language_unknown => Standing::Unchecked(Why::LanguageUnknown),
        Verify::FailAudio => {
            if sound(tracks).next().is_none() {
                Standing::Unchecked(Why::Tracks)
            } else if sound(tracks).all(names_a_language) {
                Standing::WrongSound
            } else {
                Standing::Unchecked(Why::AssumedSound)
            }
        }
        Verify::FailSubtitle => Standing::Unchecked(Why::Subtitles),
        Verify::Pass => Standing::Passed {
            stated: wanted_sound(req).is_none_or(|wants| states_one_of(tracks, &wants)),
        },
    }
}

/// The sound track a file counts by ([`counted_track`]), and what it counts as.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CountedTrack<'a> {
    /// The track as it was read, so what it leaves out comes from the names.
    pub track: &'a Track,
    pub sound: Option<Sound>,
    pub channels: Option<Channels>,
}

/// The sound track of `tracks` that counts for the file on the title `req` is for (rule 38 of the
/// points design), or `None` when there is no sound track: the one with the most points of those
/// that state a wanted language, and where none does, of those that state no language, and else of
/// all. `named` is what the file's names say, and `worth` says of a format and a channel count
/// whether neither is on "Never" and how many points they have together. One that is allowed comes
/// before any that is not, and the first of equal ones counts.
///
/// A track counts as what it says itself, and the names add what it leaves out (rule 37): its
/// format or its channels where the file does not say them, and that TrueHD or DD+ is Atmos and DTS
/// is DTS:X or DTS-HD MA, unless the track itself says that it is not ([`Track::plain_dd_plus`],
/// [`Track::plain_dts`]). Where a track of the file has the format the names count as, they say
/// nothing of a track of another format but which kind of DTS it is ([`NamedSound::dts`]).
pub fn counted_track<'a>(
    tracks: &'a [Track],
    req: &LangReq,
    named: &NamedSound,
    worth: impl Fn(Option<Sound>, Option<Channels>) -> (bool, i64),
) -> Option<CountedTrack<'a>> {
    let of_the_named_format =
        |t: &Track| t.format.is_some() && t.format.map(basic) == named.format.map(basic);
    let named_is_there = sound(tracks).any(of_the_named_format);
    let counted = |track: &'a Track| {
        // What the names say of the one format they count as, where this can be its track.
        let (of_the_name, its_channels) = if of_the_named_format(track) || !named_is_there {
            (named.format, named.channels)
        } else {
            (None, None)
        };
        CountedTrack {
            track,
            sound: match track.format {
                Some(format) => {
                    let dts = named.dts.filter(|_| !track.plain_dts);
                    let of_the_name = of_the_name.filter(|_| !track.plain_dd_plus);
                    Some(as_named(format, of_the_name, dts))
                }
                None => of_the_name,
            },
            channels: track.channels.and_then(Channels::of).or(its_channels),
        }
    };
    let wants = wanted_sound(req);
    let is_wanted = |t: &Track| {
        let states_it = |wants: &Vec<String>| states_one_of(std::slice::from_ref(t), wants);
        wants.as_ref().is_none_or(states_it)
    };
    let states_none = |t: &Track| !names_a_language(t);
    let best_of = |looked_at: &dyn Fn(&Track) -> bool| {
        let of_these = sound(tracks).filter(|t| looked_at(t)).map(counted);
        of_these.reduce(|best, next| {
            let worth = |t: &CountedTrack| worth(t.sound, t.channels);
            if worth(&next) > worth(&best) {
                next
            } else {
                best
            }
        })
    };
    best_of(&is_wanted)
        .or_else(|| best_of(&states_none))
        .or_else(|| best_of(&|_| true))
}

/// The basic format of `sound`, which is as much as a file says of it as a rule.
fn basic(sound: Sound) -> Sound {
    match sound {
        Sound::TrueHdAtmos => Sound::TrueHd,
        Sound::DdPlusAtmos => Sound::DdPlus,
        Sound::DtsX | Sound::DtsHdMa => Sound::Dts,
        basic => basic,
    }
}

/// What a track of `format`, as the file says it, counts as when its names say `named` of it and
/// give the kind of DTS `dts`: a kind of the same basic format, and never another. A name that says
/// Atmos may mean either format that has it, since one that gives no format is read by its source.
fn as_named(format: Sound, named: Option<Sound>, dts: Option<Sound>) -> Sound {
    let is_atmos = matches!(named, Some(Sound::TrueHdAtmos | Sound::DdPlusAtmos));
    match basic(format) {
        // The kinds of DTS stand in the order in which one says more than the next.
        Sound::Dts => dts.map_or(format, |dts| format.min(dts)),
        Sound::TrueHd if is_atmos => Sound::TrueHdAtmos,
        Sound::DdPlus if is_atmos => Sound::DdPlusAtmos,
        _ => format,
    }
}

/// What says which sound track a file counts by ([`counted_track`]): the languages wanted of the
/// title it is for, and the points.
#[derive(Debug)]
pub(crate) struct Wanted<'a> {
    languages: LangReq,
    points: &'a Points,
}

impl<'a> Wanted<'a> {
    /// For a file of the title `req` names.
    pub(crate) fn of(prefs: &'a QualityPrefs, req: &AcquireRequest) -> Self {
        Wanted {
            languages: lang_req(prefs, req),
            points: &prefs.points,
        }
    }

    /// For a file of `title`.
    pub(crate) fn of_title(prefs: &'a QualityPrefs, title: &HeldTitle) -> Self {
        Wanted {
            languages: LangReq {
                original_language: title.original_language.clone(),
                spoken_languages: title.spoken_languages.clone().unwrap_or_default(),
                ..languages_of_no_title(prefs)
            },
            points: &prefs.points,
        }
    }

    pub(crate) fn points(&self) -> &Points {
        self.points
    }

    /// For a file of the title `prefs` were resolved for
    /// ([`QualityPrefs::with_resolved_audio`]).
    pub(crate) fn resolved(prefs: &'a QualityPrefs) -> Self {
        Wanted {
            languages: languages_of_no_title(prefs),
            points: &prefs.points,
        }
    }
}

/// The languages `prefs` want of a title nothing is known of.
fn languages_of_no_title(prefs: &QualityPrefs) -> LangReq {
    LangReq {
        audio: prefs.audio.clone(),
        subtitle: prefs.subtitle.clone(),
        original_language: None,
        spoken_languages: Vec::new(),
    }
}

/// The sound tracks of `tracks` that a file is judged by, so none that is a commentary.
fn sound(tracks: &[Track]) -> impl Iterator<Item = &Track> {
    tracks.iter().filter(|t| t.is_sound())
}

/// Whether a track states one language the probe knows, so that it is evidence of a wrong one. An
/// assumed language is not stated, `mul`, `und` and `zxx` name no language, and a code the probe
/// does not know may be another spelling of the wanted one (`fil` for `tl`, `eng-us`).
fn names_a_language(track: &Track) -> bool {
    !track.assumed
        && track.language.as_deref().is_some_and(|code| {
            is_known_language_code(code)
                && !["mul", "und", "zxx"].contains(&to_iso639_2(code).as_str())
        })
}

/// Whether a sound track states one of the languages in `wants`, which an assumed one does not.
fn states_one_of(tracks: &[Track], wants: &[String]) -> bool {
    sound(tracks)
        .filter(|t| !t.assumed)
        .filter_map(|t| t.language.as_deref())
        .any(|language| wants.iter().any(|want| lang_eq(language, want)))
}

/// Whether a copy of standing `new` may make one of standing `old` redundant, quality aside. A copy
/// that was read and did not pass never costs one that passed.
pub fn may_replace(new: Standing, old: Standing) -> bool {
    use Standing::{Due, Kept, Passed, Unchecked, WrongSound};
    match (new, old) {
        (WrongSound | Due | Kept, _) | (_, Kept) => false,
        (new, WrongSound) => matches!(new, Passed { .. }),
        (Unchecked(_), Passed { .. }) => false,
        (Passed { stated: false }, Passed { stated: true }) => false,
        _ => true,
    }
}

/// What the standings of two copies' files say of which serves a slot, before their quality is
/// asked (rules 16, 17 and 34): `Some(true)` when a file of standing `new` takes the slot from one
/// of standing `cur`, `Some(false)` when it does not, and `None` when quality decides.
pub(crate) fn takes_slot(new: Standing, cur: Standing) -> Option<bool> {
    use Standing::{Due, Kept, Passed, WrongSound};
    match (new, cur) {
        (_, Kept) => Some(false),
        (Kept, _) => Some(true),
        (WrongSound, _) => Some(false),
        (_, WrongSound) => Some(true),
        (Due, Passed { .. }) => Some(false),
        _ => None,
    }
}

/// What each file of the library counts as under the current settings: the stored tracks judged for
/// the title each file is placed on, and the decisions to keep one.
#[derive(Debug, Clone, Default)]
pub(crate) struct Judged {
    /// By lowercased hash.
    torrents: HashMap<String, JudgedTorrent>,
    /// The points that say which sound track of a file counts, and whether a file waits to be read
    /// for its sound.
    points: Arc<Points>,
}

/// One torrent's files, as [`Judged`] holds them.
#[derive(Debug, Clone, Default)]
struct JudgedTorrent {
    /// By path.
    files: HashMap<String, JudgedFile>,
    /// While the scan has not placed the torrent's files: what a file that is not in `files`
    /// counts as.
    unplaced: Option<Standing>,
    /// An admin keeps one of its files.
    keeps: bool,
    /// Somebody added the torrent to the debrid account by hand ([`Origin::AddedDirectly`]).
    added_directly: bool,
    /// The slots of the episodes it holds in several files, each with the file its slot names once
    /// [`Judged::with_slots`] has said it.
    doubled: HashMap<String, Option<SlotFile>>,
}

/// The file of a torrent that an episode's slot names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotFile {
    pub(crate) path: String,
    /// The slot moves to no better file of the torrent: that is turned away for the episode, or a
    /// pick of it is still open. A live pick's mark does not hold the slot to one file, since a pick
    /// names the release (ruling 123 of the points plan).
    pub(crate) stays: bool,
}

/// One file, as [`Judged`] holds it.
#[derive(Debug, Clone)]
struct JudgedFile {
    /// What it counts as when nobody keeps it.
    standing: Standing,
    /// `standing` comes from its tracks, and not from the check of its fetch or its container.
    read: bool,
    /// When it was read ([`Reading::at`]).
    read_at: Option<u64>,
    /// When it was read last ([`Reading::last_read`]).
    last_read: Option<u64>,
    /// When a search for a replacement last found nothing ([`Reading::searched_at`]).
    searched_at: Option<u64>,
    /// An admin keeps the file, for every slot but these.
    kept_but_for: Option<Vec<String>>,
    /// Its wrong sound does not make its copy redundant yet ([`Judged::settled_at`]).
    newly_wrong: bool,
    /// Its names give only other languages than the title's, and its tracks do not state a wanted
    /// one. Asked only of a file of an episode the torrent holds in several.
    dub: bool,
    /// What its own name and its folders' say of its codec, picture and sound.
    named: NamedKinds,
    /// What was read of its picture, all of it `None` when it was not read for that.
    video: Video,
    /// The tracks read from it, with the languages wanted of the title it is placed on. `None` when
    /// it was not read.
    heard: Option<Arc<Heard>>,
    /// It still has to be read for its picture ([`is_due_for_its_picture`]): by the reading job
    /// ([`files_to_see`]), or by the check of a copy that has not settled.
    picture_due: bool,
    /// It still has to be read for its sound in the same way, which holds nothing back while the
    /// sound can make no difference ([`JudgedFile::kinds_due`]).
    sound_due: bool,
    /// It was read for its sound, but not for whether its DD+ is Atmos ([`Reading::may_hide_atmos`]).
    /// Nothing waits while that can make no difference.
    atmos_due: bool,
    /// A person placed it on its episodes by a correction ([`Judged::with_corrections`]).
    placed_by_a_person: bool,
    /// The kind it is taken to be of, whatever was read of it ([`Judged::take_as`]).
    taken_as: Option<AKind>,
}

/// The tracks of a file and the languages wanted of its sound, from which the points pick the track
/// that counts.
#[derive(Debug)]
struct Heard {
    tracks: Vec<Track>,
    languages: Arc<LangReq>,
}

/// Put the kinds of a file on `quality`, the file's own or its release's: for the codec and the
/// picture what was read from it, `video`, then what its path says, `named`, and the release's last
/// (rules 14 and 15 of the points design). The format and the channels of the sound are those of
/// the track that counts ([`counted_track`]) among the tracks `heard` holds beside the languages
/// wanted, and where there is none those of the names (rules 36 to 38). Answers that track. What the
/// names of the release say of the sound stays on the quality, so that judging it again picks the
/// same track.
fn put_kinds<'t>(
    quality: &mut QualitySummary,
    named: NamedKinds,
    video: Video,
    heard: Option<(&'t [Track], &LangReq)>,
    points: &Points,
) -> Option<CountedTrack<'t>> {
    let mut of_the_release = NamedKinds::of_quality(quality);
    if let (Some(_), Some(sound)) = (heard, quality.named_sound) {
        of_the_release.sound = sound;
    }
    let named = named.or(of_the_release);
    quality.codec = video.codec.or(named.codec);
    quality.picture = match video.picture {
        // The probe does not reach the part of a file that tells the two apart.
        Some(Picture::Hdr10) if named.hdr10_plus => Some(Picture::Hdr10Plus),
        // The file states no picture, and a name can know of one that it does not state.
        Some(Picture::Sdr) if video.unstated && named.picture.is_some_and(can_be_unsaid) => {
            named.picture
        }
        read => read.or(named.picture),
    };
    let counted = heard.and_then(|(tracks, languages)| {
        counted_track(tracks, languages, &named.sound, |sound, channels| {
            points.of_a_track(sound, channels)
        })
    });
    (quality.sound, quality.channels) = match &counted {
        Some(track) => (track.sound, track.channels),
        None => (named.sound.format, named.sound.channels),
    };
    quality.dts = named.sound.dts;
    quality.named_sound = counted.as_ref().map(|_| of_the_release.sound);
    quality.image_resolution = video.resolution();
    counted
}

/// Whether a file can have `picture` and not say so where DMM reads ([`Video::unstated`]): Dolby
/// Vision that its container leaves out, and HLG that stands beside the pictures themselves.
fn can_be_unsaid(picture: Picture) -> bool {
    matches!(
        picture,
        Picture::DolbyVisionOnly | Picture::DolbyVisionWithHdr10 | Picture::Hlg
    )
}

/// Whether the file at `path`, of which `video` was read, still has to be read for its picture: a
/// container DMM cannot read never is, and nor is a file found unreadable, whose video says
/// nothing (rule 19 of the points design).
fn is_due_for_its_picture(path: &str, video: Option<Video>) -> bool {
    video.is_none() && Container::from_name(path).is_verifiable()
}

/// Whether the file at `path`, of which `reading` is stored, still has to be read for what `points`
/// can judge it by ([`Reading::is_read_for`]). A container DMM cannot read never is, nor is a file
/// found unreadable.
fn is_due(path: &str, reading: Option<&Reading>, points: &Points) -> bool {
    let is_read = reading.is_some_and(|r| r.is_read_for(path, points));
    Container::from_name(path).is_verifiable() && !is_read
}

/// What the file at `path` of a release of quality `release` counts as in the library, given its
/// stored `reading` and what is `wanted` of its sound: its kinds as [`Judged::as_judged`] puts them
/// on a record, at the quality it is served at ([`crate::selection::served_quality`]).
pub(crate) fn file_quality(
    release: &QualitySummary,
    path: &str,
    reading: Option<&Reading>,
    wanted: &Wanted<'_>,
) -> QualitySummary {
    file_as_read(release, path, reading, wanted).0
}

/// [`file_quality`], with where its kinds come from.
fn file_as_read(
    release: &QualitySummary,
    path: &str,
    reading: Option<&Reading>,
    wanted: &Wanted<'_>,
) -> (QualitySummary, KindsFrom) {
    let video = reading.and_then(|r| r.video).unwrap_or_default();
    let mut quality = release.clone();
    let counted = put_kinds(
        &mut quality,
        NamedKinds::of_path(path),
        video,
        reading.map(|r| (r.tracks.as_slice(), &wanted.languages)),
        wanted.points,
    );
    quality.kinds_due = is_due(path, reading, wanted.points);
    let quality = crate::selection::served_quality(Some(&quality), path).unwrap_or(quality);
    let was_read = reading.is_some_and(|r| r.video.is_some() && !r.sound_read);
    let from = KindsFrom {
        sound_unread: was_read && Container::from_name(path).is_verifiable(),
        ..KindsFrom::of(&quality, video, counted)
    };
    (quality, from)
}

/// A file of a release that DMM has read and did not take, kept so that it is judged afresh each
/// time a search finds the release: another change of the points can have another of its sound
/// tracks count (rule 38 of the points design).
#[derive(Debug, Clone)]
pub(crate) struct FoundFile {
    /// The quality of its release, by the names of that.
    pub(crate) release: QualitySummary,
    pub(crate) path: String,
    /// `None` when it was not read, and counts by its names.
    pub(crate) reading: Option<Reading>,
}

impl FoundFile {
    /// What it counts as ([`file_quality`]). It is as well known as it will be, so it is never due.
    pub(crate) fn quality(&self, wanted: &Wanted<'_>) -> QualitySummary {
        QualitySummary {
            kinds_due: false,
            ..file_quality(&self.release, &self.path, self.reading.as_ref(), wanted)
        }
    }
}

/// Give `info`, a release a search found, the kinds of its file as the library would count them,
/// when DMM has read the release before (rule 17 of the points design). `wanted` says by which of
/// its tracks a file counts. Of the file the search result names that is all six, and a result
/// whose file was not read keeps the kinds of its names: what another file of the release is says
/// nothing of this one. A result that names no file takes the codec and the picture of the files
/// that were read when those are all alike, and in the same way the resolution of their images and
/// the format and the channels of their sound, while its source stays its own (rule 15, ruling 31 of
/// the points plan). A file read before DMM read the sound says nothing of it. Answers where the kinds come
/// from now.
pub(crate) fn as_read(
    info: &mut ReleaseInfo,
    readings: &Readings,
    wanted: &Wanted<'_>,
) -> KindsFrom {
    let Some(files) = readings.get(&info.info_hash.to_ascii_lowercase()) else {
        return KindsFrom::default();
    };
    let release = QualitySummary::of(info);
    let base = |path: &str| path.rsplit('/').next().unwrap_or_default().to_string();
    let named = info.file_name.as_deref().map(base);
    let is_asked = |path: &str| named.as_ref().is_none_or(|named| base(path) == *named);
    let (mut pictures, mut sounds, mut images) = (Vec::new(), Vec::new(), Vec::new());
    for (path, reading) in files {
        let reading = reading.as_ref().filter(|reading| reading.video.is_some());
        let Some(reading) = reading.filter(|_| is_asked(path)) else {
            continue;
        };
        let (mut quality, mut from) = file_as_read(&release, path, Some(reading), wanted);
        if named.is_none() {
            quality.resolution = release.resolution;
            quality.source_tier = release.source_tier;
        }
        // Files alike but for their size are alike in the rest.
        images.push((quality.image_resolution.take(), from));
        from.image = false;
        if reading.sound_read {
            sounds.push(((quality.sound, quality.channels), from));
        }
        let kinds = quality.kinds().but_the_sound();
        pictures.push(((kinds, quality), from));
    }
    let none_was_heard = sounds.is_empty();
    let picture = all_alike(pictures, |(kinds, _)| *kinds);
    let sound = all_alike(sounds, |sound| *sound);
    let image = all_alike(images, |image| *image).and_then(|(image, _)| image);
    if picture.is_none() && sound.is_none() && image.is_none() {
        return KindsFrom::default();
    }
    let (mut quality, by_the_picture) = match picture {
        Some(((_, quality), from)) => (quality, from),
        None => (release.clone(), KindsFrom::by_the_names(&release)),
    };
    let by_the_sound = match sound {
        Some((of_it, from)) => {
            (quality.sound, quality.channels) = of_it;
            from
        }
        None => {
            (quality.sound, quality.channels) = (release.sound, release.channels);
            KindsFrom::by_the_names(&release)
        }
    };
    quality.image_resolution = image;
    info.read = Some(quality);
    KindsFrom {
        image: image.is_some(),
        sound: by_the_sound.sound,
        channels: by_the_sound.channels,
        sound_unread: none_was_heard && by_the_picture.sound_unread,
        ..by_the_picture
    }
}

/// The first of `read`, what each file of a release counts as, when they are all alike by `key`,
/// and where the kinds of them come from: what one file leaves out is known of that one by its name
/// only. `None` when there are none, or they differ.
fn all_alike<T, K: PartialEq>(
    read: Vec<(T, KindsFrom)>,
    key: impl Fn(&T) -> K,
) -> Option<(T, KindsFrom)> {
    let mut read = read.into_iter();
    let (first, mut from) = read.next()?;
    for (other, of_it) in read {
        if key(&other) != key(&first) {
            return None;
        }
        from = from.least_sure(of_it);
    }
    Some((first, from))
}

/// Who says a kind. In the order in which each is less sure than the one before.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub(crate) enum SaidBy {
    /// Neither the file nor a name.
    #[default]
    Nobody,
    TheFile,
    /// The file, but for what only a name can add: the plus of HDR10+, since the probe reads only
    /// HDR10, and that TrueHD is Atmos and DTS is DTS:X or DTS-HD MA. That DD+ is Atmos a name
    /// adds only where the file does not say whether it is.
    TheFileInPart,
    TheName,
}

/// Where the kinds that a file or a release counts as come from: what a page says of them (rules 33
/// and 42 of the points design). The source always comes from the names, and so does the resolution
/// of a file whose image has no known size. The default is all from the names.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct KindsFrom {
    /// The size of the image gives the resolution.
    pub(crate) image: bool,
    pub(crate) codec: SaidBy,
    pub(crate) picture: SaidBy,
    pub(crate) sound: SaidBy,
    pub(crate) channels: SaidBy,
    /// The file was read, but not for its sound yet: a build that did not read the sound read it.
    /// So the sound and the channels are what the names say, or are not known yet.
    pub(crate) sound_unread: bool,
}

impl KindsFrom {
    /// Where the kinds of `quality` come from, the quality of a file of which `video` was read and
    /// that counts by the sound track `counted`.
    fn of(quality: &QualitySummary, video: Video, counted: Option<CountedTrack<'_>>) -> KindsFrom {
        fn said<K: PartialEq>(counts_as: Option<K>, by_the_file: Option<K>) -> SaidBy {
            match (counts_as, by_the_file) {
                (None, _) => SaidBy::Nobody,
                (Some(_), None) => SaidBy::TheName,
                (counts_as, by_the_file) if counts_as == by_the_file => SaidBy::TheFile,
                _ => SaidBy::TheFileInPart,
            }
        }
        let is_the_names = video.unstated && quality.picture.is_some_and(can_be_unsaid);
        let picture = video.picture.filter(|_| !is_the_names);
        let track = counted.map(|counted| counted.track);
        let channels = track.and_then(|track| track.channels);
        KindsFrom {
            image: quality.image_resolution.is_some(),
            codec: said(quality.codec, video.codec),
            picture: said(quality.picture, picture),
            sound: said(quality.sound, track.and_then(|track| track.format)),
            channels: said(quality.channels, channels.and_then(Channels::of)),
            sound_unread: false,
        }
    }

    /// Whether the sound or the channels are what the names say of a file that is not read for its
    /// sound yet.
    pub(crate) fn names_an_unread_sound(&self) -> bool {
        self.sound_unread && [self.sound, self.channels].contains(&SaidBy::TheName)
    }

    /// Where the kinds of a release of quality `release` come from that no file was read of.
    fn by_the_names(release: &QualitySummary) -> KindsFrom {
        Self::of(release, Video::default(), None)
    }

    /// Whether something of the file itself counts.
    pub(crate) fn has_the_file(&self) -> bool {
        let rows = [self.codec, self.picture, self.sound, self.channels];
        let by_the_file = |said: SaidBy| matches!(said, SaidBy::TheFile | SaidBy::TheFileInPart);
        self.image || rows.into_iter().any(by_the_file)
    }

    /// Of two files alike, each kind as the one says it that is less sure of it.
    fn least_sure(self, other: KindsFrom) -> KindsFrom {
        KindsFrom {
            image: self.image && other.image,
            codec: self.codec.max(other.codec),
            picture: self.picture.max(other.picture),
            sound: self.sound.max(other.sound),
            channels: self.channels.max(other.channels),
            sound_unread: self.sound_unread || other.sound_unread,
        }
    }
}

impl JudgedFile {
    /// Put the file's kinds on `quality`, its own ([`put_kinds`]), and whether it is due a read for
    /// what `points` can judge it by. Answers the sound track it counts by.
    fn set_kinds(&self, quality: &mut QualitySummary, points: &Points) -> Option<CountedTrack<'_>> {
        let heard = (self.heard.as_deref())
            .map(|heard| (heard.tracks.as_slice(), heard.languages.as_ref()));
        let counted = put_kinds(quality, self.named, self.video, heard, points);
        match self.taken_as {
            Some(AKind::Codec(codec)) => quality.codec = Some(codec),
            Some(AKind::Picture(picture)) => quality.picture = Some(picture),
            Some(AKind::Sound(sound)) => quality.sound = Some(sound),
            Some(AKind::Channels(channels)) => quality.channels = Some(channels),
            Some(AKind::Resolution(resolution)) => quality.image_resolution = Some(resolution),
            Some(AKind::Source(_)) | None => {}
        }
        quality.kinds_due = self.kinds_due(points);
        counted
    }

    /// Whether it still has to be read for its picture, or for its sound or whether that is Atmos
    /// while it can make a difference under `points`.
    fn kinds_due(&self, points: &Points) -> bool {
        self.picture_due
            || (self.sound_due && points.sound_matters())
            || (self.atmos_due && points.atmos_matters())
    }

    /// Whether it was read for all but its sound ([`KindsFrom::sound_unread`]).
    fn waits_for_its_sound_alone(&self) -> bool {
        self.sound_due && !self.picture_due
    }

    /// Whether it was read for all but whether its DD+ is Atmos.
    fn waits_for_atmos_alone(&self) -> bool {
        self.atmos_due && !self.sound_due && !self.picture_due
    }

    /// Whether its tracks state a wanted language ([`Judged::states_the_language`]).
    fn states_the_language(&self) -> bool {
        self.read && self.standing == Standing::Passed { stated: true }
    }

    /// Whether a decision to keep it holds `slot`.
    fn kept_for(&self, slot: &str) -> bool {
        self.kept_but_for
            .as_ref()
            .is_some_and(|ended| !ended.iter().any(|s| s == slot))
    }
}

impl JudgedTorrent {
    /// Put on `file`, one of the torrent's, what [`Judged::as_judged`] says of its quality.
    fn put_on(&self, file: &mut FileRecord, points: &Points) {
        let readable = Container::from_name(&file.path).is_verifiable();
        let Some(judged) = self.files.get(&file.path) else {
            if let Some(quality) = &mut file.quality {
                quality.kinds_due = readable && file.placement.title().is_some();
            }
            return;
        };
        if file.quality.is_none() && !judged.kinds_due(points) {
            file.quality = Some(QualitySummary {
                unverified: !readable,
                ..QualitySummary::unknown()
            });
        }
        let Some(quality) = &mut file.quality else {
            return;
        };
        judged.set_kinds(quality, points);
        if slots_of(&file.placement).iter().any(|s| judged.kept_for(s)) {
            return;
        }
        match judged.standing {
            Standing::Passed { .. } => quality.unverified = false,
            Standing::Unchecked(_) => quality.unverified = true,
            _ => {}
        }
    }
}

/// What the store holds of one torrent's files.
struct Stored<'a> {
    readings: Option<&'a HashMap<String, Option<Reading>>>,
    keeps: Option<&'a HashMap<String, Option<Keep>>>,
    /// The languages wanted of each title, and of one nothing is known of.
    languages: &'a (HashMap<TitleId, Arc<LangReq>>, Arc<LangReq>),
}

impl Stored<'_> {
    /// The languages wanted of `title`.
    fn wanted_of(&self, title: TitleRef) -> Arc<LangReq> {
        let (of_titles, of_no_title) = self.languages;
        of_titles
            .get(&title_id(title))
            .unwrap_or(of_no_title)
            .clone()
    }

    /// What was read from the file. `None` too for a reading that does not decode.
    fn reading(&self, path: &str) -> Option<&Reading> {
        self.readings?.get(path)?.as_ref()
    }

    /// The slots the decision to keep the file has ended for, or `None` when nobody keeps it. A row
    /// that does not decode holds nothing (ruling AG of the unread-files plan).
    fn kept_but_for(&self, path: &str) -> Option<Vec<String>> {
        let keep = self.keeps?.get(path)?.as_ref()?;
        Some(keep.ended_for.clone())
    }

    /// The file at `path`, its tracks judged by `judge` for `title` when it was read, else counting
    /// as `unread`.
    fn judged(
        &self,
        path: &str,
        title: TitleRef,
        unread: Standing,
        judge: impl Fn(&[Track], TitleRef) -> Standing,
    ) -> JudgedFile {
        let reading = self.reading(path);
        let video = reading.and_then(|r| r.video);
        let heard = |r: &Reading| {
            Arc::new(Heard {
                tracks: sound(&r.tracks).cloned().collect(),
                languages: self.wanted_of(title),
            })
        };
        let readable = Container::from_name(path).is_verifiable();
        JudgedFile {
            standing: reading.map_or(unread, |r| judge(&r.tracks, title)),
            read: reading.is_some(),
            read_at: reading.map(|r| r.at),
            last_read: reading.map(Reading::last_read),
            searched_at: reading.and_then(|r| r.searched_at),
            kept_but_for: self.kept_but_for(path),
            newly_wrong: false,
            dub: false,
            named: NamedKinds::of_path(path),
            video: video.unwrap_or_default(),
            heard: reading.map(heard),
            picture_due: is_due_for_its_picture(path, video),
            sound_due: readable && !reading.is_some_and(|r| r.sound_read),
            atmos_due: reading.is_some_and(|r| r.may_hide_atmos(path)),
            placed_by_a_person: false,
            taken_as: None,
        }
    }

    /// Whether an admin keeps a file of `rec`. A decision to keep a file placed on a title holds
    /// until it has ended for each of its slots, and any other until it has ended for one.
    fn keep_one_of(&self, rec: &TorrentRecord) -> bool {
        self.keeps.into_iter().flat_map(|k| k.keys()).any(|path| {
            let Some(ended) = self.kept_but_for(path) else {
                return false;
            };
            let placed = rec.read_files().iter().find(|f| f.path == *path);
            let slots = placed.map_or(Vec::new(), |f| slots_of(&f.placement));
            if slots.is_empty() {
                ended.is_empty()
            } else {
                slots.iter().any(|slot| !ended.contains(slot))
            }
        })
    }
}

/// A title, as `(is a film, TMDB id)`.
type TitleId = (bool, u64);

fn title_id(title: TitleRef) -> TitleId {
    (title.kind == MediaKind::Movie, title.tmdb_id)
}

/// The request for each title the counting records hold, from the record that has the most of its
/// languages, the first of several.
fn requests_by_title(records: &[(String, TorrentRecord)]) -> HashMap<TitleId, AcquireRequest> {
    let known = |r: &AcquireRequest| (r.original_language.is_some(), r.spoken_languages.is_some());
    let mut out: HashMap<TitleId, AcquireRequest> = HashMap::new();
    for (_, copy) in crate::torrents::copies(records) {
        let request = copy.request;
        let id = (request.kind == MediaKind::Movie, request.tmdb_id);
        if out
            .get(&id)
            .is_none_or(|best| known(&request) > known(best))
        {
            out.insert(id, request);
        }
    }
    out
}

/// The episodes `rec` places several of its files on, each as its show and its season and number,
/// with the paths of those files.
fn held_in_several(rec: &TorrentRecord) -> HashMap<(u64, (u32, u32)), Vec<&str>> {
    let mut held: HashMap<(u64, (u32, u32)), Vec<&str>> = HashMap::new();
    for file in rec.read_files() {
        if let Placement::Episodes { tmdb_id, episodes } = &file.placement {
            for &episode in episodes {
                let paths = held.entry((*tmdb_id, episode)).or_default();
                paths.push(&file.path);
            }
        }
    }
    held.retain(|_, paths| paths.len() > 1);
    held
}

/// The slots of the film or the episodes a file is placed on.
pub(crate) fn slots_of(placement: &Placement) -> Vec<String> {
    match placement {
        Placement::Film { tmdb_id } => vec![movie_slot(*tmdb_id)],
        Placement::Episodes { tmdb_id, episodes } => episodes
            .iter()
            .map(|&(season, episode)| episode_slot(*tmdb_id, season, episode))
            .collect(),
        Placement::Nothing { .. } => Vec::new(),
    }
}

impl Judged {
    /// Judge the files of `records` by `readings`, `keeps` and the settings `prefs`, each for the
    /// title it is placed on, with the languages any copy of that title has. A record that is only
    /// shown is left out.
    ///
    /// A file with no reading, or one that does not decode, is due when the reading job reads it
    /// ([`files_to_read`]). The one copy of a torrent DMM fetched passed the check of its fetch, and
    /// is unchecked when its quality is marked unverified (rule 18, [`checked_at_its_fetch`]). Any
    /// other is not judged. While the scan has not placed a torrent's files, those that were read
    /// are judged for the title it was fetched for, and the others are due unless the torrent is
    /// such a single copy.
    pub(crate) fn of(
        records: &[(String, TorrentRecord)],
        readings: &Readings,
        keeps: &Keeps,
        prefs: &QualityPrefs,
    ) -> Judged {
        let requests = requests_by_title(records);
        let languages = (
            (requests.iter())
                .map(|(title, request)| (*title, Arc::new(lang_req(prefs, request))))
                .collect(),
            Arc::new(languages_of_no_title(prefs)),
        );
        let judge = |tracks: &[Track], title: TitleRef| {
            let request = requests.get(&title_id(title));
            request.map_or(Standing::Unjudged, |r| judge_as(tracks, r, prefs))
        };
        let counting = records.iter().filter(|(_, rec)| rec.counts());
        let torrents = counting
            .map(|(hash, rec)| {
                let hash = hash.to_ascii_lowercase();
                let stored = Stored {
                    readings: readings.get(&hash),
                    keeps: keeps.get(&hash),
                    languages: &languages,
                };
                let (mut files, unplaced) = match &rec.files {
                    Files::Read(files) => (placed_files(rec, files, &stored, judge), None),
                    Files::Unread { episodes, quality } => {
                        let single = episodes.len() < 2 && rec.titles.len() == 1;
                        let unread = if !single || stored.readings.is_some() {
                            Standing::Due
                        } else {
                            checked_at_its_fetch(rec, quality.as_ref()).unwrap_or(Standing::Due)
                        };
                        (unplaced_files(rec, &stored, unread, judge), Some(unread))
                    }
                };
                let mut doubled = HashMap::new();
                for ((show, (season, episode)), paths) in held_in_several(rec) {
                    doubled.insert(episode_slot(show, season, episode), None);
                    let Some(request) = requests.get(&(false, show)) else {
                        continue;
                    };
                    let audio = crate::selection::title_audio_prefs(prefs, request, None);
                    for path in paths {
                        if let Some(file) = files.get_mut(path) {
                            file.dub = !file.states_the_language()
                                && crate::selection::copy_tags_wrong_audio(
                                    &Default::default(),
                                    path,
                                    &audio,
                                );
                        }
                    }
                }
                let keeps = stored.keep_one_of(rec);
                let judged = JudgedTorrent {
                    files,
                    unplaced,
                    keeps,
                    added_directly: rec.origin == Origin::AddedDirectly,
                    doubled,
                };
                (hash, judged)
            })
            .collect();
        Judged {
            torrents,
            points: Arc::new(prefs.points.clone()),
        }
    }

    /// These standings with `points` saying which sound track of each file counts, and which files
    /// wait to be read for their sound. What the languages say of a file stays.
    pub(crate) fn under(mut self, points: &Points) -> Judged {
        self.points = Arc::new(points.clone());
        self
    }

    /// These standings with the file each slot of `selection` names, for the episodes a torrent
    /// holds in several files ([`crate::selection::episode_file`]). `stays` says of a slot and the
    /// torrent it names whether it may move to another file of that ([`SlotFile::stays`]). Called
    /// again, it says it anew.
    pub(crate) fn with_slots(
        mut self,
        selection: &[(String, SelectionEntry)],
        stays: impl Fn(&str, &str) -> bool,
    ) -> Judged {
        for torrent in self.torrents.values_mut() {
            torrent.doubled.values_mut().for_each(|named| *named = None);
        }
        for (slot, entry) in selection {
            let torrent = self.torrents.get_mut(&entry.hash.to_ascii_lowercase());
            if let Some(named) = torrent.and_then(|torrent| torrent.doubled.get_mut(slot)) {
                *named = Some(SlotFile {
                    path: entry.file_path.clone(),
                    stays: stays(slot, &entry.hash),
                });
            }
        }
        self
    }

    /// These standings with the files of `records`, those they were judged from, that a person
    /// placed on an episode by one of `corrections`. No size makes a clip of such a file
    /// ([`crate::selection::is_a_clip`]).
    pub(crate) fn with_corrections(
        mut self,
        records: &[(String, TorrentRecord)],
        corrections: &crate::corrections::AllCorrections,
    ) -> Judged {
        for (hash, rec) in records {
            let of_it = corrections.of(hash);
            let torrent = self.torrents.get_mut(&hash.to_ascii_lowercase());
            let Some(torrent) = torrent.filter(|_| !of_it.is_empty()) else {
                continue;
            };
            let files = rec.read_files().iter();
            let as_listed = crate::rd_client::TorrentInfo {
                files: files
                    .map(|file| crate::rd_client::TorrentFile {
                        id: 0,
                        path: file.path.clone(),
                        bytes: file.bytes,
                        selected: 1,
                    })
                    .collect(),
                ..Default::default()
            };
            for (path, correction) in crate::corrections::by_listed_path(of_it, &as_listed) {
                if let Some(file) = torrent.files.get_mut(&path) {
                    file.placed_by_a_person = matches!(correction.to, Placement::Episodes { .. });
                }
            }
        }
        self
    }

    /// Whether a person placed the file `path` of the torrent `hash` on its episodes.
    pub(crate) fn is_placed_by_a_person(&self, hash: &str, path: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(|file| file.placed_by_a_person)
    }

    /// The file of the torrent `hash` that `slot` names, when it is one of an episode the torrent
    /// holds in several files and [`Self::with_slots`] was told of it.
    pub(crate) fn named_by_its_slot(&self, hash: &str, slot: &str) -> Option<&SlotFile> {
        let torrent = self.torrents.get(&hash.to_ascii_lowercase())?;
        torrent.doubled.get(slot)?.as_ref()
    }

    /// Whether the names of the file `path` of the torrent `hash` give only other languages than the
    /// title's, for a file of an episode the torrent holds in several.
    pub(crate) fn is_a_dub_by_its_path(&self, hash: &str, path: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(|file| file.dub)
    }

    /// What the file `path` of the torrent `hash` counts as for `slot`. A kept file whose keep has
    /// ended for `slot` is judged as any other. A file it does not know is `Unjudged`.
    pub(crate) fn standing(&self, hash: &str, path: &str, slot: &str) -> Standing {
        let kept = self
            .torrents
            .get(&hash.to_ascii_lowercase())
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(|file| file.kept_for(slot));
        if kept {
            Standing::Kept
        } else {
            self.standing_unkept(hash, path)
        }
    }

    /// What the file `path` of the torrent `hash` counts as when nobody keeps it: what a decision to
    /// keep it sets aside, and what it is judged by again once the decision ends (rule 37).
    pub(crate) fn standing_unkept(&self, hash: &str, path: &str) -> Standing {
        let Some(torrent) = self.torrents.get(&hash.to_ascii_lowercase()) else {
            return Standing::Unjudged;
        };
        match torrent.files.get(path) {
            Some(file) => file.standing,
            None if Container::from_name(path).is_verifiable() => {
                torrent.unplaced.unwrap_or(Standing::Unjudged)
            }
            None => Standing::Unjudged,
        }
    }

    /// Every standing a file of the torrent `hash` may have for `slot` while the scan has not placed
    /// its files, when nothing says which file serves the slot.
    pub(crate) fn unplaced(&self, hash: &str, slot: &str) -> Vec<Standing> {
        let Some(torrent) = self.torrents.get(&hash.to_ascii_lowercase()) else {
            return vec![Standing::Unjudged];
        };
        torrent
            .files
            .keys()
            .map(|path| self.standing(hash, path, slot))
            .chain(torrent.unplaced)
            .collect()
    }

    /// When a search for a replacement of the file last found nothing it could take.
    pub(crate) fn searched_at(&self, hash: &str, path: &str) -> Option<u64> {
        let torrent = self.torrents.get(&hash.to_ascii_lowercase())?;
        torrent.files.get(path)?.searched_at
    }

    /// Whether the file has a reading to judge it by. An AVI never has one.
    pub(crate) fn was_read(&self, hash: &str, path: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(|file| file.read)
    }

    /// Whether the tracks of the file state a wanted language, so it is no dub whatever its name
    /// says.
    pub(crate) fn states_the_language(&self, hash: &str, path: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(JudgedFile::states_the_language)
    }

    /// Whether the reading job is still going through the torrent `hash` at `now`: one of its files
    /// is due a read, and its newest reading is under [`HALF_READ_WAIT_SECS`] old. None of its
    /// files is then replaced for its sound, so a pack that turns out to have the wrong sound
    /// throughout is replaced by one pack and not file by file (planning decision 3 of the
    /// unread-files plan).
    pub(crate) fn still_being_read(&self, hash: &str, now: u64) -> bool {
        self.half_read(hash, now, |file| file.standing == Standing::Due)
    }

    /// The same for a file of a ruled-out kind, which waits for the files due a read for their
    /// picture or their sound alone as well (ruling 54 of the points plan).
    pub(crate) fn still_being_read_for_its_kinds(&self, hash: &str, now: u64) -> bool {
        self.half_read(hash, now, |file| {
            file.standing == Standing::Due || file.kinds_due(&self.points)
        })
    }

    /// Whether one of the files of the torrent `hash` that nobody keeps is `due` and its newest
    /// reading is under [`HALF_READ_WAIT_SECS`] old at `now`. A file read a second time, for its
    /// picture or its sound, counts by that read ([`Reading::last_read`]).
    fn half_read(&self, hash: &str, now: u64, due: impl Fn(&JudgedFile) -> bool) -> bool {
        let Some(torrent) = self.torrents.get(&hash.to_ascii_lowercase()) else {
            return false;
        };
        let files = || torrent.files.values();
        let one_is_due = files().any(|f| due(f) && f.kept_but_for.is_none());
        let newest = files().filter_map(|f| f.last_read).max();
        one_is_due && newest.is_some_and(|at| now < at.saturating_add(HALF_READ_WAIT_SECS))
    }

    /// Whether an admin keeps a file of the torrent, whose torrent is then never removed for
    /// another copy (rule 34).
    pub(crate) fn holds_a_kept_file(&self, hash: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .is_some_and(|torrent| torrent.keeps)
    }

    /// These standings as dedup and a swap's prune ask them at `now`. A file of a torrent added by
    /// hand that was read with the wrong sound less than [`SETTLE_SECS`] before `now` does not make
    /// its copy redundant yet ([`Self::newly_wrong`], ruling AJ of the unread-files plan): an admin
    /// has that day to keep a dub somebody added on purpose, which a copy's page offers only once
    /// the file is read. Its slot may move at once. Without this call no file is held back.
    pub(crate) fn settled_at(mut self, now: u64) -> Judged {
        let by_hand = self.torrents.values_mut().filter(|t| t.added_directly);
        for file in by_hand.flat_map(|torrent| torrent.files.values_mut()) {
            file.newly_wrong = file.standing == Standing::WrongSound
                && file
                    .read_at
                    .is_some_and(|at| now < at.saturating_add(SETTLE_SECS));
        }
        self
    }

    /// These standings with the torrent `hash`, which is not in the library yet, and its files at
    /// `paths`: each passed its check, by a track that states a wanted language where `stated`, and
    /// has the kinds its record gives it. For asking what dedup would do to a release before it is
    /// staged.
    pub(crate) fn with_a_passed_release(
        mut self,
        hash: &str,
        paths: impl Iterator<Item = String>,
        stated: bool,
    ) -> Judged {
        let passed = JudgedFile {
            standing: Standing::Passed { stated },
            read: true,
            read_at: None,
            last_read: None,
            searched_at: None,
            kept_but_for: None,
            newly_wrong: false,
            dub: false,
            named: NamedKinds::default(),
            video: Video::default(),
            heard: None,
            picture_due: false,
            sound_due: false,
            atmos_due: false,
            placed_by_a_person: false,
            taken_as: None,
        };
        let release = JudgedTorrent {
            files: paths.map(|path| (path, passed.clone())).collect(),
            unplaced: None,
            keeps: false,
            added_directly: false,
            doubled: HashMap::new(),
        };
        self.torrents.insert(hash.to_ascii_lowercase(), release);
        self
    }

    /// Forget every torrent but those of `hashes`, which are lowercased.
    pub(crate) fn keep_only(&mut self, hashes: &HashSet<String>) {
        self.torrents.retain(|hash, _| hashes.contains(hash));
    }

    /// These standings as they are if every file that waits to be read turns out to be what its
    /// names say, with languages that pass: what can still happen to the library once the reading
    /// job is through it. For telling a person so, and for asking whether a release would last
    /// before it is staged; nothing is moved or removed by it.
    pub(crate) fn once_read(mut self) -> Judged {
        let torrents = self.torrents.values_mut();
        for file in torrents.flat_map(|torrent| torrent.files.values_mut()) {
            (file.picture_due, file.sound_due, file.atmos_due) = (false, false, false);
            if file.standing == Standing::Due {
                file.standing = Standing::Passed { stated: true };
            }
        }
        self
    }

    /// Take the file `path` of the torrent `hash` to be of `kind`, a codec, a picture, a sound or a
    /// channel count, or with `None` as what was read of it again. For asking what the planners would
    /// do once an unread file turns out to be of that kind; nothing is moved or removed by it.
    pub(crate) fn take_as(&mut self, hash: &str, path: &str, kind: Option<AKind>) {
        let torrent = self.torrents.get_mut(&hash.to_ascii_lowercase());
        if let Some(file) = torrent.and_then(|torrent| torrent.files.get_mut(path)) {
            file.taken_as = kind;
        }
    }

    /// Whether the file `path` of the torrent `hash` has the wrong sound but does not make its copy
    /// redundant yet ([`Self::settled_at`]).
    pub(crate) fn newly_wrong(&self, hash: &str, path: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(|file| file.newly_wrong)
    }

    /// Whether a file of the torrent `hash` [has the wrong sound but makes its copy redundant only
    /// later](Self::newly_wrong), for a torrent whose files the scan has not placed.
    pub(crate) fn holds_newly_wrong(&self, hash: &str) -> bool {
        self.torrents
            .get(&hash.to_ascii_lowercase())
            .is_some_and(|torrent| torrent.files.values().any(|file| file.newly_wrong))
    }

    /// `rec` with each file's `quality.unverified` as judged: false when it passed, true when it is
    /// unchecked. A kept file keeps its own, and so does one with any other standing. Each file's
    /// quality, a kept one's too, also takes its kinds ([`JudgedFile::set_kinds`]). While the
    /// files are unread nothing says which of them the copy is, so its kinds are its release's and
    /// count as due ([`Self::as_the_file`] tells them for one file). So do those of a file the
    /// record places that these standings do not know, which was placed since they were read. A
    /// file with no quality gets one of unknown kinds once it is not due any more, so that a
    /// container DMM cannot read waits for nothing. Never written back.
    pub(crate) fn as_judged(&self, hash: &str, rec: &TorrentRecord) -> TorrentRecord {
        let mut rec = rec.clone();
        let Some(torrent) = self.torrents.get(&hash.to_ascii_lowercase()) else {
            return rec;
        };
        let files = match &mut rec.files {
            Files::Read(files) => files,
            Files::Unread { quality, .. } => {
                if let Some(quality) = quality {
                    quality.kinds_due = true;
                }
                return rec;
            }
        };
        for file in files {
            torrent.put_on(file, &self.points);
        }
        rec
    }

    /// `file`, one of the torrent `hash`, as [`Self::as_judged`] gives it on its record.
    pub(crate) fn file_as_judged(&self, hash: &str, mut file: FileRecord) -> FileRecord {
        if let Some(torrent) = self.torrents.get(&hash.to_ascii_lowercase()) {
            torrent.put_on(&mut file, &self.points);
        }
        file
    }

    /// `quality`, that of a copy in the torrent `hash`, as the quality of the torrent's file at
    /// `path`, for a torrent whose files the scan has not placed: with the kinds of that file, and
    /// due unless the file was read for what the points can judge it by, or never will be. So the
    /// one file the check of a fetch has read can take its slot before the scan has placed it.
    pub(crate) fn as_the_file(
        &self,
        hash: &str,
        path: &str,
        quality: &QualitySummary,
    ) -> QualitySummary {
        let mut quality = quality.clone();
        let torrent = self.torrents.get(&hash.to_ascii_lowercase());
        match torrent.and_then(|t| t.files.get(path)) {
            Some(file) => {
                file.set_kinds(&mut quality, &self.points);
            }
            None => quality.kinds_due = Container::from_name(path).is_verifiable(),
        }
        quality
    }

    /// Where the kinds come from that [`Self::as_judged`] puts on `file`, one of the torrent `hash`
    /// as its record holds it, at the quality it is served at.
    pub(crate) fn kinds_from(&self, hash: &str, file: &FileRecord) -> KindsFrom {
        let torrent = self.torrents.get(&hash.to_ascii_lowercase());
        let Some(judged) = torrent.and_then(|torrent| torrent.files.get(&file.path)) else {
            return KindsFrom::default();
        };
        let recorded = file.quality.clone();
        let mut quality = recorded.unwrap_or_else(QualitySummary::unknown);
        let counted = judged.set_kinds(&mut quality, &self.points);
        let served = crate::selection::served_quality(Some(&quality), &file.path);
        KindsFrom {
            sound_unread: judged.waits_for_its_sound_alone(),
            ..KindsFrom::of(&served.unwrap_or(quality), judged.video, counted)
        }
    }

    /// The sound track that `file`, one of the torrent `hash` as its record holds it, counts by.
    /// `None` when none was read of it.
    pub(crate) fn track_counted(&self, hash: &str, file: &FileRecord) -> Option<&Track> {
        let torrent = self.torrents.get(&hash.to_ascii_lowercase())?;
        let recorded = file.quality.clone();
        let mut quality = recorded.unwrap_or_else(QualitySummary::unknown);
        let judged = torrent.files.get(&file.path)?;
        let counted = judged.set_kinds(&mut quality, &self.points)?;
        Some(counted.track)
    }

    /// Whether the file `path` of the torrent `hash` was read, but not for its sound yet.
    pub(crate) fn waits_for_its_sound_alone(&self, hash: &str, path: &str) -> bool {
        let torrent = self.torrents.get(&hash.to_ascii_lowercase());
        torrent
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(JudgedFile::waits_for_its_sound_alone)
    }

    /// Whether the file `path` of the torrent `hash` was read for all but whether its DD+ is Atmos.
    pub(crate) fn waits_for_atmos_alone(&self, hash: &str, path: &str) -> bool {
        let torrent = self.torrents.get(&hash.to_ascii_lowercase());
        torrent
            .and_then(|torrent| torrent.files.get(path))
            .is_some_and(JudgedFile::waits_for_atmos_alone)
    }

    /// Whether the torrent `hash` was among the records these standings were judged from.
    pub(crate) fn knows(&self, hash: &str) -> bool {
        self.torrents.contains_key(&hash.to_ascii_lowercase())
    }

    /// `records`, each [as judged](Self::as_judged), for a planner that ranks their files.
    pub(crate) fn all_as_judged(
        &self,
        records: &[(String, TorrentRecord)],
    ) -> Vec<(String, TorrentRecord)> {
        records
            .iter()
            .map(|(hash, rec)| (hash.clone(), self.as_judged(hash, rec)))
            .collect()
    }
}

/// Whether the wanted sound of the title `req` names is not known for certain: under the sound
/// setting `original`, a title whose spoken languages were never fetched may be in one DMM does not
/// know of.
pub(crate) fn sound_not_known(prefs: &QualityPrefs, req: &AcquireRequest) -> bool {
    prefs.audio == AudioReq::Original && req.spoken_languages.is_none()
}

/// What a file with these tracks counts as on the title `req` names ([`judge`]). While the wanted
/// sound is not known for certain ([`sound_not_known`]), a file whose sound fails is unchecked.
fn judge_as(tracks: &[Track], req: &AcquireRequest, prefs: &QualityPrefs) -> Standing {
    let unknown = audio_unchecked(prefs, req);
    match judge(tracks, &lang_req(prefs, req), unknown) {
        Standing::WrongSound | Standing::Unchecked(Why::AssumedSound)
            if sound_not_known(prefs, req) =>
        {
            Standing::Unchecked(Why::LanguageUnknown)
        }
        standing => standing,
    }
}

/// Whether the sound of a release may state a wanted language of the title `req` names, going by
/// `files`, what DMM read of the release before. It may until a read shows that it passes without
/// stating one: the file `named` where the search result names one, and else every file that was
/// read.
pub(crate) fn may_state_the_language(
    files: &HashMap<String, Option<Reading>>,
    named: Option<&str>,
    req: &AcquireRequest,
    prefs: &QualityPrefs,
) -> bool {
    let base = |path: &str| path.rsplit('/').next().unwrap_or_default().to_string();
    let named = named.map(base);
    let asked = |path: &str| named.as_ref().is_none_or(|named| base(path) == *named);
    let mut read = (files.iter())
        .filter(|(path, _)| asked(path))
        .filter_map(|(_, reading)| reading.as_ref())
        .map(|reading| judge_as(&reading.tracks, req, prefs))
        .peekable();
    read.peek().is_none() || read.any(|standing| standing != Standing::Passed { stated: false })
}

/// What the one copy of a torrent DMM fetched counts as without a reading, in a container the probe
/// can parse: it passed the check of its fetch, or it is unchecked when `quality` marks it as
/// unverified, since that check found no tracks. `None` for a torrent DMM did not fetch, or has not
/// checked yet.
fn checked_at_its_fetch(rec: &TorrentRecord, quality: Option<&QualitySummary>) -> Option<Standing> {
    (rec.origin == Origin::Fetched && rec.status == OwnedStatus::Verified).then(|| {
        if quality.is_some_and(|q| q.unverified) {
            Standing::Unchecked(Why::Tracks)
        } else {
            Standing::Passed { stated: true }
        }
    })
}

/// The files of `rec`, `files`, that are placed on a title, each judged by `judge` for it.
fn placed_files(
    rec: &TorrentRecord,
    files: &[FileRecord],
    stored: &Stored<'_>,
    judge: impl Fn(&[Track], TitleRef) -> Standing,
) -> HashMap<String, JudgedFile> {
    fn paths(files: Vec<&FileRecord>) -> HashSet<&str> {
        files.into_iter().map(|f| f.path.as_str()).collect()
    }
    let due = paths(files_to_read(rec, stored.readings));
    let placed: Vec<(&FileRecord, TitleRef)> = files
        .iter()
        .filter_map(|f| Some((f, f.placement.title()?)))
        .collect();
    let single = placed.len() == 1;
    placed
        .into_iter()
        .map(|(file, title)| {
            let fetch_left_it = if single && Container::from_name(&file.path).is_verifiable() {
                checked_at_its_fetch(rec, file.quality.as_ref())
            } else {
                None
            };
            let unread = if due.contains(file.path.as_str()) {
                Standing::Due
            } else {
                fetch_left_it.unwrap_or(Standing::Unjudged)
            };
            let mut judged = stored.judged(&file.path, title, unread, &judge);
            // A later read that found no tracks says less than the check of the fetch, which did.
            let no_tracks = |r: &Reading| r.tracks.is_empty();
            if let (Some(standing), true) = (
                fetch_left_it,
                stored.reading(&file.path).is_some_and(no_tracks),
            ) {
                judged.standing = standing;
                judged.read = false;
            }
            (file.path.clone(), judged)
        })
        .collect()
}

/// The files of `rec`, which the scan has not placed yet, that the store holds something of, each
/// judged by `judge` for the title the torrent was fetched for. One that was not read counts as
/// `unread`.
fn unplaced_files(
    rec: &TorrentRecord,
    stored: &Stored<'_>,
    unread: Standing,
    judge: impl Fn(&[Track], TitleRef) -> Standing,
) -> HashMap<String, JudgedFile> {
    let Some(held) = rec.primary() else {
        return HashMap::new();
    };
    let title = TitleRef {
        kind: held.kind,
        tmdb_id: held.tmdb_id,
    };
    let read = stored.readings.into_iter().flat_map(|r| r.keys());
    let kept = stored
        .keeps
        .into_iter()
        .flat_map(|k| k.iter())
        .filter_map(|(path, keep)| keep.as_ref().map(|_| path));
    read.chain(kept)
        .map(|path| {
            let judged = stored.judged(path, title, unread, &judge);
            (path.clone(), judged)
        })
        .collect()
}

/// How long after a change of a language setting nothing is replaced or deleted for its languages
/// (rule 14).
pub const SETTLE_SECS: u64 = 86_400;

/// How long after a search that found no replacement the next one waits (rule 30).
pub const SEARCH_AGAIN_SECS: u64 = 7 * 86_400;

/// Whether what an upgrade noted at `at`, of a search or of a release that was of no use, still
/// holds at `now`: for [`SEARCH_AGAIN_SECS`].
pub(crate) fn within_the_week(at: u64, now: u64) -> bool {
    now < at.saturating_add(SEARCH_AGAIN_SECS)
}

/// How long after a torrent's newest reading its files with the wrong sound wait for the reading
/// job to read the rest of it ([`Judged::still_being_read`]).
pub const HALF_READ_WAIT_SECS: u64 = 86_400;

/// Whether two sets of preferences want the same sound and subtitle languages, however each code is
/// written: `en` and `eng` are one language. `zh` and `yue` are two, though `lang_eq` matches them:
/// a file can pass for the one and fail for the other. A save that changes them starts the day of
/// [`settling`].
pub fn same_languages(a: &QualityPrefs, b: &QualityPrefs) -> bool {
    let same = |a: &str, b: &str| to_iso639_2(a) == to_iso639_2(b);
    let sound = match (&a.audio, &b.audio) {
        (AudioReq::Lang(a), AudioReq::Lang(b)) => same(a, b),
        (a, b) => a == b,
    };
    let subtitles = match (&a.subtitle, &b.subtitle) {
        (SubReq::Lang(a), SubReq::Lang(b)) => same(a, b),
        (a, b) => a == b,
    };
    sound && subtitles
}

/// Whether the day after the last change of a language setting, at `changed_at`, is still running.
pub fn settling(changed_at: Option<u64>, now: u64) -> bool {
    changed_at.is_some_and(|changed| now < changed.saturating_add(SETTLE_SECS))
}

/// Whether a file with the wrong sound is due another search, after one at `searched_at` found
/// nothing: a week later, or as soon as a changed language setting has settled if it had not by that
/// search.
pub fn search_due(searched_at: Option<u64>, changed_at: Option<u64>, now: u64) -> bool {
    let Some(searched) = searched_at else {
        return true;
    };
    now >= searched.saturating_add(SEARCH_AGAIN_SECS)
        || (settling(changed_at, searched) && !settling(changed_at, now))
}

/// A slot a decision to keep a file takes ([`slots_to_take`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) slot: String,
    /// The kept file the slot is to name.
    pub(crate) path: String,
    /// What the slot names now; `None` when there is no such slot.
    pub(crate) now: Option<SelectionEntry>,
}

/// The slots a decision to keep the files `paths` of the copy `hash`, whose record is `rec`, takes
/// (rule 34): the film's or the episodes' each file is placed on, but only of a copy the library
/// can serve a slot from, as the selection repoint asks it ([`crate::selection::servable_torrents`]
/// over the cached listing and [`crate::selection::gives_servable_copies`]), and only for a title
/// it counts for. None is taken that the copy is turned away for, nor one that already names the
/// copy's file: for a film, any file of the copy, which the library plays whatever file the slot
/// names. A read that fails takes none.
pub(crate) async fn slots_to_take(
    app: &AppState,
    hash: &str,
    rec: &TorrentRecord,
    paths: &[String],
) -> Result<Vec<Taken>, AppError> {
    let store = &app.store;
    let hash = hash.to_ascii_lowercase();
    if !crate::selection::gives_servable_copies(rec) {
        return Ok(Vec::new());
    }
    let infos = store.load_all_infos().await;
    let mut hidden = app.repair_manager.hidden_torrent_ids().await;
    // The repoint moves no slot onto a copy whose files are lost either.
    hidden.extend(app.engine.unfinished().lost_ids());
    let corrections = store.try_all_corrections().await?;
    let listed = infos
        .values()
        .filter(|info| info.hash.eq_ignore_ascii_case(&hash));
    if crate::selection::servable_torrents(listed, &hidden, &corrections.unreadable).is_empty() {
        return Ok(Vec::new());
    }
    let turned_away = store.try_turned_away().await?;
    let mut taken: Vec<Taken> = Vec::new();
    for file in rec.read_files() {
        if !paths.contains(&file.path) {
            continue;
        }
        // The title, and each episode, `None` for a film's one slot.
        let (kind, tmdb_id, episodes) = match &file.placement {
            Placement::Film { tmdb_id } => (MediaKind::Movie, *tmdb_id, vec![None]),
            Placement::Episodes { tmdb_id, episodes } => {
                let each = episodes.iter().copied().map(Some).collect();
                (MediaKind::Series, *tmdb_id, each)
            }
            Placement::Nothing { .. } => continue,
        };
        if rec.copy_of(kind, tmdb_id).is_none() {
            continue;
        }
        let film = kind == MediaKind::Movie;
        for episode in episodes {
            let slot = match episode {
                None => movie_slot(tmdb_id),
                Some((s, e)) => episode_slot(tmdb_id, s, e),
            };
            let refused = turned_away.refuses(&hash, kind, tmdb_id, episode.as_slice());
            if refused || taken.iter().any(|t| t.slot == slot) {
                continue;
            }
            let now = store.get_selection(slot.clone()).await;
            let ours = now.as_ref().is_some_and(|entry| {
                entry.hash.eq_ignore_ascii_case(&hash) && (film || entry.file_path == file.path)
            });
            if !ours {
                taken.push(Taken {
                    slot,
                    path: file.path.clone(),
                    now,
                });
            }
        }
    }
    Ok(taken)
}

/// Whether the file `path` of the copy `hash`, whose record is `rec`, is marked as bad: the copy is
/// turned away for everything, or, for a file placed on episodes, for every one of them.
fn marked(
    turned: &crate::turned_away::TurnedAway,
    hash: &str,
    rec: &TorrentRecord,
    path: &str,
) -> bool {
    let file = rec.read_files().iter().find(|f| f.path == path);
    match file.map(|f| &f.placement) {
        Some(Placement::Episodes { tmdb_id, episodes }) if !episodes.is_empty() => episodes
            .iter()
            .all(|e| turned.refuses(hash, MediaKind::Series, *tmdb_id, &[*e])),
        _ => turned.refuses(hash, MediaKind::Movie, 0, &[]),
    }
}

/// What [`keep`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum KeepAnswer {
    /// It kept the files, or those of them no mark as bad covers.
    Kept,
    /// It kept nothing: the copy is not listed, or has no record.
    NotHeld,
    /// It kept nothing: a mark as bad written meanwhile covers every file asked for.
    Marked,
}

/// Keep `paths` of the copy `hash`, and give each the slots of its film or episodes (rule 34).
/// Answers what it did: a copy the debrid service no longer lists, as the last scan cached its
/// listing, is kept by nothing (ruling AI of the unread-files plan), nor is one with no record,
/// such as one a dedup pass deleted while the keep waited for it, nor a file a mark as bad written
/// meanwhile marks.
///
/// The decisions are written first, each with `by`'s name and `now`, and the slots after them
/// ([`slots_to_take`]), so a failure between the two is put right by the next selection repoint,
/// which gives a kept file its slots too. A slot whose copy is being played is left to that
/// repoint, which waits for an idle library. Only a decision that cannot be written fails the
/// call; a slot that cannot be written is logged. The slots move in the day after a language
/// setting changed too, as a pick's do: the keep is an admin's decision, not a judgement of
/// languages.
///
/// It holds `AppState::redundant_removal` from its reads to its last write: dedup and the prunes
/// after a swap read the keeps once, under that lock, and delete under it, so no keep is written
/// between their read and their delete. A keep waits for a pass under way, and then finds the copy
/// gone or the next pass sees the keep.
pub(crate) async fn keep(
    app: &AppState,
    hash: &str,
    paths: &[String],
    by: &UserRecord,
    now: u64,
) -> Result<KeepAnswer, AppError> {
    let hash = hash.to_ascii_lowercase();
    let store = &app.store;
    let _judging = app.redundant_removal.lock().await;
    let listed = store
        .load_all_infos()
        .await
        .values()
        .any(|info| info.hash.eq_ignore_ascii_case(&hash));
    let Some(rec) = store.try_get_torrent(hash.clone()).await? else {
        return Ok(KeepAnswer::NotHeld);
    };
    if !listed {
        return Ok(KeepAnswer::NotHeld);
    }
    // A mark as bad ends a decision to keep what it marks (rule 37), and is written under this
    // lock too, so one written since the page read the marks is seen here: no file it marks is
    // kept.
    let turned = store.try_turned_away().await?;
    let paths: Vec<String> = paths
        .iter()
        .filter(|path| !marked(&turned, &hash, &rec, path))
        .cloned()
        .collect();
    if paths.is_empty() {
        return Ok(KeepAnswer::Marked);
    }
    let paths = paths.as_slice();
    let file = |path: &str| rec.read_files().iter().find(|f| f.path == path);
    let bytes = |path: &str| file(path).map_or(0, |f| f.bytes);
    let slots = |path: &str| file(path).map_or_else(Vec::new, |f| slots_of(&f.placement));
    let rows = paths
        .iter()
        .map(|path| {
            let keep = Keep {
                by: by.id.clone(),
                by_name: by.name.clone(),
                at: now,
                bytes: bytes(path),
                ended_for: Vec::new(),
                slots: slots(path),
            };
            (path.clone(), keep)
        })
        .collect();
    store.keep_files(hash.clone(), rows).await?;
    tracing::info!(
        "languages: {} keeps {} file(s) of {} whatever their languages",
        by.name,
        paths.len(),
        crate::short_hash(&hash)
    );
    let taken = match slots_to_take(app, &hash, &rec, paths).await {
        Ok(taken) => taken,
        Err(e) => {
            tracing::warn!(
                "languages: the slots of the kept files of {} were not read, so the repoint gives them: {e}",
                crate::short_hash(&hash)
            );
            return Ok(KeepAnswer::Kept);
        }
    };
    let idle_window = std::time::Duration::from_secs(app.config.get().upgrade.idle_secs);
    for t in taken {
        let entry = SelectionEntry {
            hash: hash.clone(),
            file_path: t.path,
        };
        let written = match t.now {
            None => {
                store
                    .create_selection_if_absent(t.slot.clone(), entry)
                    .await
            }
            Some(now) => {
                let played = [now.hash.as_str()];
                if !app.read_activity.torrents_idle(played, idle_window).await {
                    continue;
                }
                store.repoint_selection_if(t.slot.clone(), now, entry).await
            }
        };
        if let Err(e) = written {
            tracing::warn!(
                "languages: a slot of a kept file of {} was not written, so the repoint gives it: {e}",
                crate::short_hash(&hash)
            );
        }
    }
    Ok(KeepAnswer::Kept)
}

/// Tracks and readings the tests of every module share.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::probe::TrackKind;

    /// The tracks of an MKV with these sound and subtitle languages. `"?"` is a track that states no
    /// language, `"eng*"` one with no language element, which the probe assumes is English, and
    /// `"eng commentary"` a commentary in English.
    pub(crate) fn mkv(sound: &[&str], subtitles: &[&str]) -> Vec<Track> {
        let track = |kind: TrackKind, code: &str| {
            let of_a_commentary = code.strip_suffix(" commentary");
            let code = of_a_commentary.unwrap_or(code);
            Track {
                kind,
                language: (code != "?").then(|| code.trim_end_matches('*').to_string()),
                assumed: code.ends_with('*'),
                commentary: of_a_commentary.is_some(),
                ..Default::default()
            }
        };
        sound
            .iter()
            .map(|code| track(TrackKind::Audio, code))
            .chain(
                subtitles
                    .iter()
                    .map(|code| track(TrackKind::Subtitle, code)),
            )
            .collect()
    }

    /// A reading of [`mkv`]'s tracks, made at 1 and never searched for, of a file that says nothing
    /// of its picture.
    pub(crate) fn reading(sound: &[&str], subtitles: &[&str]) -> Reading {
        Reading {
            at: 1,
            bytes: 1,
            tracks: mkv(sound, subtitles),
            searched_at: None,
            video: Some(Video::default()),
            sound_read: true,
            commentary_read: true,
            streams_read: true,
            last_read_at: None,
        }
    }

    /// The settings the tests judge under: sound `original`, subtitles `en`.
    pub(crate) fn prefs() -> QualityPrefs {
        QualityPrefs {
            audio: AudioReq::Original,
            subtitle: SubReq::Lang("en".into()),
            ..crate::config::AcquisitionConfig::default().prefs
        }
    }

    /// `title` with its languages fetched: made in English.
    pub(crate) fn in_english(title: crate::torrents::HeldTitle) -> crate::torrents::HeldTitle {
        crate::torrents::HeldTitle {
            original_language: Some("en".into()),
            spoken_languages: Some(vec!["en".into()]),
            ..title
        }
    }

    /// The stored readings `rows` names: a hash, a path and what the file's tracks are.
    pub(crate) fn readings(rows: Vec<(&str, &str, Reading)>) -> Readings {
        let mut readings = Readings::new();
        for (hash, path, reading) in rows {
            let files = readings.entry(hash.into()).or_default();
            files.insert(path.into(), Some(reading));
        }
        readings
    }

    /// Store English sound and subtitles as the reading of every file of the library that has none
    /// and that the reading job reads, for its languages or for its picture, as a library stands once
    /// the job has been through it.
    pub(crate) async fn read_every_file(store: &crate::store::Store) {
        let read = store.all_readings().await;
        for (hash, rec) in store.all_torrents().await {
            for file in files_to_see(&rec, None) {
                if read.get(&hash).is_some_and(|r| r.contains_key(&file.path)) {
                    continue;
                }
                let read = mkv(&["eng"], &["eng"]).into();
                store
                    .put_reading(hash.clone(), file.path.clone(), file.bytes, read, 1)
                    .await
                    .unwrap();
            }
        }
    }

    /// The decision of the admin "a1" to keep a file, ended for the slots `ended_for`.
    pub(crate) fn keep(ended_for: &[&str]) -> Keep {
        Keep {
            by: "a1".into(),
            by_name: "Ada".into(),
            at: 1,
            bytes: 1,
            ended_for: ended_for.iter().map(|s| s.to_string()).collect(),
            slots: Vec::new(),
        }
    }

    /// The stored decisions to keep `files`, each a hash and a path.
    pub(crate) fn kept(files: &[(&str, &str)]) -> Keeps {
        let mut keeps = Keeps::new();
        for (hash, path) in files {
            let rows = keeps.entry(hash.to_string()).or_default();
            rows.insert(path.to_string(), Some(keep(&[])));
        }
        keeps
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{in_english, keep, kept, mkv, prefs, reading, readings};
    use super::*;
    use crate::points::Resolution;
    use crate::probe::TrackKind;
    use crate::store::Store;
    use crate::torrents::fixtures::{added_directly, episode_file, fetched, film, film_file, show};
    use crate::torrents::HeldTitle;

    /// Sound `original` and subtitles `en`, for a title in `language`.
    fn title_in(language: &str) -> LangReq {
        LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::Lang("en".into()),
            original_language: Some(language.into()),
            spoken_languages: vec![language.into()],
        }
    }

    /// What a file with these languages is, on an English title.
    fn judged(sound: &[&str], subtitles: &[&str]) -> Standing {
        judge(&mkv(sound, subtitles), &title_in("en"), false)
    }

    #[test]
    fn sound_in_another_language_is_the_wrong_sound() {
        assert_eq!(judged(&["rus"], &["eng"]), Standing::WrongSound);
    }

    #[test]
    fn a_file_that_fails_for_sound_and_subtitles_has_the_wrong_sound() {
        assert_eq!(judged(&["rus"], &[]), Standing::WrongSound);
    }

    #[test]
    fn one_wanted_sound_track_among_others_passes_as_stated() {
        let passed = Standing::Passed { stated: true };
        assert_eq!(judged(&["rus", "eng"], &["eng"]), passed);
        // The wanted language is stated, whatever another track leaves out.
        assert_eq!(judged(&["eng", "?"], &["eng"]), passed);
        assert_eq!(judged(&["eng*", "eng"], &["eng"]), passed);
    }

    /// The film is watched by none of its commentaries, so an English one makes a dub no English
    /// film, and a Russian one costs an English film nothing.
    #[test]
    fn a_commentary_says_nothing_of_the_language_of_the_film() {
        for (sound, counts_as) in [
            (&["rus", "eng commentary"][..], Standing::WrongSound),
            (&["eng commentary", "rus"], Standing::WrongSound),
            (
                &["eng", "rus commentary"],
                Standing::Passed { stated: true },
            ),
            (
                &["eng", "eng commentary"],
                Standing::Passed { stated: true },
            ),
            // The film's own track states no language, and the commentary does not state it for it.
            (&["?", "eng commentary"], Standing::Passed { stated: false }),
            (
                &["eng*", "eng commentary"],
                Standing::Passed { stated: false },
            ),
            // Nor does one that names no language leave a dub in doubt.
            (&["rus", "? commentary"], Standing::WrongSound),
        ] {
            assert_eq!(judged(sound, &["eng"]), counts_as, "{sound:?}");
        }
    }

    /// A file read before DMM read which of its sound tracks is a commentary is read again when it
    /// can hold one: an MKV with two sound tracks or more. Until then it counts as it did, whatever
    /// the points are, so no comparison waits for that read.
    #[test]
    fn a_file_that_may_hide_a_commentary_is_read_again_and_holds_nothing_back() {
        let before = |sound: &[&str]| Reading {
            commentary_read: false,
            ..reading(sound, &["eng"])
        };
        let settings = [
            prefs(),
            with_points(|p| p.dts.points = 1),
            with_points(|p| p.mono.never = true),
        ];
        for (path, read, again) in [
            (PATH, before(&["eng", "eng"]), true),
            (PATH, before(&["rus", "eng"]), true),
            (PATH, before(&["eng"]), false),
            (PATH, before(&[]), false),
            // The probe finds no commentary in an MP4.
            ("Film.mp4", before(&["eng", "eng"]), false),
            (PATH, reading(&["eng", "eng"], &["eng"]), false),
            (PATH, reading(&["eng", "eng commentary"], &[]), false),
        ] {
            let case = format!("{path}: {:?}", read.tracks);
            let records = [("a".to_string(), film_added(skyfall(), path))];
            let rows = readings(vec![("a", path, read.clone())]);
            let to_see = files_to_see(&records[0].1, rows.get("a"));
            assert_eq!(to_see.len(), usize::from(again), "{case}");
            for prefs in &settings {
                assert!(read.is_read_for(path, &prefs.points), "{case}");
                let judged = Judged::of(&records, &rows, &Keeps::new(), prefs);
                let record = judged.as_judged("a", &records[0].1);
                let weighed = record.read_files()[0].quality.as_ref().unwrap();
                assert!(!weighed.kinds_due, "{case}");
                assert_ne!(judged.standing_unkept("a", path), Standing::Due, "{case}");
                assert!(!judged.waits_for_its_sound_alone("a", path), "{case}");
                assert!(!judged.still_being_read_for_its_kinds("a", 2), "{case}");
                let wanted = Wanted::of_title(prefs, &skyfall());
                let release = quality(false).unwrap();
                let file = super::file_quality(&release, path, Some(&read), &wanted);
                assert!(!file.kinds_due, "{case}");
            }
        }
    }

    #[test]
    fn a_sound_track_with_no_language_passes_as_unstated() {
        let passed = Standing::Passed { stated: false };
        assert_eq!(judged(&["rus", "?"], &["eng"]), passed);
    }

    #[test]
    fn an_assumed_wanted_sound_track_passes_as_unstated() {
        let passed = Standing::Passed { stated: false };
        assert_eq!(judged(&["eng*"], &["eng"]), passed);
    }

    #[test]
    fn missing_subtitles_leave_a_file_unchecked() {
        let unchecked = Standing::Unchecked(Why::Subtitles);
        assert_eq!(judged(&["eng"], &["rus"]), unchecked);
    }

    #[test]
    fn a_file_with_no_sound_track_is_unchecked() {
        assert_eq!(judged(&[], &["eng"]), Standing::Unchecked(Why::Tracks));
    }

    #[test]
    fn a_file_with_no_tracks_is_unchecked() {
        assert_eq!(judged(&[], &[]), Standing::Unchecked(Why::Tracks));
    }

    #[test]
    fn sound_that_fails_by_an_assumed_language_is_unchecked() {
        let unchecked = Standing::Unchecked(Why::AssumedSound);
        let japanese = title_in("ja");
        assert_eq!(
            judge(&mkv(&["eng*"], &["eng"]), &japanese, false),
            unchecked
        );
        // The assumed track may be the Japanese one, whatever the track beside it states.
        let beside_another = mkv(&["rus", "eng*"], &["eng"]);
        assert_eq!(judge(&beside_another, &japanese, false), unchecked);
    }

    #[test]
    fn sound_that_fails_by_a_tag_that_names_no_known_language_is_unchecked() {
        let unchecked = Standing::Unchecked(Why::AssumedSound);
        // Several languages, none, one with no code, a private code, and a form the probe does not
        // read, which here is the wanted language.
        for tag in ["mul", "zxx", "mis", "qaa", "eng-us"] {
            assert_eq!(judged(&[tag], &["eng"]), unchecked, "{tag}");
        }
        // TMDB says Tagalog where the file says Filipino.
        let tagalog = title_in("tl");
        assert_eq!(judge(&mkv(&["fil"], &["eng"]), &tagalog, false), unchecked);
        // One such track is enough, whatever the track beside it states.
        assert_eq!(judged(&["rus", "mul"], &["eng"]), unchecked);
        assert_eq!(judged(&["rus", "fre"], &["eng"]), Standing::WrongSound);
    }

    #[test]
    fn a_title_whose_languages_were_never_fetched_leaves_a_file_unchecked() {
        // What `AcquisitionEngine::audio_unchecked` answers true for: no language recorded at all.
        let mut req = title_in("en");
        req.original_language = None;
        req.spoken_languages = vec![];
        assert_eq!(
            judge(&mkv(&["rus"], &["eng"]), &req, true),
            Standing::Unchecked(Why::LanguageUnknown)
        );
    }

    #[test]
    fn a_title_tmdb_gives_no_language_for_passes_as_stated() {
        // Its languages were fetched and there are none, so a fetch checks no sound either.
        let mut req = title_in("en");
        req.original_language = None;
        req.spoken_languages = vec![];
        assert_eq!(
            judge(&mkv(&["rus"], &["eng"]), &req, false),
            Standing::Passed { stated: true }
        );
    }

    #[test]
    fn a_silent_title_never_has_the_wrong_sound() {
        let silent = title_in("xx");
        for sound in [&["rus"][..], &[]] {
            assert_eq!(
                judge(&mkv(sound, &["eng"]), &silent, false),
                Standing::Passed { stated: true },
                "sound {sound:?}"
            );
        }
    }

    #[test]
    fn may_replace_table() {
        let stated = Standing::Passed { stated: true };
        let unstated = Standing::Passed { stated: false };
        let wrong = Standing::WrongSound;
        let unjudged = Standing::Unjudged;
        let due = Standing::Due;
        let kept = Standing::Kept;
        for why in [
            Why::Subtitles,
            Why::AssumedSound,
            Why::Tracks,
            Why::LanguageUnknown,
        ] {
            let unchecked = Standing::Unchecked(why);
            let olds = [stated, unstated, wrong, unchecked, unjudged, due, kept];
            // A row is a new copy, and its answers are for `olds` in that order.
            let table = [
                (stated, [true, true, true, true, true, true, false]),
                (unstated, [false, true, true, true, true, true, false]),
                (wrong, [false; 7]),
                (unchecked, [false, false, false, true, true, true, false]),
                (unjudged, [true, true, false, true, true, true, false]),
                (due, [false; 7]),
                (kept, [false; 7]),
            ];
            for (new, answers) in table {
                for (old, answer) in olds.into_iter().zip(answers) {
                    assert_eq!(may_replace(new, old), answer, "{new:?} for {old:?}");
                }
            }
        }
    }

    #[test]
    fn takes_slot_table() {
        let passed = Standing::Passed { stated: true };
        let unstated = Standing::Passed { stated: false };
        let wrong = Standing::WrongSound;
        let unchecked = Standing::Unchecked(Why::Subtitles);
        let unjudged = Standing::Unjudged;
        let due = Standing::Due;
        let kept = Standing::Kept;
        let (yes, no) = (Some(true), Some(false));
        let curs = [passed, unstated, wrong, unchecked, unjudged, due, kept];
        // A row is the copy that would take the slot, and its answers are for `curs` in that order.
        let table = [
            (passed, [None, None, yes, None, None, None, no]),
            (unstated, [None, None, yes, None, None, None, no]),
            (wrong, [no; 7]),
            (unchecked, [None, None, yes, None, None, None, no]),
            (unjudged, [None, None, yes, None, None, None, no]),
            (due, [no, no, yes, None, None, None, no]),
            (kept, [yes, yes, yes, yes, yes, yes, no]),
        ];
        for (new, answers) in table {
            for (cur, answer) in curs.into_iter().zip(answers) {
                assert_eq!(takes_slot(new, cur), answer, "{new:?} from {cur:?}");
            }
        }
    }

    // ── what each file of the library counts as ─────────────────────────────────

    const FILM: u64 = 37724;
    const PATH: &str = "Film/Film.mkv";

    fn quality(unverified: bool) -> Option<QualitySummary> {
        Some(QualitySummary {
            cached: true,
            source_tier: 6_000,
            resolution: 1080,
            unverified,
            ..Default::default()
        })
    }

    /// A torrent added directly that holds the film `title`, its one file at `path`.
    fn film_added(title: HeldTitle, path: &str) -> TorrentRecord {
        let file = FileRecord {
            quality: quality(false),
            ..film_file(path, 1, FILM)
        };
        added_directly(vec![title], vec![file])
    }

    fn skyfall() -> HeldTitle {
        in_english(film(FILM, "Skyfall", "2012"))
    }

    /// What the file `PATH` of the torrent "a" counts as for the film's slot.
    fn standing_of(records: &[(String, TorrentRecord)], readings: &Readings) -> Standing {
        Judged::of(records, readings, &Keeps::new(), &prefs()).standing(
            "A",
            PATH,
            &movie_slot(FILM),
        )
    }

    #[test]
    fn a_file_is_judged_by_its_tracks_and_is_due_without_a_reading() {
        let records = [("A".to_string(), film_added(skyfall(), PATH))];
        let wrong = readings(vec![("a", PATH, reading(&["rus"], &["eng"]))]);
        assert_eq!(standing_of(&records, &wrong), Standing::WrongSound);
        assert_eq!(standing_of(&records, &Readings::new()), Standing::Due);
        // A file or a torrent it does not know is not judged.
        let judged = Judged::of(&records, &wrong, &Keeps::new(), &prefs());
        let slot = movie_slot(FILM);
        assert_eq!(judged.standing("a", "Other.mkv", &slot), Standing::Unjudged);
        assert_eq!(judged.standing("b", PATH, &slot), Standing::Unjudged);
    }

    /// A container the probe cannot parse is not judged, and the one copy of a torrent DMM fetched
    /// passed the check of its fetch, or is unchecked when that check is marked as not made (rule
    /// 18, ruling U).
    #[test]
    fn a_file_the_job_does_not_read_is_judged_by_how_it_came() {
        let avi = "Film/Film.avi";
        let added = [("a".to_string(), film_added(skyfall(), avi))];
        let judged = Judged::of(&added, &Readings::new(), &Keeps::new(), &prefs());
        let slot = movie_slot(FILM);
        assert_eq!(judged.standing("a", avi, &slot), Standing::Unjudged);

        for (path, unverified, counts_as) in [
            (PATH, false, Standing::Passed { stated: true }),
            (PATH, true, Standing::Unchecked(Why::Tracks)),
            (avi, false, Standing::Unjudged),
            (avi, true, Standing::Unjudged),
        ] {
            let file = FileRecord {
                quality: quality(unverified),
                ..film_file(path, 1, FILM)
            };
            let one = fetched(&skyfall(), vec![skyfall()], vec![file]);
            let records = [("a".to_string(), one)];
            let judged = Judged::of(&records, &Readings::new(), &Keeps::new(), &prefs());
            assert_eq!(judged.standing("a", path, &slot), counts_as, "{path}");
        }
    }

    /// A reading with no tracks says nothing of the one copy of a torrent DMM fetched, which then
    /// counts as the check of its fetch left it. The name of such a file is still asked for a dub,
    /// since no track states a language. A copy added by hand, or one of a fetched pack, has no such
    /// check to go by.
    #[test]
    fn a_fetched_copy_read_with_no_tracks_counts_as_its_fetch_left_it() {
        let file = |path: &str, unverified: bool| FileRecord {
            quality: quality(unverified),
            ..film_file(path, 1, FILM)
        };
        let of = |record: TorrentRecord| {
            let records = [("a".to_string(), record)];
            let rows = readings(vec![("a", PATH, reading(&[], &[]))]);
            let judged = Judged::of(&records, &rows, &Keeps::new(), &prefs());
            let rec = judged.as_judged("a", &records[0].1);
            (
                judged.standing("a", PATH, &movie_slot(FILM)),
                rec.read_files()[0].quality.as_ref().unwrap().unverified,
                judged.states_the_language("a", PATH),
            )
        };
        let single = |unverified| {
            let files = vec![file(PATH, unverified)];
            fetched(&skyfall(), vec![skyfall()], files)
        };
        let passed = Standing::Passed { stated: true };
        let unchecked = Standing::Unchecked(Why::Tracks);
        assert_eq!(of(single(false)), (passed, false, false));
        assert_eq!(of(single(true)), (unchecked, true, false));
        let by_hand = added_directly(vec![skyfall()], vec![file(PATH, false)]);
        assert_eq!(of(by_hand), (unchecked, true, false));
        let two = vec![file(PATH, false), file("Film/Other.mkv", false)];
        let pack = fetched(&skyfall(), vec![skyfall()], two);
        assert_eq!(of(pack), (unchecked, true, false));
    }

    /// Ruling T: the one copy of a torrent DMM fetched is due and read again when a reading of the
    /// torrent does not decode and it has no other, also under a path another debrid service
    /// listed it at. An AVI is never read.
    #[test]
    fn a_fetched_copy_whose_reading_does_not_decode_is_due() {
        let slot = movie_slot(FILM);
        let passed = Standing::Passed { stated: true };
        let eng = || Some(reading(&["eng"], &["eng"]));
        for (path, rows, counts_as, reads) in [
            (PATH, vec![(PATH, None)], Standing::Due, true),
            (PATH, vec![("Old.mkv", None)], Standing::Due, true),
            (PATH, vec![("Old.mkv", None), (PATH, eng())], passed, false),
            (PATH, vec![(PATH, eng())], passed, false),
            (
                "Film.avi",
                vec![("Film.avi", None)],
                Standing::Unjudged,
                false,
            ),
        ] {
            let file = FileRecord {
                quality: quality(false),
                ..film_file(path, 1, FILM)
            };
            let one = fetched(&skyfall(), vec![skyfall()], vec![file]);
            let case = format!("{path}: {rows:?}");
            let rows = rows.into_iter().map(|(p, r)| (p.to_string(), r)).collect();
            assert_eq!(
                files_to_read(&one, Some(&rows)).len(),
                usize::from(reads),
                "{case}"
            );
            let records = [("a".to_string(), one)];
            let stored = Readings::from([("a".to_string(), rows)]);
            let judged = Judged::of(&records, &stored, &Keeps::new(), &prefs());
            assert_eq!(judged.standing("a", path, &slot), counts_as, "{case}");
        }
    }

    /// A copy whose record lacks the title's languages is judged by those another copy has.
    #[test]
    fn a_title_s_languages_come_from_any_copy_that_has_them() {
        let unknown = HeldTitle {
            original_language: None,
            spoken_languages: None,
            ..skyfall()
        };
        let rus = readings(vec![("a", PATH, reading(&["rus"], &["eng"]))]);
        let alone = [("a".to_string(), film_added(unknown, PATH))];
        assert_eq!(
            standing_of(&alone, &rus),
            Standing::Unchecked(Why::LanguageUnknown)
        );
        let [alone] = alone;
        let beside = [
            alone,
            ("b".to_string(), film_added(skyfall(), "Other/Film.mkv")),
        ];
        assert_eq!(standing_of(&beside, &rus), Standing::WrongSound);
    }

    /// While the spoken languages of a title were never fetched, a file whose sound fails is
    /// unchecked. One that passes passes.
    #[test]
    fn a_sound_failure_waits_for_the_title_s_spoken_languages() {
        let half_known = HeldTitle {
            spoken_languages: None,
            ..skyfall()
        };
        let records = [("a".to_string(), film_added(half_known, PATH))];
        let rus = readings(vec![("a", PATH, reading(&["rus"], &["eng"]))]);
        assert_eq!(
            standing_of(&records, &rus),
            Standing::Unchecked(Why::LanguageUnknown)
        );
        let eng = readings(vec![("a", PATH, reading(&["eng"], &["eng"]))]);
        assert_eq!(
            standing_of(&records, &eng),
            Standing::Passed { stated: true }
        );
    }

    /// Rule 34: a kept file is not judged, and once its keep has ended for a slot it is judged
    /// there as any other. A keep that does not decode holds nothing (ruling AG).
    #[test]
    fn a_kept_file_is_kept_for_the_slots_its_keep_has_not_ended_for() {
        let show = in_english(show(7, "A Show", "2020"));
        let both = episode_file("S01E01E02.mkv", 1, 7, &[(1, 1), (1, 2)]);
        let records = [("a".to_string(), added_directly(vec![show], vec![both]))];
        let rus = readings(vec![("a", "S01E01E02.mkv", reading(&["rus"], &["eng"]))]);
        let slots = [episode_slot(7, 1, 1), episode_slot(7, 1, 2)];
        let under = |row: Option<Keep>| {
            let rows = HashMap::from([("S01E01E02.mkv".to_string(), row)]);
            let keeps = Keeps::from([("a".to_string(), rows)]);
            let judged = Judged::of(&records, &rus, &keeps, &prefs());
            let of = |slot: &String| judged.standing("a", "S01E01E02.mkv", slot);
            (judged.holds_a_kept_file("A"), slots.each_ref().map(of))
        };
        let (kept, wrong) = (Standing::Kept, Standing::WrongSound);
        assert_eq!(under(Some(keep(&[]))), (true, [kept, kept]));
        assert_eq!(under(Some(keep(&[&slots[0]]))), (true, [wrong, kept]));
        assert_eq!(
            under(Some(keep(&[&slots[0], &slots[1]]))),
            (false, [wrong, wrong])
        );
        assert_eq!(under(None), (false, [wrong, wrong]));
    }

    /// Planning decision 3: a torrent is still being read while one of its files is due a read and
    /// its newest reading is under a day old.
    #[test]
    fn a_torrent_is_still_being_read_for_a_day_after_its_newest_reading() {
        let show = in_english(show(7, "A Show", "2020"));
        let files = vec![
            episode_file("S01E01.mkv", 1, 7, &[(1, 1)]),
            episode_file("S01E02.mkv", 1, 7, &[(1, 2)]),
        ];
        let records = [("a".to_string(), added_directly(vec![show], files))];
        let now = 10 * HALF_READ_WAIT_SECS;
        let read_at = |at: u64| Reading {
            at,
            ..reading(&["rus"], &["eng"])
        };
        let being_read = |rows: Vec<(&str, &str, Reading)>| {
            let judged = Judged::of(&records, &readings(rows), &Keeps::new(), &prefs());
            judged.still_being_read("A", now)
        };
        assert!(!being_read(vec![]), "nothing read yet");
        let an_hour_ago = read_at(now - 3600);
        assert!(being_read(vec![("a", "S01E01.mkv", an_hour_ago.clone())]));
        let a_day_ago = read_at(now - HALF_READ_WAIT_SECS);
        assert!(!being_read(vec![("a", "S01E01.mkv", a_day_ago.clone())]));
        // A second read counts here, and not for the day an admin has to keep a dub.
        let read_again = Reading {
            last_read_at: Some(now - 3600),
            ..a_day_ago
        };
        let rows = vec![("a", "S01E01.mkv", read_again)];
        assert!(being_read(rows.clone()));
        let judged = Judged::of(&records, &readings(rows), &Keeps::new(), &prefs());
        assert!(!judged.settled_at(now).newly_wrong("a", "S01E01.mkv"));
        let both = vec![
            ("a", "S01E01.mkv", an_hour_ago.clone()),
            ("a", "S01E02.mkv", an_hour_ago),
        ];
        assert!(!being_read(both), "read throughout");
        // A file an admin keeps is not waited for, read or not.
        let rows = readings(vec![("a", "S01E01.mkv", read_at(now - 3600))]);
        let keeps = kept(&[("a", "S01E02.mkv")]);
        let judged = Judged::of(&records, &rows, &keeps, &prefs());
        assert!(
            !judged.still_being_read("A", now),
            "the unread file is kept"
        );
    }

    #[test]
    fn as_judged_sets_only_what_the_tracks_answer() {
        let unverified = |tracks: Option<Reading>, was: bool| {
            let mut rec = film_added(skyfall(), PATH);
            let Files::Read(files) = &mut rec.files else {
                unreachable!()
            };
            files[0].quality = quality(was);
            let rows = tracks.map(|t| ("a", PATH, t)).into_iter().collect();
            let records = [("a".to_string(), rec.clone())];
            let judged = Judged::of(&records, &readings(rows), &Keeps::new(), &prefs());
            let judged = judged.as_judged("A", &rec);
            judged.read_files()[0].quality.as_ref().unwrap().unverified
        };
        assert!(!unverified(Some(reading(&["eng"], &["eng"])), true));
        assert!(unverified(Some(reading(&["eng"], &[])), false));
        // Due, or with the wrong sound: as stored.
        for was in [true, false] {
            assert_eq!(unverified(None, was), was);
            assert_eq!(unverified(Some(reading(&["rus"], &[])), was), was);
        }
    }

    // ── the kinds of a file ──────────────────────────────────────────────────

    /// The quality of the one file, at `path`, of a film added by hand as [`Judged::as_judged`]
    /// hands it out, with `stored` as its quality and `video` as what was read of its picture.
    fn as_read(path: &str, stored: QualitySummary, video: Option<Video>) -> QualitySummary {
        let file = FileRecord {
            quality: Some(stored),
            ..film_file(path, 1, FILM)
        };
        let records = [(
            "a".to_string(),
            added_directly(vec![skyfall()], vec![file.clone()]),
        )];
        let row = Reading {
            video,
            ..reading(&["eng"], &["eng"])
        };
        let readings = readings(vec![("a", path, row)]);
        let judged = Judged::of(&records, &readings, &Keeps::new(), &prefs());
        let rec = judged.as_judged("A", &records[0].1);
        rec.read_files()[0].quality.clone().unwrap()
    }

    /// The quality of a 1080p release of the source tier `source_tier` whose name states `codec`
    /// and `picture`.
    fn named(source_tier: i64, codec: Option<Codec>, picture: Option<Picture>) -> QualitySummary {
        QualitySummary {
            source_tier,
            codec,
            picture,
            ..quality(false).unwrap()
        }
    }

    const BLURAY: i64 = 6_000;
    const WEB: i64 = 3_000;

    /// Rule 15: the file, then its own name, then its folders', then the release's.
    #[test]
    fn the_file_wins_over_its_name() {
        use Codec::{Av1, Hevc, H264};
        use Picture::{DolbyVisionWithHdr10, Hdr10, Hlg, Sdr};
        let read = |codec, picture| {
            Some(Video {
                codec,
                picture,
                ..Video::default()
            })
        };
        let release = named(BLURAY, Some(Av1), Some(Hlg));
        for (path, video, codec, picture) in [
            (
                "Film.DV.HDR.x265.mkv",
                read(Some(H264), Some(Sdr)),
                H264,
                Sdr,
            ),
            // What the file leaves out is found by name, the codec and the picture apart.
            (
                "Film.DV.HDR.x265.mkv",
                read(Some(H264), None),
                H264,
                DolbyVisionWithHdr10,
            ),
            ("Film.DV.HDR.x265.mkv", read(None, Some(Sdr)), Hevc, Sdr),
            ("Film.HDR.x265.mkv", read(None, None), Hevc, Hdr10),
            ("Film.HDR.x265.mkv", None, Hevc, Hdr10),
            ("Film.HDR.x265/Film.SDR.mkv", None, Hevc, Sdr),
            ("Film.x264/HDR/Film.mkv", None, H264, Hdr10),
            ("Film.x265/x264/Film.mkv", None, H264, Hlg),
            ("Film/Film.mkv", None, Av1, Hlg),
        ] {
            let read = as_read(path, release.clone(), video);
            assert_eq!(
                (read.codec, read.picture),
                (Some(codec), Some(picture)),
                "{path} {video:?}"
            );
        }
    }

    /// Rule 13 with the source of the release: a file named with Dolby Vision alone and no source is
    /// asked about by the source of its folder, then of its release.
    #[test]
    fn dolby_vision_alone_is_what_the_nearest_source_makes_it() {
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10};
        for (path, release, picture) in [
            ("Film.DV.mkv", BLURAY, DolbyVisionWithHdr10),
            ("Film.DV.mkv", 8_000, DolbyVisionWithHdr10),
            ("Film.DV.mkv", WEB, DolbyVisionOnly),
            ("Film.DV.mkv", 0, DolbyVisionOnly),
            ("Film.BluRay/Film.DV.mkv", WEB, DolbyVisionWithHdr10),
            ("Film.WEB-DL/Film.DV.mkv", BLURAY, DolbyVisionOnly),
            ("Film.WEB-DL.DV.mkv", BLURAY, DolbyVisionOnly),
            ("Film.WEB-DL.DV/Film.mkv", BLURAY, DolbyVisionOnly),
            // A folder's bare word is a title, not a source.
            ("Web of Lies/Film.DV.mkv", BLURAY, DolbyVisionWithHdr10),
        ] {
            let read = as_read(path, named(release, None, None), None);
            assert_eq!(read.picture, Some(picture), "{path} in {release}");
        }
    }

    /// Rule 13: the source of the file decides, though a farther name says both Dolby Vision and
    /// BluRay, and a mention of HDR in any name comes before it. The farther name is the file's
    /// folder, or the release it was fetched as, whose stored quality must say as much.
    #[test]
    fn a_web_file_in_a_dolby_vision_disc_release_is_dolby_vision_only() {
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10};
        let with = DolbyVisionWithHdr10;
        for (release, file, picture) in [
            (
                "Show.S01.DV.BluRay",
                "Show.S01E01.WEB-DL.mkv",
                DolbyVisionOnly,
            ),
            (
                "Show.S01.DV.BluRay",
                "Show.S01E01.WEB-DL.DV.mkv",
                DolbyVisionOnly,
            ),
            (
                "Show.S01.DV.BluRay",
                "Show.S01E01.HDTV.mkv",
                DolbyVisionOnly,
            ),
            ("Show.S01.DV.HDR.BluRay", "Show.S01E01.WEB-DL.mkv", with),
            ("Show.S01.DV.BluRay", "Show.S01E01.WEB-DL.DV.HDR.mkv", with),
            ("Show.S01.DV.BluRay", "Show.S01E01.mkv", with),
            ("Show.S01.DV.BluRay", "Show.S01E01.REMUX.mkv", with),
            ("Show.S01.DV.WEB-DL", "Show.S01E01.BluRay.mkv", with),
            // A bare word of a title is no source, in the name of the file as in a folder's.
            ("Charlottes.Web.2006.DV.BluRay", "Charlotte's Web.mkv", with),
            // Beside a picture it is the source.
            ("Film.DV.BluRay", "Film.WEB.DV.mkv", DolbyVisionOnly),
        ] {
            let in_a_folder = as_read(&format!("{release}/{file}"), named(0, None, None), None);
            assert_eq!(in_a_folder.picture, Some(picture), "{release}/{file}");

            let fetched = crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio".into(),
                description: release.into(),
                info_hash: "abc".into(),
                file_idx: None,
                file_name: None,
            });
            let stored = serde_json::to_string(&QualitySummary::of(&fetched)).unwrap();
            let in_the_release = as_read(file, serde_json::from_str(&stored).unwrap(), None);
            assert_eq!(in_the_release.picture, Some(picture), "{file} of {release}");
        }
    }

    /// Ruling 13 of the points plan: the mention of HDR of its folder or its release is found for a
    /// file named with Dolby Vision alone, as the source is, in a pack too.
    #[test]
    fn dolby_vision_alone_takes_the_mention_of_hdr_of_a_farther_name() {
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10, Hdr10, Hdr10Plus, Hlg, Sdr};
        let with = DolbyVisionWithHdr10;
        for (path, release, picture) in [
            ("Film.DV.mkv", Some(with), with),
            ("Film.DV.mkv", Some(Hdr10), with),
            ("Film.DV.mkv", Some(Hdr10Plus), with),
            ("Film.DV.mkv", Some(Hlg), with),
            ("Film.WEB-DL.DV.mkv", Some(Hdr10), with),
            ("Film.WEB-DL.DV.HDR/Film.DV.mkv", None, with),
            ("Film.HDR10+/Season 1/Film.DV.mkv", None, with),
            ("Film.WEB-DL.DV/Film.mkv", Some(Hdr10), with),
            ("Film.DV.mkv", Some(DolbyVisionOnly), DolbyVisionOnly),
            ("Film.DV.mkv", Some(Sdr), DolbyVisionOnly),
            ("Film.DV.mkv", None, DolbyVisionOnly),
            // Any other picture of the nearest name stands.
            ("Film.HDR.mkv", Some(with), Hdr10),
        ] {
            let read = as_read(path, named(WEB, None, release), None);
            assert_eq!(read.picture, Some(picture), "{path} in {release:?}");
        }

        let show = in_english(show(7, "A Show", "2020"));
        let files = [1, 2].map(|e| FileRecord {
            quality: Some(named(WEB, None, Some(with))),
            ..episode_file(&format!("Show.S01E0{e}.DV.mkv"), 1, 7, &[(1, e)])
        });
        let pack = fetched(&show, vec![show.clone()], files.into());
        let records = [("a".to_string(), pack)];
        let judged = Judged::of(&records, &Readings::new(), &Keeps::new(), &prefs());
        for file in judged.as_judged("a", &records[0].1).read_files() {
            let quality = file.quality.as_ref().unwrap();
            assert_eq!(quality.picture, Some(with), "{}", file.path);
        }
    }

    #[test]
    fn hdr10_is_hdr10_plus_when_the_name_says_so() {
        use Picture::{DolbyVisionWithHdr10, Hdr10, Hdr10Plus, Sdr};
        for (path, release, says, picture) in [
            ("Film.HDR10+.mkv", None, Hdr10, Hdr10Plus),
            ("Film.HDR10Plus/Film.mkv", None, Hdr10, Hdr10Plus),
            ("Film.mkv", Some(Hdr10Plus), Hdr10, Hdr10Plus),
            // A nearer name that says less does not hide it, nor does Dolby Vision beside it.
            ("Film.HDR.mkv", Some(Hdr10Plus), Hdr10, Hdr10Plus),
            ("Film.DV.HDR10+.mkv", None, Hdr10, Hdr10Plus),
            ("Film.HDR.mkv", None, Hdr10, Hdr10),
            ("Film.HDR10+.mkv", None, Sdr, Sdr),
            (
                "Film.HDR10+.mkv",
                None,
                DolbyVisionWithHdr10,
                DolbyVisionWithHdr10,
            ),
        ] {
            let video = Video {
                picture: Some(says),
                ..Video::default()
            };
            let read = as_read(path, named(WEB, None, release), Some(video));
            assert_eq!(read.picture, Some(picture), "{path} {release:?} {says:?}");
        }
    }

    /// The kinds, and so the comparisons, count the size of the image before the resolution a name
    /// gives, which can be wrong, and the stored resolution stays as it is.
    #[test]
    fn the_size_of_the_picture_counts_before_the_resolution_of_a_name() {
        use std::cmp::Ordering;
        let video = Some(Video {
            width: 1920,
            height: 802,
            ..Video::default()
        });
        for (stored, against_its_name) in [
            (0, Ordering::Greater),
            (720, Ordering::Greater),
            (1080, Ordering::Equal),
            (2160, Ordering::Less),
        ] {
            let stored = QualitySummary {
                resolution: stored,
                ..named(WEB, None, None)
            };
            let read = as_read("Film.mkv", stored.clone(), video);
            assert_eq!(
                read.kinds().resolution,
                Some(Resolution::P1080),
                "{stored:?}"
            );
            assert_eq!(read.resolution, stored.resolution);
            assert_eq!(read.label(), "1080p WEB");
            let mut prefs = crate::config::AcquisitionConfig::default().prefs;
            prefs.points.p2160.never = false;
            let rank = |quality| crate::points::rank(Some(quality), &prefs);
            assert_eq!(
                rank(&read).cmp(&rank(&stored)),
                against_its_name,
                "{stored:?}"
            );
        }
        let unknown = QualitySummary {
            resolution: 0,
            ..named(WEB, None, None)
        };
        let read = as_read("Film.mkv", unknown, Some(Video::default()));
        assert_eq!(read.kinds().resolution, None);
    }

    /// What the stream states comes before a name. Where it states nothing the file is SDR whatever
    /// a name says of HDR10, but for Dolby Vision and HLG, which the names then say alone.
    #[test]
    fn a_stream_that_states_no_picture_is_sdr_but_for_what_it_can_leave_out() {
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10, Hdr10, Hlg, Sdr};
        let video = |picture, unstated| Video {
            picture,
            unstated,
            ..Video::default()
        };
        for (name, read, counts_as, said) in [
            ("Film.HDR.mkv", video(Some(Sdr), true), Sdr, SaidBy::TheFile),
            ("Film.mkv", video(Some(Sdr), true), Sdr, SaidBy::TheFile),
            (
                "Film.DV.HDR.mkv",
                video(Some(Sdr), true),
                DolbyVisionWithHdr10,
                SaidBy::TheName,
            ),
            (
                "Film.WEB-DL.DV.mkv",
                video(Some(Sdr), true),
                DolbyVisionOnly,
                SaidBy::TheName,
            ),
            ("Film.HLG.mkv", video(Some(Sdr), true), Hlg, SaidBy::TheName),
            (
                "Film.HLG.mkv",
                video(Some(Sdr), false),
                Sdr,
                SaidBy::TheFile,
            ),
            (
                "Film.DV.HDR.mkv",
                video(Some(Sdr), false),
                Sdr,
                SaidBy::TheFile,
            ),
            ("Film.HDR.mkv", video(None, false), Hdr10, SaidBy::TheName),
        ] {
            let read = Reading {
                video: Some(read),
                ..reading(&["eng"], &["eng"])
            };
            let prefs = prefs();
            let wanted = Wanted::resolved(&prefs);
            let release = named(WEB, None, None);
            let (quality, from) = super::file_as_read(&release, name, Some(&read), &wanted);
            assert_eq!(
                (quality.picture, from.picture),
                (Some(counts_as), said),
                "{name}"
            );
        }
    }

    /// An HEVC file of which DMM read no picture before it read that from the stream is read again.
    /// No comparison waits for that, but a staged release is not judged by such a reading.
    #[test]
    fn a_file_that_may_hide_its_picture_is_read_again_and_holds_nothing_back() {
        let before = |codec, picture| Reading {
            streams_read: false,
            video: Some(Video {
                codec: Some(codec),
                picture,
                ..Video::default()
            }),
            ..reading(&["eng"], &["eng"])
        };
        let read_since = Reading {
            streams_read: true,
            ..before(Codec::Hevc, None)
        };
        let prefs = with_points(|p| (p.hdr10.points, p.dd_plus_atmos.points) = (50, 5));
        for (path, read, again) in [
            (PATH, before(Codec::Hevc, None), true),
            ("Film.mp4", before(Codec::Hevc, None), true),
            (PATH, before(Codec::Hevc, Some(Picture::Sdr)), false),
            (PATH, before(Codec::H264, None), false),
            (PATH, read_since, false),
        ] {
            let case = format!("{path}: {read:?}");
            let records = [("a".to_string(), film_added(skyfall(), path))];
            let rows = readings(vec![("a", path, read.clone())]);
            let to_see = files_to_see(&records[0].1, rows.get("a"));
            assert_eq!(to_see.len(), usize::from(again), "{case}");
            assert!(read.is_read_for(path, &prefs.points), "{case}");
            let staged = read.judges_a_staged_file(path, &prefs.points);
            assert_eq!(staged, !again, "{case}");
            let judged = Judged::of(&records, &rows, &Keeps::new(), &prefs);
            let record = judged.as_judged("a", &records[0].1);
            assert!(!record.read_files()[0].quality.as_ref().unwrap().kinds_due);
        }
    }

    /// A release found again whose result names no file has the resolution of its files' images when
    /// those are alike, and else that of its name. Files that differ in it alone are alike in the
    /// rest.
    #[test]
    fn a_release_found_again_has_the_resolution_of_its_files() {
        let of = |width, height| Reading {
            video: Some(Video {
                codec: Some(Codec::H264),
                width,
                height,
                ..Video::default()
            }),
            ..reading(&["eng"], &["eng"])
        };
        let (large, small, unknown) = (of(3840, 2160), of(1920, 1080), of(0, 0));
        let (p2160, p1080) = (Some(Resolution::P2160), Some(Resolution::P1080));
        for (file_name, rows, resolution, from_the_image) in [
            (
                None,
                vec![
                    ("abc", "a.mkv", large.clone()),
                    ("abc", "b.mkv", large.clone()),
                ],
                p2160,
                true,
            ),
            (
                None,
                vec![("abc", "a.mkv", large.clone()), ("abc", "b.mkv", small)],
                p1080,
                false,
            ),
            (None, vec![("abc", "a.mkv", unknown.clone())], p1080, false),
            (
                Some("a.mkv"),
                vec![("abc", "a.mkv", large), ("abc", "b.mkv", unknown)],
                p2160,
                true,
            ),
        ] {
            let mut found = crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Film.2020.1080p.BluRay.x265\nRD+".into(),
                info_hash: "ABC".into(),
                file_idx: None,
                file_name: file_name.map(str::to_string),
            });
            let prefs = prefs();
            let from = super::as_read(&mut found, &readings(rows), &Wanted::resolved(&prefs));
            assert_eq!(
                (found.kinds().resolution, from.image),
                (resolution, from_the_image)
            );
            assert_eq!(found.kinds().codec, Some(Codec::H264));
            let candidate = QualitySummary::of_candidate(&found);
            assert_eq!(candidate.kinds().resolution, resolution);
            // The name of its file caps the resolution of the release's, and not that of the image.
            let named = crate::selection::served_quality(Some(&candidate), "Film.1080p.mkv");
            assert_eq!(named.unwrap().kinds().resolution, resolution);
        }
        // Images alike count also where the files are alike in nothing else.
        let mut other = of(3840, 2160);
        other.video.as_mut().unwrap().codec = Some(Codec::Hevc);
        other.tracks[0].format = Some(Sound::Dd);
        let rows = vec![("abc", "a.mkv", of(3840, 2160)), ("abc", "b.mkv", other)];
        let mut found = crate::release::parse(&crate::release::RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Film.2020.1080p.BluRay.x265\nRD+".into(),
            info_hash: "ABC".into(),
            file_idx: None,
            file_name: None,
        });
        let prefs = prefs();
        super::as_read(&mut found, &readings(rows), &Wanted::resolved(&prefs));
        let kinds = found.kinds();
        assert_eq!((kinds.resolution, kinds.codec), (p2160, Some(Codec::Hevc)));
    }

    /// Rule 16: part 4 goes on by what was read before.
    #[test]
    fn a_reading_from_before_is_still_judged_for_its_languages() {
        let records = [("a".to_string(), film_added(skyfall(), PATH))];
        for (sound, subtitles, counts_as) in [
            (
                &["eng"][..],
                &["eng"][..],
                Standing::Passed { stated: true },
            ),
            (&["rus"], &["eng"], Standing::WrongSound),
            (&["eng"], &[], Standing::Unchecked(Why::Subtitles)),
            (&[], &[], Standing::Unchecked(Why::Tracks)),
        ] {
            let before = Reading {
                video: None,
                ..reading(sound, subtitles)
            };
            let before = readings(vec![("a", PATH, before)]);
            assert_eq!(standing_of(&records, &before), counts_as);
            assert!(files_to_read(&records[0].1, before.get("a")).len() == 1);
        }
    }

    /// Planning decision 9 of the points plan, as ruling 31 narrows it: a release found again counts
    /// by what was read of the file its search result names, or keeps the kinds of its names. A
    /// result that names no file takes the codec and the picture of the files that were read when
    /// they are all alike. What a record of it would hold stays what its name says.
    #[test]
    fn a_release_found_again_counts_by_the_file_that_was_read() {
        use crate::points::Source;
        let found = |file_name: Option<&str>| {
            crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Film.2020.1080p.BluRay.x265\nRD+".into(),
                info_hash: "ABC".into(),
                file_idx: None,
                file_name: file_name.map(str::to_string),
            })
        };
        let of = |codec: Option<Codec>| Reading {
            video: Some(Video {
                codec,
                ..Video::default()
            }),
            ..reading(&["eng"], &["eng"])
        };
        let (h264, hevc) = (Some(Codec::H264), Some(Codec::Hevc));
        let before = || Reading {
            video: None,
            ..reading(&["eng"], &["eng"])
        };
        type Rows = Vec<(&'static str, &'static str, Reading)>;
        // The case, the file the search names, what is stored, where its codec and picture come from
        // (`None` when all it counts as comes from its names), and the codec it counts by.
        type Case = (
            &'static str,
            Option<&'static str>,
            Rows,
            Option<(SaidBy, SaidBy)>,
            Option<Codec>,
        );
        let by_the_names = None;
        let by_the_file = Some((SaidBy::TheFile, SaidBy::Nobody));
        let prefs = prefs();
        let wanted = Wanted::resolved(&prefs);
        let cases: Vec<Case> = vec![
            ("another release", None, vec![], by_the_names, hevc),
            (
                "read before its picture",
                None,
                vec![("abc", "a.mkv", before())],
                by_the_names,
                hevc,
            ),
            (
                "its one file",
                None,
                vec![("abc", "a.mkv", of(h264))],
                by_the_file,
                h264,
            ),
            (
                "a file whose name alone gives its picture",
                None,
                vec![("abc", "a.HDR.mkv", of(h264))],
                Some((SaidBy::TheFile, SaidBy::TheName)),
                h264,
            ),
            (
                "a file that states nothing",
                None,
                vec![("abc", "a.mkv", of(None))],
                by_the_names,
                hevc,
            ),
            (
                "files that differ",
                None,
                vec![("abc", "a.mkv", of(h264)), ("abc", "b.mkv", of(hevc))],
                by_the_names,
                hevc,
            ),
            (
                "the file it names",
                Some("a.mkv"),
                vec![("abc", "P/a.mkv", of(h264)), ("abc", "P/b.mkv", of(hevc))],
                by_the_file,
                h264,
            ),
            (
                "files alike, none of them named",
                Some("c.mkv"),
                vec![("abc", "a.mkv", of(h264)), ("abc", "b.mkv", of(h264))],
                by_the_names,
                hevc,
            ),
            (
                "files alike, and no file named",
                None,
                vec![("abc", "a.mkv", of(h264)), ("abc", "b.mkv", of(h264))],
                by_the_file,
                h264,
            ),
            (
                "files alike, one of them by its name",
                None,
                vec![("abc", "a.mkv", of(hevc)), ("abc", "b.mkv", of(None))],
                by_the_names,
                hevc,
            ),
            (
                "the named file read before its picture",
                Some("a.mkv"),
                vec![("abc", "a.mkv", before()), ("abc", "b.mkv", of(h264))],
                by_the_names,
                hevc,
            ),
            (
                "two files of the name, unlike each other",
                Some("a.mkv"),
                vec![("abc", "1/a.mkv", of(h264)), ("abc", "2/a.mkv", of(hevc))],
                by_the_names,
                hevc,
            ),
            (
                "another release",
                Some("a.mkv"),
                vec![("abd", "a.mkv", of(h264))],
                by_the_names,
                hevc,
            ),
        ];
        for (case, file_name, rows, kinds_from, codec) in cases {
            let mut info = found(file_name);
            let recorded = QualitySummary::of(&info);
            let from = super::as_read(&mut info, &readings(rows), &wanted);
            let said = from.has_the_file().then_some((from.codec, from.picture));
            assert_eq!(said, kinds_from, "{case}");
            assert_eq!(info.kinds().codec, codec, "{case}");
            assert_eq!(info.kinds().source, Some(Source::BluRay), "{case}");
            let after = QualitySummary::of(&info);
            assert_eq!(after, recorded, "{case}: a record holds what its name says");
        }
        // A file whose name says less than its release's counts by its own when the search names it.
        // One it does not name gives the codec and the picture alone, and only when it names none:
        // rule 15 finds the resolution and the source from the search result.
        let path = "Season 1 [720p WEB]/Film.720p.WEB.mkv";
        let hd_bluray = (Some(Resolution::P1080), Some(Source::BluRay), hevc);
        for (named, counts_as) in [
            (
                Some("Film.720p.WEB.mkv"),
                (Some(Resolution::P720), Some(Source::Web), h264),
            ),
            (None, (Some(Resolution::P1080), Some(Source::BluRay), h264)),
            (Some("Film.1080p.mkv"), hd_bluray),
        ] {
            let mut info = found(named);
            super::as_read(&mut info, &readings(vec![("abc", path, of(h264))]), &wanted);
            let kinds = info.kinds();
            let kinds = (kinds.resolution, kinds.source, kinds.codec);
            assert_eq!(kinds, counts_as, "{named:?}");
        }
    }

    /// Rule 8 of the points design: what is known of one film of a set rules out no search result
    /// for another. DMM read film A, in Dolby Vision alone, and the search for B names B's file.
    #[test]
    fn a_file_the_search_does_not_name_rules_nothing_out() {
        let found = |file_name: &str| {
            let mut info = crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "A.and.B.1080p.WEB-DL.x265\nRD+".into(),
                info_hash: "abc".into(),
                file_idx: None,
                file_name: Some(file_name.into()),
            });
            let video = Video {
                codec: Some(Codec::Hevc),
                picture: Some(Picture::DolbyVisionOnly),
                ..Video::default()
            };
            let read = Reading {
                video: Some(video),
                ..reading(&["eng"], &["eng"])
            };
            let stored = readings(vec![("abc", "Set/A.mkv", read)]);
            super::as_read(&mut info, &stored, &Wanted::resolved(&prefs()));
            info
        };
        let mut prefs = prefs();
        prefs.points.dolby_vision_only.never = true;
        let ruled_out = |info| crate::release::hard_filter(&info, &prefs).is_some();
        assert!(ruled_out(found("A.mkv")));
        assert!(!ruled_out(found("B.mkv")));
    }

    /// Rules 15 and 26 of the points design: the resolution held against "Never" is the one the
    /// file that was read has by its nearest name, so a file at 1080p in a release named 1440p is
    /// allowed where 1440p is on "Never", and one named no height of its own is not.
    #[test]
    fn the_resolution_of_the_file_read_is_held_against_never() {
        for (file_name, within) in [("Film.2020.1080p.mkv", true), ("Film.2020.mkv", false)] {
            let mut info = crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio".into(),
                description: format!("Film.2020.1440p.BluRay.x264\n{file_name}\nRD+"),
                info_hash: "abc".into(),
                file_idx: None,
                file_name: Some(file_name.into()),
            });
            let drops = |info: &ReleaseInfo| crate::release::hard_filter(info, &prefs()).is_some();
            assert!(drops(&info), "{file_name}, by the first name");
            let read = Reading {
                video: Some(Video::default()),
                ..reading(&["eng"], &["eng"])
            };
            let stored = readings(vec![("abc", file_name, read)]);
            super::as_read(&mut info, &stored, &Wanted::resolved(&prefs()));
            assert_eq!(drops(&info), !within, "{file_name}, read");
        }
    }

    /// Rule 16, and what `kinds_due` says of each file (rule 19).
    #[test]
    fn a_file_is_due_for_its_picture_until_it_was_read_for_it() {
        let show = in_english(show(7, "A Show", "2020"));
        let with_quality = |file: FileRecord| FileRecord {
            quality: quality(false),
            ..file
        };
        let pack = fetched(
            &show,
            vec![show.clone()],
            [
                episode_file("S01E01.mkv", 1, 7, &[(1, 1)]),
                episode_file("S01E02.mp4", 1, 7, &[(1, 2)]),
                episode_file("S01E03.avi", 1, 7, &[(1, 3)]),
                crate::torrents::fixtures::unplaced("Sample.mkv", 1),
            ]
            .map(with_quality)
            .into(),
        );
        let single = |path: &str| {
            let file = with_quality(film_file(path, 1, FILM));
            fetched(&skyfall(), vec![skyfall()], vec![file])
        };
        let before = || {
            Some(Reading {
                video: None,
                ..reading(&["eng"], &["eng"])
            })
        };
        let now = || Some(reading(&["eng"], &["eng"]));
        let without_its_sound = |reading: Reading| Reading {
            sound_read: false,
            ..reading
        };
        let pending = TorrentRecord {
            status: OwnedStatus::Pending,
            ..single(PATH)
        };
        let shown = TorrentRecord {
            shown_only: true,
            ..single(PATH)
        };
        type Rows = Vec<(&'static str, Option<Reading>)>;
        let cases: Vec<(&str, TorrentRecord, Rows, &[&str])> = vec![
            (
                "a pack",
                pack.clone(),
                vec![],
                &["S01E01.mkv", "S01E02.mp4"],
            ),
            (
                "a pack read in part",
                pack,
                vec![("S01E01.mkv", now()), ("S01E02.mp4", before())],
                &["S01E02.mp4"],
            ),
            ("a fetched single", single(PATH), vec![], &[PATH]),
            ("read before", single(PATH), vec![(PATH, before())], &[PATH]),
            ("a damaged row", single(PATH), vec![(PATH, None)], &[PATH]),
            ("read", single(PATH), vec![(PATH, now())], &[]),
            // Read for its picture by 99f926c: it is read for its sound, which no comparison
            // waits for.
            (
                "read but for its sound",
                single(PATH),
                vec![(PATH, now().map(without_its_sound))],
                &[PATH],
            ),
            ("an AVI", single("Film.avi"), vec![], &[]),
            ("a pending copy", pending, vec![], &[]),
            ("one only shown", shown, vec![], &[]),
        ];
        for (case, record, rows, due) in cases {
            let rows: HashMap<String, Option<Reading>> =
                rows.into_iter().map(|(p, r)| (p.to_string(), r)).collect();
            let files = files_to_see(&record, Some(&rows));
            let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(paths, due, "{case}");

            let records = [("a".to_string(), record)];
            let stored = Readings::from([("a".to_string(), rows)]);
            let judged = Judged::of(&records, &stored, &Keeps::new(), &prefs());
            // The reading job reads no pending copy, but its file is not read yet either.
            let waits = records[0].1.status == OwnedStatus::Pending;
            for file in judged.as_judged("a", &records[0].1).read_files() {
                let quality = file.quality.as_ref().unwrap();
                let for_its_picture = case != "read but for its sound";
                let is_due = waits || (for_its_picture && due.contains(&file.path.as_str()));
                assert_eq!(quality.kinds_due, is_due, "{case}: {}", file.path);
            }
        }

        // A copy whose files are unread waits too.
        let unread = TorrentRecord {
            files: Files::Unread {
                episodes: vec![],
                quality: quality(false),
            },
            ..single(PATH)
        };
        assert!(files_to_see(&unread, None).is_empty());
        let records = [("a".to_string(), unread)];
        let judged = Judged::of(&records, &Readings::new(), &Keeps::new(), &prefs());
        let Files::Unread { quality, .. } = judged.as_judged("a", &records[0].1).files else {
            panic!("unread");
        };
        assert!(quality.unwrap().kinds_due);
    }

    /// Sound tracks of an MKV, each its language as [`mkv`] takes it, its format and its channels.
    fn sound_tracks(tracks: &[(&str, Option<Sound>, u32)]) -> Vec<Track> {
        let track = |(language, format, channels): &(&str, Option<Sound>, u32)| Track {
            format: *format,
            channels: (*channels > 0).then_some(*channels),
            ..mkv(&[language], &[]).remove(0)
        };
        tracks.iter().map(track).collect()
    }

    /// What a file of a film made in English counts as, by the test's own points for the two rows:
    /// `points` for a kind, and `None` for "Never". A kind it does not name has 0.
    fn counted(
        tracks: &[(&str, Option<Sound>, u32)],
        named: (Option<Sound>, Option<Channels>),
        sounds: &[(Sound, Option<i64>)],
        channels: &[(Channels, Option<i64>)],
    ) -> Option<(Option<Sound>, Option<Channels>)> {
        fn of<K: PartialEq + Copy>(row: &[(K, Option<i64>)], kind: Option<K>) -> Option<i64> {
            let set = row.iter().find(|(of, _)| Some(*of) == kind);
            set.map_or(Some(0), |(_, points)| *points)
        }
        let worth = |s: Option<Sound>, c: Option<Channels>| {
            let points = (of(sounds, s), of(channels, c));
            let allowed = points.0.is_some() && points.1.is_some();
            (allowed, points.0.unwrap_or(0) + points.1.unwrap_or(0))
        };
        let mut tracks = sound_tracks(tracks);
        tracks.extend(mkv(&[], &["eng"]));
        // A name that counts as one kind of DTS gives that one.
        let dts = named.0.filter(|sound| basic(*sound) == Sound::Dts);
        let named = NamedSound::stated(named.0, dts, named.1);
        counted_track(&tracks, &title_in("en"), &named, worth).map(|t| (t.sound, t.channels))
    }

    /// Rule 38 of the points design.
    #[test]
    fn the_wanted_track_with_the_most_points_counts_for_the_file() {
        use Channels::{FiveOne, Mono, SevenOne, Stereo};
        use Sound::{Aac, Dd, Dts, TrueHd};
        let no_name = (None, None);
        let is = |sound, channels| Some((Some(sound), Some(channels)));
        let russian = ("rus", Some(TrueHd), 8);
        let english = [("eng", Some(Dd), 2), ("eng", Some(Dts), 6)];
        let more_for_dd = [(Dd, Some(9))];

        // The review focus: a better track in a language nobody wants is no better.
        let film = [russian, english[0]];
        let best = [(TrueHd, Some(50)), (Dd, Some(-50))];
        assert_eq!(counted(&film, no_name, &best, &[]), is(Dd, Stereo));
        // The two rows are taken together, from one track.
        let of = |sounds: &[_], channels: &[_]| counted(&english, no_name, sounds, channels);
        assert_eq!(of(&more_for_dd, &[]), is(Dd, Stereo));
        assert_eq!(of(&more_for_dd, &[(FiveOne, Some(10))]), is(Dts, FiveOne));
        // Of equal ones the first, which most players take.
        assert_eq!(of(&[], &[]), is(Dd, Stereo));

        // The review focus: a track on "Never" beside one that is not, whatever the points.
        let film = [("eng", Some(Dts), 6), ("eng", Some(Aac), 2)];
        let never = [(Dts, None), (Aac, Some(-900))];
        assert_eq!(counted(&film, no_name, &never, &[]), is(Aac, Stereo));
        let never = [(FiveOne, None)];
        assert_eq!(counted(&film, no_name, &[], &never), is(Aac, Stereo));
        // With every one on "Never" the file is.
        let never = [(Dts, None), (Aac, None)];
        assert_eq!(counted(&film, no_name, &never, &[]), is(Dts, FiveOne));

        // With no track that states the language, those that state none, an assumed one among them;
        // then all of them.
        let film = [russian, ("?", Some(Dd), 1), ("eng*", Some(Dts), 6)];
        let most = [(TrueHd, Some(99)), (Dts, Some(9))];
        assert_eq!(counted(&film, no_name, &most, &[]), is(Dts, FiveOne));
        assert_eq!(counted(&film[..2], no_name, &most, &[]), is(Dd, Mono));
        let film = [("ger", Some(Aac), 2), russian];
        assert_eq!(counted(&film, no_name, &most, &[]), is(TrueHd, SevenOne));

        assert_eq!(counted(&[], (Some(Dd), Some(Mono)), &[], &[]), None);
        // A title that asks for no language takes every track.
        let tracks = sound_tracks(&[("eng", Some(Dd), 2), russian]);
        let worth = |s: Option<Sound>, _| (true, i64::from(s == Some(TrueHd)));
        let no_name = NamedSound::default();
        let counted = counted_track(&tracks, &title_in("xx"), &no_name, worth).unwrap();
        assert_eq!(counted.track, &tracks[1]);
    }

    /// Rule 37 of the points design holds for each track: a release counts as the first of the
    /// formats its name gives until it is read, and a DTS track of its file is of the kind the name
    /// gives beside that. Of several names the nearest that says DTS gives the kind.
    #[test]
    fn a_dts_track_is_of_the_kind_the_name_gives_beside_another_format() {
        use Sound::{Dts, DtsHdMa, DtsX, TrueHd, TrueHdAtmos};
        let both = [("rus", Some(TrueHd), 8), ("eng", Some(Dts), 8)];
        let swapped = [("eng", Some(TrueHd), 8), ("rus", Some(Dts), 8)];
        let fgt = "Film.2020.2160p.BluRay.REMUX.HEVC.DTS-HD.MA.TrueHD.7.1.Atmos-FGT.mkv";
        for (path, tracks, counts_as) in [
            (fgt, &both[..], DtsHdMa),
            (fgt, &swapped[..], TrueHdAtmos),
            // The file has the DTS track alone.
            (fgt, &both[1..], DtsHdMa),
            ("Film.2020.1080p.BluRay.TrueHD.7.1.DTS-X.mkv", &both, DtsX),
            ("Film.2020.1080p.BluRay.TrueHD.7.1.DTS.mkv", &both, Dts),
            ("Film.2020.1080p.BluRay.TrueHD.7.1.mkv", &both, Dts),
            (
                "Film.2020.TrueHD.DTS-HD.MA/Film.2020.1080p.AAC.mkv",
                &both,
                DtsHdMa,
            ),
            (
                "Film.2020.TrueHD.DTS-HD.MA/Film.2020.1080p.DTS.mkv",
                &both,
                Dts,
            ),
        ] {
            let tracks = sound_tracks(tracks);
            let named = NamedKinds::of_path(path).sound;
            let of = |named: &NamedSound| {
                counted_track(&tracks, &title_in("en"), named, |_, _| (true, 0)).unwrap()
            };
            assert_eq!(of(&named).sound, Some(counts_as), "{path}");

            // And as a record keeps what the names said.
            let quality = file_quality(&quality(false).unwrap(), path, None);
            let json = serde_json::to_string(&quality).unwrap();
            let stored: QualitySummary = serde_json::from_str(&json).unwrap();
            let named = NamedKinds::of_quality(&stored).sound;
            assert_eq!(of(&named).sound, Some(counts_as), "{path}, stored");
        }

        // A track that says it is DTS Express or HRA is not the one the name speaks of.
        let mut tracks = sound_tracks(&[("eng", Some(Dts), 6)]);
        tracks[0].plain_dts = true;
        for path in [fgt, "Film.2020.1080p.BluRay.DTS-HD.MA.mkv"] {
            let named = NamedKinds::of_path(path).sound;
            let counted = counted_track(&tracks, &title_in("en"), &named, |_, _| (true, 0));
            assert_eq!(counted.unwrap().sound, Some(Dts), "{path}");
        }
    }

    /// The sound of a DD+ track says itself whether it is Atmos, where it was read for that. Then no
    /// name makes it Atmos, and one it leaves out is there. The channels a name gives still count.
    #[test]
    fn the_sound_and_not_a_name_says_whether_dd_plus_is_atmos() {
        use Sound::{DdPlus, DdPlusAtmos};
        let [atmos, bare] = ["DDP5.1.Atmos", "DDP5.1"].map(|s| format!("Film.2020.WEB-DL.{s}.mkv"));
        for (says, counts_as) in [
            (None, [DdPlusAtmos, DdPlus]),
            (Some(false), [DdPlus, DdPlus]),
            (Some(true), [DdPlusAtmos, DdPlusAtmos]),
        ] {
            let mut read = heard(&[("eng", Some(DdPlus), 0)]);
            let track = read.tracks.last_mut().unwrap();
            track.plain_dd_plus = says == Some(false);
            if says == Some(true) {
                track.format = Some(DdPlusAtmos);
            }
            for (path, counts_as) in [&atmos, &bare].into_iter().zip(counts_as) {
                let quality = file_quality(&quality(false).unwrap(), path, Some(&read));
                let sound = (quality.sound, quality.channels);
                let expected = (Some(counts_as), Some(Channels::FiveOne));
                assert_eq!(sound, expected, "{path} {says:?}");
            }
        }
    }

    /// A file read for its sound before DMM read whether DD+ is Atmos is read again, when it is an
    /// MKV with a DD+ track. Comparisons wait for that only while the two count differently.
    #[test]
    fn a_file_whose_dd_plus_may_be_atmos_is_read_again_and_waits_only_while_that_matters() {
        use Sound::{Aac, DdPlus, DdPlusAtmos};
        let before = |sound: &[(&str, Option<Sound>, u32)]| Reading {
            streams_read: false,
            ..heard(sound)
        };
        let both_never = |p: &mut Points| (p.dd_plus.never, p.dd_plus_atmos.never) = (true, true);
        let settings = [
            (prefs(), false),
            (with_points(|p| p.dts.points = 1), false),
            (with_points(both_never), false),
            (with_points(|p| p.dd_plus_atmos.points = 1), true),
            (with_points(|p| p.dd_plus.never = true), true),
        ];
        for (path, read, again) in [
            (PATH, before(&[("eng", Some(DdPlus), 6)]), true),
            (
                PATH,
                before(&[("eng", Some(Aac), 2), ("eng", Some(DdPlus), 6)]),
                true,
            ),
            (PATH, before(&[("eng", Some(Aac), 2)]), false),
            (PATH, before(&[("eng", Some(DdPlusAtmos), 6)]), false),
            (PATH, before(&[]), false),
            // The container of an MP4 says it, as it did before.
            ("Film.mp4", before(&[("eng", Some(DdPlus), 6)]), false),
            (PATH, heard(&[("eng", Some(DdPlus), 6)]), false),
        ] {
            let case = format!("{path}: {:?}", read.tracks);
            let records = [("a".to_string(), film_added(skyfall(), path))];
            let rows = readings(vec![("a", path, read.clone())]);
            let to_see = files_to_see(&records[0].1, rows.get("a"));
            assert_eq!(to_see.len(), usize::from(again), "{case}");
            for (prefs, matters) in &settings {
                assert_eq!(prefs.points.atmos_matters(), *matters);
                let waits = again && *matters;
                assert_eq!(read.is_read_for(path, &prefs.points), !waits, "{case}");
                let staged = read.judges_a_staged_file(path, &prefs.points);
                assert_eq!(staged, !waits, "{case}");
                let judged = Judged::of(&records, &rows, &Keeps::new(), prefs);
                let is_due = |judged: &Judged| {
                    let record = judged.as_judged("a", &records[0].1);
                    record.read_files()[0].quality.as_ref().unwrap().kinds_due
                };
                assert_eq!(is_due(&judged), waits, "{case}");
                assert!(!is_due(&judged.clone().once_read()), "{case}");
                // Its languages and the rest of its sound are known all the while.
                assert_ne!(judged.standing_unkept("a", path), Standing::Due, "{case}");
                assert!(!judged.waits_for_its_sound_alone("a", path), "{case}");
                let wanted = Wanted::of_title(prefs, &skyfall());
                let release = quality(false).unwrap();
                let file = super::file_quality(&release, path, Some(&read), &wanted);
                assert_eq!(file.kinds_due, waits, "{case}");
            }
        }
    }

    /// Rule 37 of the points design: a name says of which kind of its format a track is, and
    /// nothing else of a track that says its format.
    #[test]
    fn a_name_adds_to_a_track_only_what_the_file_leaves_out() {
        use Channels::{FiveOne, SevenOne, Stereo};
        use Sound::{
            Aac, Another, Dd, DdPlus, DdPlusAtmos, Dts, DtsHdMa, DtsX, Lossless, TrueHd,
            TrueHdAtmos,
        };
        for (format, name, counts_as) in [
            (Some(TrueHd), TrueHdAtmos, TrueHdAtmos),
            (Some(DdPlus), DdPlusAtmos, DdPlusAtmos),
            (Some(Dts), DtsX, DtsX),
            (Some(Dts), DtsHdMa, DtsHdMa),
            (Some(DtsHdMa), DtsX, DtsX),
            // Atmos of the other format, as a name that gives none is read by its source.
            (Some(DdPlus), TrueHdAtmos, DdPlusAtmos),
            (Some(TrueHd), DdPlusAtmos, TrueHdAtmos),
            // The file knows better.
            (Some(DdPlusAtmos), DdPlus, DdPlusAtmos),
            (Some(DtsHdMa), Dts, DtsHdMa),
            (Some(Dd), TrueHdAtmos, Dd),
            (Some(Dd), DdPlus, Dd),
            (Some(DdPlus), Dd, DdPlus),
            (Some(TrueHd), DtsHdMa, TrueHd),
            (Some(Aac), DtsX, Aac),
            (Some(Another), Lossless, Another),
            // The file says nothing.
            (None, DtsHdMa, DtsHdMa),
        ] {
            let found = counted(
                &[("eng", format, 2)],
                (Some(name), Some(SevenOne)),
                &[],
                &[],
            );
            let expected = Some((Some(counts_as), Some(Stereo)));
            assert_eq!(found, expected, "{format:?} named {name:?}");
        }
        let named = (Some(Dd), Some(FiveOne));
        let found = counted(&[("eng", None, 0)], named, &[], &[]);
        assert_eq!(found, Some(named));

        // A name speaks of the track of its own format where the file has one: here the English
        // track is no Atmos, and one that says nothing is not the Russian one.
        let named = (Some(TrueHdAtmos), Some(SevenOne));
        let russian = ("rus", Some(TrueHd), 8);
        let found = counted(&[russian, ("eng", Some(DdPlus), 6)], named, &[], &[]);
        assert_eq!(found, Some((Some(DdPlus), Some(FiveOne))));
        let found = counted(&[russian, ("eng", None, 0)], named, &[], &[]);
        assert_eq!(found, Some((None, None)));

        // The points are asked for what a track counts as, so a name can lift one over another.
        let film = [("eng", Some(DdPlus), 6), ("eng", Some(TrueHd), 6)];
        let points = [(DdPlus, Some(5)), (TrueHd, Some(1)), (TrueHdAtmos, Some(9))];
        let found = counted(&film, (Some(TrueHdAtmos), None), &points, &[]);
        assert_eq!(found, Some((Some(TrueHdAtmos), Some(FiveOne))));
    }

    /// Rule 36 of the points design: the sound of a file's own name comes before its release's, and
    /// a file whose name says nothing has the release's.
    #[test]
    fn a_quality_holds_the_sound_of_the_nearest_name() {
        let release = QualitySummary {
            sound: Some(Sound::Dts),
            channels: Some(Channels::FiveOne),
            ..quality(false).unwrap()
        };
        for (path, sound) in [
            ("Show.S01E01.mkv", (Sound::Dts, Channels::FiveOne)),
            ("Show.S01E01.AAC2.0.mkv", (Sound::Aac, Channels::Stereo)),
        ] {
            let read = file_quality(&release, path, None);
            let judged = as_read(path, release.clone(), None);
            for quality in [read, judged] {
                let found = (quality.sound.unwrap(), quality.channels.unwrap());
                assert_eq!(found, sound, "{path}");
            }
        }
    }

    /// [`super::file_quality`] of a title made in English under the points DMM starts with.
    fn file_quality(
        release: &QualitySummary,
        path: &str,
        reading: Option<&Reading>,
    ) -> QualitySummary {
        let prefs = prefs();
        let wanted = Wanted::of_title(&prefs, &skyfall());
        super::file_quality(release, path, reading, &wanted)
    }

    /// The test settings with these points.
    fn with_points(set: impl Fn(&mut Points)) -> QualityPrefs {
        let mut prefs = prefs();
        set(&mut prefs.points);
        prefs
    }

    /// A reading of a file with these sound tracks and English subtitles.
    fn heard(tracks: &[(&str, Option<Sound>, u32)]) -> Reading {
        let mut read = reading(&[], &["eng"]);
        read.tracks.extend(sound_tracks(tracks));
        read
    }

    /// The review focus of the plan for sound and channels, on what every comparison reads: a better
    /// track in a language nobody wants does not count, nor does a "Never" that another wanted track
    /// is free of. The points may change after the files were judged.
    #[test]
    fn a_file_counts_by_the_sound_of_its_wanted_track() {
        use Channels::{FiveOne, SevenOne, Stereo};
        use Sound::{Aac, Dd, Dts, TrueHd};
        let kinds_of = |tracks: &[(&str, Option<Sound>, u32)], prefs: &QualityPrefs| {
            let records = [("a".to_string(), film_added(skyfall(), PATH))];
            let rows = readings(vec![("a", PATH, heard(tracks))]);
            let sound_of = |judged: &Judged| {
                let rec = judged.as_judged("a", &records[0].1);
                let quality = rec.read_files()[0].quality.clone().unwrap();
                assert!(!quality.kinds_due);
                (quality.kinds().sound.unwrap(), quality.channels.unwrap())
            };
            let judged = Judged::of(&records, &rows, &Keeps::new(), prefs);
            let at_0 = QualityPrefs {
                points: Points::default(),
                ..prefs.clone()
            };
            let before = Judged::of(&records, &rows, &Keeps::new(), &at_0);
            assert_eq!(sound_of(&before.under(&prefs.points)), sound_of(&judged));
            // A staged file and a search result are judged the same.
            let wanted = Wanted::of_title(prefs, &skyfall());
            let staged = super::file_quality(
                &quality(false).unwrap(),
                PATH,
                Some(&heard(tracks)),
                &wanted,
            );
            assert_eq!(
                (staged.sound.unwrap(), staged.channels.unwrap()),
                sound_of(&judged)
            );
            sound_of(&judged)
        };
        let dubbed = [("rus", Some(TrueHd), 8), ("eng", Some(Dd), 2)];
        let best = with_points(|p| (p.truehd.points, p.seven_one.points) = (500, 500));
        assert_eq!(kinds_of(&dubbed, &best), (Dd, Stereo));
        let both = [("eng", Some(Dts), 6), ("eng", Some(Aac), 2)];
        assert_eq!(kinds_of(&both, &prefs()), (Dts, FiveOne));
        let never = with_points(|p| p.dts.never = true);
        assert_eq!(kinds_of(&both, &never), (Aac, Stereo));
        let subtracted = with_points(|p| p.five_one.points = -1);
        assert_eq!(kinds_of(&both, &subtracted), (Aac, Stereo));
        let another = AudioReq::Lang("ru".into());
        let russian = QualityPrefs {
            audio: another,
            ..best
        };
        assert_eq!(kinds_of(&dubbed, &russian), (TrueHd, SevenOne));
    }

    /// A commentary has no points and no "Never": an AAC one keeps no DTS file from being ruled out,
    /// and one in more channels, or of a kind on "Never", changes nothing. The same holds for a
    /// file of a staged release, for a release a search finds again, and for the track that a page
    /// says counts.
    #[test]
    fn a_commentary_has_no_points() {
        use Channels::{FiveOne, Stereo};
        use Sound::{Aac, Dd, Dts};
        let with_a_commentary = |of_the_film: (Sound, u32), commentary: (Sound, u32)| {
            let track = |(format, channels)| ("eng", Some(format), channels);
            let mut read = heard(&[track(of_the_film), track(commentary)]);
            let last = read.tracks.last_mut().unwrap();
            last.commentary = true;
            read
        };
        let (dts, aac, dd) = ((Dts, 6), (Aac, 2), (Dd, 2));
        let never = with_points(|p| (p.dts.never, p.aac.points) = (true, 50));
        for (read, sound, is_ruled_out) in [
            (with_a_commentary(dts, aac), (Dts, FiveOne), true),
            (with_a_commentary(dd, dts), (Dd, Stereo), false),
            (with_a_commentary(dd, aac), (Dd, Stereo), false),
        ] {
            let case = format!("{:?}", read.tracks);
            let sound = (Some(sound.0), Some(sound.1));
            let records = [("a".to_string(), film_added(skyfall(), PATH))];
            let rows = readings(vec![("a", PATH, read.clone())]);
            let judged = Judged::of(&records, &rows, &Keeps::new(), &never);
            let record = judged.as_judged("a", &records[0].1);
            let file = &record.read_files()[0];
            let in_the_library = file.quality.clone().unwrap();
            let counted = judged.track_counted("a", file).unwrap();
            assert!(!counted.commentary, "{case}");

            let wanted = Wanted::of_title(&never, &skyfall());
            let release = quality(false).unwrap();
            let staged = super::file_quality(&release, PATH, Some(&read), &wanted);
            let mut found = crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Film.2020.1080p.BluRay.x265\nRD+".into(),
                info_hash: "A".into(),
                file_idx: None,
                file_name: None,
            });
            super::as_read(&mut found, &rows, &wanted);
            for quality in [in_the_library, staged, found.read.unwrap()] {
                assert_eq!((quality.sound, quality.channels), sound, "{case}");
                let ruled_out = never.points.ruled_out(&quality.kinds());
                assert_eq!(ruled_out.is_some(), is_ruled_out, "{case}");
            }
        }
    }

    /// Rule 40 of the points design: what is not read for its sound waits only while the two rows
    /// can make a difference, and what no read can settle never waits.
    #[test]
    fn a_file_waits_for_its_sound_only_while_that_can_make_a_difference() {
        let same_everywhere = with_points(|p| {
            for field in &crate::points::sound_fields()[..Sound::ALL.len()] {
                (field.of)(p).points = -7;
            }
        });
        let settings = [
            ("as DMM starts", prefs(), false),
            ("every format alike", same_everywhere, false),
            ("points", with_points(|p| p.dts.points = 1), true),
            ("channels", with_points(|p| p.mono.points = -1), true),
            ("never", with_points(|p| p.five_one.never = true), true),
            ("another row", with_points(|p| p.av1.never = true), false),
        ];
        let by_99f926c = |reading: Reading| Reading {
            sound_read: false,
            ..reading
        };
        let dts = [("eng", Some(Sound::Dts), 6)];
        let files = [
            // The path, its reading, and whether it waits while the sound matters.
            (PATH, Some(heard(&dts)), false),
            (PATH, Some(by_99f926c(heard(&[("eng", None, 0)]))), true),
            // Found unreadable: no tracks.
            (PATH, Some(reading(&[], &[])), false),
            ("Film.2020.1080p.WEB.DTS.5.1.avi", None, false),
        ];
        for (case, prefs, matters) in &settings {
            assert_eq!(prefs.points.sound_matters(), *matters, "{case}");
            for (path, reading, waits) in &files {
                let records = [("a".to_string(), film_added(skyfall(), path))];
                let rows = (reading.iter()).map(|r| ("a", *path, r.clone())).collect();
                let judged = Judged::of(&records, &readings(rows), &Keeps::new(), prefs);
                let rec = judged.as_judged("a", &records[0].1);
                let quality = rec.read_files()[0].quality.clone().unwrap();
                let expected = *waits && *matters;
                assert_eq!(quality.kinds_due, expected, "{case}: {path} {reading:?}");
                let once_read = judged.clone().once_read().as_judged("a", &records[0].1);
                assert!(
                    !once_read.read_files()[0]
                        .quality
                        .as_ref()
                        .unwrap()
                        .kinds_due
                );
                if let Some(reading) = reading {
                    let is_read = reading.is_read_for(path, &prefs.points);
                    assert_eq!(is_read, !expected, "{case}");
                    let wanted = Wanted::resolved(prefs);
                    let release = QualitySummary::default();
                    let staged = super::file_quality(&release, path, Some(reading), &wanted);
                    assert_eq!(staged.kinds_due, expected, "{case}");
                }
            }
        }
    }

    /// Judging a quality that was judged already changes nothing: the sound of the track that counts
    /// never passes for what the names say. The names of these releases give Atmos, DTS:X or the
    /// channels, their files' own say nothing, and what the names add is worth less than what the
    /// file says by itself, or is on "Never", so that another track counts.
    #[test]
    fn a_quality_judged_twice_counts_as_one_judged_once() {
        use Sound::{Aac, Dd, DdPlus, Dts, TrueHd};
        let settings = [
            prefs(),
            with_points(|p| (p.truehd_atmos.never, p.truehd.points) = (true, 50)),
            with_points(|p| (p.truehd_atmos.points, p.truehd.points) = (-30, 50)),
            with_points(|p| (p.dts_x.never, p.dd.points) = (true, 9)),
            with_points(|p| (p.seven_one.never, p.stereo.points) = (true, 20)),
        ];
        let sounds: [&[(&str, Option<Sound>, u32)]; 5] = [
            &[("eng", Some(TrueHd), 8), ("eng", Some(Dd), 2)],
            &[("eng", Some(Dts), 6), ("eng", Some(DdPlus), 6)],
            &[("eng", None, 0), ("eng", Some(Aac), 2)],
            &[("rus", Some(TrueHd), 8), ("eng", Some(Dts), 0)],
            &[],
        ];
        let named = |sound, channels| QualitySummary {
            sound,
            channels,
            dts: Some(Sound::DtsX),
            ..quality(false).unwrap()
        };
        let releases = [
            named(Some(Sound::TrueHdAtmos), Some(Channels::SevenOne)),
            named(Some(Sound::DtsX), None),
            named(None, None),
        ];
        let mut picked_another = 0;
        for prefs in &settings {
            for tracks in &sounds {
                for release in &releases {
                    let mut rec = film_added(skyfall(), PATH);
                    let Files::Read(files) = &mut rec.files else {
                        unreachable!()
                    };
                    files[0].quality = Some(release.clone());
                    let records = [("a".to_string(), rec)];
                    let rows = readings(vec![("a", PATH, heard(tracks))]);
                    let judged = Judged::of(&records, &rows, &Keeps::new(), prefs);
                    let once = judged.as_judged("a", &records[0].1);
                    let twice = judged.as_judged("a", &once);
                    let of = |rec: &TorrentRecord| rec.read_files()[0].quality.clone().unwrap();
                    let (once, twice) = (of(&once), of(&twice));
                    let as_the_file = judged.as_the_file("a", PATH, &once);
                    let case = format!("{tracks:?} named {:?}", release.sound);
                    assert_eq!(once.kinds(), twice.kinds(), "{case}");
                    assert_eq!(once.kinds(), as_the_file.kinds(), "{case}");
                    picked_another += usize::from(once.sound == Some(Dd));
                }
            }
        }
        assert!(
            picked_another > 0,
            "a track the names say nothing of counts"
        );
    }

    /// Rule 17 of the points design, for the sound: a release found again counts by the sound of its
    /// file, where DMM read that. The codec and the picture of files that differ in their sound stay
    /// those that were read, and the other way round.
    #[test]
    fn a_release_found_again_counts_by_the_sound_of_its_file() {
        use Channels::{FiveOne, Stereo};
        use SaidBy::{TheFile, TheFileInPart, TheName};
        use Sound::{Aac, DdPlus, DdPlusAtmos};
        let read = |codec: Codec, format: Sound, channels: u32| Reading {
            video: Some(Video {
                codec: Some(codec),
                ..Video::default()
            }),
            ..heard(&[
                ("rus", Some(Sound::TrueHd), 8),
                ("eng", Some(format), channels),
            ])
        };
        let (h264, hevc) = (Codec::H264, Codec::Hevc);
        let before = |reading: Reading| Reading {
            tracks: mkv(&["eng"], &["eng"]),
            sound_read: false,
            ..reading
        };
        let atmos = (Some(DdPlusAtmos), Some(FiveOne));
        let named = Some("a.mkv");
        for (case, file_name, rows, kinds, said) in [
            (
                "its one file",
                None,
                vec![("a.mkv", read(h264, Aac, 2))],
                (h264, Some(Aac), Some(Stereo)),
                (TheFile, TheFile, TheFile),
            ),
            (
                "a file whose Atmos its name gives",
                named,
                vec![("a.mkv", read(h264, DdPlus, 6))],
                (h264, atmos.0, atmos.1),
                (TheFile, TheFileInPart, TheFile),
            ),
            (
                "read by 99f926c",
                named,
                vec![("a.mkv", before(read(h264, Aac, 2)))],
                (h264, atmos.0, atmos.1),
                (TheFile, TheName, TheName),
            ),
            (
                "files that differ in their sound",
                None,
                vec![
                    ("a.mkv", read(h264, Aac, 2)),
                    ("b.mkv", read(h264, DdPlus, 2)),
                ],
                (h264, atmos.0, atmos.1),
                (TheFile, TheName, TheName),
            ),
            (
                "files that differ in their codec",
                None,
                vec![("a.mkv", read(h264, Aac, 2)), ("b.mkv", read(hevc, Aac, 2))],
                (hevc, Some(Aac), Some(Stereo)),
                (TheName, TheFile, TheFile),
            ),
        ] {
            let mut info = crate::release::parse(&crate::release::RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Film.2020.1080p.WEB-DL.DDP5.1.Atmos.x265\nRD+".into(),
                info_hash: "abc".into(),
                file_idx: None,
                file_name: file_name.map(str::to_string),
            });
            let recorded = QualitySummary::of(&info);
            let rows = rows.into_iter().map(|(path, read)| ("abc", path, read));
            let prefs = prefs();
            let wanted = Wanted::of_title(&prefs, &skyfall());
            let from = super::as_read(&mut info, &readings(rows.collect()), &wanted);
            let found = info.kinds();
            let found = (found.codec.unwrap(), found.sound, found.channels);
            assert_eq!(found, kinds, "{case}");
            assert_eq!((from.codec, from.sound, from.channels), said, "{case}");
            assert_eq!(QualitySummary::of(&info), recorded, "{case}");
        }
    }

    /// An admin's decision to keep a file is about its languages. Its kinds are as read.
    #[test]
    fn a_kept_file_has_the_kinds_it_was_read_with() {
        let records = [("a".to_string(), film_added(skyfall(), PATH))];
        let row = Reading {
            video: Some(Video {
                codec: Some(Codec::Av1),
                ..Video::default()
            }),
            ..reading(&["eng"], &[])
        };
        let rows = readings(vec![("a", PATH, row)]);
        let judged = Judged::of(&records, &rows, &kept(&[("a", PATH)]), &prefs());
        let rec = judged.as_judged("a", &records[0].1);
        let quality = rec.read_files()[0].quality.as_ref().unwrap();
        assert_eq!(quality.codec, Some(Codec::Av1));
        assert!(!quality.unverified, "its languages are not judged");
    }

    /// Before the scan has placed a torrent's files, the ones that were read are judged for the
    /// title it was fetched for, and a pack's others are due.
    #[test]
    fn a_torrent_the_scan_has_not_placed_is_judged_by_what_was_read() {
        let title = in_english(show(7, "A Show", "2020"));
        let unread = |episodes: Vec<(u32, u32)>, unverified: bool| TorrentRecord {
            files: Files::Unread {
                episodes,
                quality: quality(unverified),
            },
            ..fetched(&title, vec![title.clone()], vec![])
        };
        let of = |rec: TorrentRecord, rows| {
            let records = [("a".to_string(), rec)];
            let judged = Judged::of(&records, &readings(rows), &Keeps::new(), &prefs());
            let slot = episode_slot(7, 1, 1);
            (
                judged.standing("a", "S01E01.mkv", &slot),
                judged.standing("a", "S01E02.mkv", &slot),
            )
        };
        let passed = Standing::Passed { stated: true };
        let eng = || vec![("a", "S01E01.mkv", reading(&["eng"], &["eng"]))];
        let pack = vec![(1, 1), (1, 2)];
        assert_eq!(
            of(unread(pack.clone(), false), eng()),
            (passed, Standing::Due)
        );
        assert_eq!(of(unread(vec![(1, 1)], false), vec![]).0, passed);
        assert_eq!(
            of(unread(vec![(1, 1)], true), vec![]).0,
            Standing::Unchecked(Why::Tracks)
        );
        let rus = vec![("a", "S01E01.mkv", reading(&["rus"], &["eng"]))];
        assert_eq!(of(unread(pack, false), rus).0, Standing::WrongSound);
    }

    /// Two spellings of one code are one language. Any other change is a change, also one between a
    /// macrolanguage and its member, after which a file that passed can fail.
    #[test]
    fn a_change_of_the_code_is_a_change_of_language() {
        let wanting = |sound: &str, subtitles: &str| QualityPrefs {
            audio: AudioReq::Lang(sound.into()),
            subtitle: SubReq::Lang(subtitles.into()),
            ..crate::config::AcquisitionConfig::default().prefs
        };
        for (old, new, same) in [
            ("en", "eng", true),
            ("fra", "fre", true),
            ("zh", "yue", false),
            ("no", "nob", false),
            ("en", "fr", false),
        ] {
            let before = wanting(old, old);
            assert_eq!(
                same_languages(&before, &wanting(new, old)),
                same,
                "{old} to {new}"
            );
            assert_eq!(
                same_languages(&before, &wanting(old, new)),
                same,
                "{old} to {new}"
            );
        }
    }

    #[test]
    fn the_day_after_a_change_is_settling() {
        let changed = 1_000_000;
        assert!(settling(Some(changed), changed));
        assert!(settling(Some(changed), changed + 86_399));
        assert!(!settling(Some(changed), changed + 86_400));
        // A time in the future was noted by a clock that ran ahead: the day has not passed.
        assert!(settling(Some(changed), changed - 1));
        assert!(settling(Some(changed), 0));
        assert!(!settling(None, changed));
    }

    #[test]
    fn a_search_waits_a_week_or_for_a_changed_setting() {
        const DAY: u64 = 86_400;
        let searched = 1_000_000;
        // Never searched for: due, whatever the settings did.
        assert!(search_due(None, None, searched));
        assert!(search_due(None, Some(searched), searched));
        // No change: a week.
        assert!(!search_due(Some(searched), None, searched));
        assert!(!search_due(Some(searched), None, searched + 7 * DAY - 1));
        assert!(search_due(Some(searched), None, searched + 7 * DAY));
        // A change after the search: when its day is over.
        let changed = searched + 2 * DAY;
        assert!(!search_due(
            Some(searched),
            Some(changed),
            changed + DAY - 1
        ));
        assert!(search_due(Some(searched), Some(changed), changed + DAY));
        // A change less than a day before the search, which its day had not ended by.
        let changed = searched - DAY + 1;
        assert!(!search_due(Some(searched), Some(changed), searched));
        assert!(search_due(Some(searched), Some(changed), searched + 1));
        // A change whose day was over by the search, which was made under the new setting: a week.
        let changed = searched - DAY;
        assert!(!search_due(Some(searched), Some(changed), searched + 1));
        assert!(!search_due(
            Some(searched),
            Some(changed),
            searched + 7 * DAY - 1
        ));
        assert!(search_due(
            Some(searched),
            Some(changed),
            searched + 7 * DAY
        ));
    }

    #[test]
    fn a_stored_reading_reads_back_and_may_lack_the_optional_fields() {
        let mut written = reading(&["eng*", "?"], &["fre"]);
        written.searched_at = Some(9);
        written.last_read_at = Some(8);
        let json = serde_json::to_string(&written).unwrap();
        assert_eq!(serde_json::from_str::<Reading>(&json).unwrap(), written);

        let bare = r#"{"at":1,"bytes":1,"tracks":[{"kind":"Audio","language":"eng"}]}"#;
        assert_eq!(
            serde_json::from_str::<Reading>(bare).unwrap(),
            Reading {
                at: 1,
                bytes: 1,
                tracks: vec![Track {
                    kind: TrackKind::Audio,
                    language: Some("eng".into()),
                    assumed: false,
                    ..Default::default()
                }],
                searched_at: None,
                video: None,
                sound_read: false,
                commentary_read: false,
                streams_read: false,
                last_read_at: None,
            }
        );

        // What an earlier build wrote says nothing of a commentary or of Atmos, and reads as it did.
        let before = r#"{"at":1,"bytes":1,"tracks":[{"kind":"Audio","language":"rus","assumed":false,"format":"Dts","channels":6},{"kind":"Audio","language":"eng","assumed":false}],"searched_at":null,"video":{"codec":null,"picture":null,"width":0,"height":0},"sound_read":true}"#;
        let read: Reading = serde_json::from_str(before).unwrap();
        let mut tracks = mkv(&["rus", "eng"], &[]);
        (tracks[0].format, tracks[0].channels) = (Some(Sound::Dts), Some(6));
        let expected = Reading {
            tracks,
            commentary_read: false,
            streams_read: false,
            ..reading(&[], &[])
        };
        assert_eq!(read, expected);
        assert!(read.is_read_for(PATH, &with_points(|p| p.dts.points = 1).points));
    }

    // ── keeping a file anyway ────────────────────────────────────────────────

    /// A library of the film 7 in two copies, each in a torrent added by hand and listed by the
    /// debrid service: `kept`, in Russian, which an admin is about to keep, and `other`, in
    /// English, which the film's slot names.
    async fn two_copies_of_a_film() -> (AppState, UserRecord) {
        let store = Store::in_memory();
        let title = in_english(film(7, "A Film", "2020"));
        for (hash, sound) in [("kept", "rus"), ("other", "eng")] {
            let path = format!("{hash}.mkv");
            let record = added_directly(vec![title.clone()], vec![film_file(&path, 5, 7)]);
            store.put_torrent(hash.into(), record).await.unwrap();
            let read = mkv(&[sound], &["eng"]).into();
            store
                .put_reading(hash.into(), path.clone(), 5, read, 1)
                .await
                .unwrap();
            let info = crate::rd_client::TorrentInfo {
                id: format!("id-{hash}"),
                hash: hash.into(),
                status: "downloaded".into(),
                ..Default::default()
            };
            store
                .put_infos(vec![(info.id.clone(), info)])
                .await
                .unwrap();
        }
        store
            .put_selection(movie_slot(7), slot_entry("other", "other.mkv"))
            .await
            .unwrap();
        let provider = std::sync::Arc::new(crate::provider::MockProvider::default());
        let app =
            crate::tasks::test_support::app_before_setup(store.clone(), provider, None, false)
                .await;
        let admin = crate::ui::test_support::person(&store, "Ada", crate::users::Role::Admin).await;
        (app, admin)
    }

    fn slot_entry(hash: &str, path: &str) -> SelectionEntry {
        SelectionEntry {
            hash: hash.into(),
            file_path: path.into(),
        }
    }

    /// Rules 34 and 36: a keep stores who kept the file and when, with its size, and takes the
    /// film's slot from the other copy; with no slot, it makes one.
    #[tokio::test]
    async fn a_keep_stores_the_decision_and_takes_the_films_slot() {
        let (app, admin) = two_copies_of_a_film().await;
        let kept = super::keep(&app, "KEPT", &["kept.mkv".to_string()], &admin, 42).await;
        assert_eq!(kept.unwrap(), super::KeepAnswer::Kept);
        let keeps = app.store.try_all_keeps().await.unwrap();
        let row = keeps["kept"]["kept.mkv"].clone().unwrap();
        assert_eq!(
            row,
            Keep {
                by: admin.id.clone(),
                by_name: "Ada".into(),
                at: 42,
                bytes: 5,
                ended_for: Vec::new(),
                slots: vec![movie_slot(7)],
            }
        );
        let slot = app.store.get_selection(movie_slot(7)).await;
        assert_eq!(slot, Some(slot_entry("kept", "kept.mkv")));

        let (app, admin) = two_copies_of_a_film().await;
        app.store.remove_selection(movie_slot(7)).await.unwrap();
        super::keep(&app, "kept", &["kept.mkv".to_string()], &admin, 42)
            .await
            .unwrap();
        let slot = app.store.get_selection(movie_slot(7)).await;
        assert_eq!(slot, Some(slot_entry("kept", "kept.mkv")));
    }

    /// Rule 34: a keep takes no slot of a copy the library cannot serve from, as the repoint asks it
    /// (one still being checked, one the instant repair hides, one whose corrections row does not
    /// decode), and leaves a slot whose copy is being played to the repoint. The decision is stored
    /// all the same. A copy the debrid service no longer lists is kept by nothing (ruling AI), nor is
    /// a file the copy is turned away for, since the mark would end the keep (rule 37).
    #[tokio::test]
    async fn a_keep_takes_no_slot_it_cannot_serve_from() {
        for case in [
            "pending",
            "hidden by repair",
            "corrections unreadable",
            "not listed",
            "turned away",
            "being played",
        ] {
            let (app, admin) = two_copies_of_a_film().await;
            match case {
                "pending" => {
                    let mut rec = app.store.get_torrent("kept".into()).await.unwrap();
                    rec.status = OwnedStatus::Pending;
                    app.store.put_torrent("kept".into(), rec).await.unwrap();
                }
                "hidden by repair" => app.repair_manager.mark_broken("id-kept").await,
                "corrections unreadable" => {
                    app.store
                        .put_raw_row("corrections", "kept", b"not a correction");
                }
                "not listed" => app
                    .store
                    .remove_infos(vec!["id-kept".into()])
                    .await
                    .unwrap(),
                "turned away" => {
                    let row = crate::turned_away::TurnedAwayRow {
                        hash: "kept".into(),
                        name: None,
                        scope: crate::turned_away::Scope::Everything,
                        titles: vec![TitleRef {
                            kind: MediaKind::Movie,
                            tmdb_id: 7,
                        }],
                        reason: crate::turned_away::Reason::WrongLanguage,
                        by: admin.id.clone(),
                        by_name: "Ada".into(),
                        at: 1,
                    };
                    app.store.turn_away(vec![row]).await.unwrap();
                }
                _ => app.read_activity.touch("other").await,
            }
            let kept = super::keep(&app, "kept", &["kept.mkv".to_string()], &admin, 42)
                .await
                .unwrap();
            let keeps_it = !matches!(case, "not listed" | "turned away");
            let answer = match case {
                "not listed" => super::KeepAnswer::NotHeld,
                "turned away" => super::KeepAnswer::Marked,
                _ => super::KeepAnswer::Kept,
            };
            assert_eq!(kept, answer, "{case}");
            let keeps = app.store.try_all_keeps().await.unwrap();
            let stored = keeps
                .get("kept")
                .is_some_and(|k| k.contains_key("kept.mkv"));
            assert_eq!(stored, keeps_it, "{case}");
            let slot = app.store.get_selection(movie_slot(7)).await;
            assert_eq!(slot, Some(slot_entry("other", "other.mkv")), "{case}");
        }
    }

    /// A keep holds `AppState::redundant_removal` from its first write to its last, so it waits for
    /// a dedup pass or a prune that is deleting, which judged the keeps before it began, and the
    /// next pass sees it.
    #[tokio::test]
    async fn a_keep_waits_for_a_dedup_pass_that_is_deleting() {
        let (app, admin) = two_copies_of_a_film().await;
        let dedup = app.redundant_removal.clone().lock_owned().await;
        let keeping = {
            let app = app.clone();
            tokio::spawn(async move {
                super::keep(&app, "kept", &["kept.mkv".to_string()], &admin, 42).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!keeping.is_finished());
        assert!(app.store.try_all_keeps().await.unwrap().is_empty());
        drop(dedup);
        assert_eq!(keeping.await.unwrap().unwrap(), super::KeepAnswer::Kept);
        assert!(app.store.try_all_keeps().await.unwrap()["kept"].contains_key("kept.mkv"));

        // A pass that deletes the copy while the keep waits leaves nothing to keep.
        let (app, admin) = two_copies_of_a_film().await;
        let dedup = app.redundant_removal.clone().lock_owned().await;
        let keeping = {
            let app = app.clone();
            tokio::spawn(async move {
                super::keep(&app, "kept", &["kept.mkv".to_string()], &admin, 42).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        app.store.forget_torrent("kept".into()).await.unwrap();
        drop(dedup);
        assert_eq!(keeping.await.unwrap().unwrap(), super::KeepAnswer::NotHeld);
        assert!(app.store.try_all_keeps().await.unwrap().is_empty());
    }

    /// Finding N5 of the second review: a mark as bad written while a keep waits for
    /// `redundant_removal` is seen by the keep once it has the lock, so the file it marks is not
    /// kept.
    #[tokio::test]
    async fn a_keep_that_waited_keeps_no_file_marked_meanwhile() {
        use crate::turned_away::fixtures::row;
        let (app, admin) = two_copies_of_a_film().await;
        let held = app.redundant_removal.clone().lock_owned().await;
        let keeping = {
            let app = app.clone();
            tokio::spawn(async move {
                super::keep(&app, "kept", &["kept.mkv".to_string()], &admin, 42).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!keeping.is_finished());
        let mark = row("kept", crate::turned_away::Scope::Everything, vec![], 41);
        app.store.turn_away_unless_there(vec![mark]).await.unwrap();
        drop(held);
        assert_eq!(keeping.await.unwrap().unwrap(), super::KeepAnswer::Marked);
        assert!(app.store.try_all_keeps().await.unwrap().is_empty());
        let slot = app.store.get_selection(movie_slot(7)).await;
        assert_eq!(slot, Some(slot_entry("other", "other.mkv")));
    }

    /// The screen of a keep is drawn from what a keep would take: the slots another copy holds.
    #[tokio::test]
    async fn the_slots_a_keep_takes_are_those_it_would_write() {
        let (app, _) = two_copies_of_a_film().await;
        let rec = app.store.get_torrent("kept".into()).await.unwrap();
        let paths = ["kept.mkv".to_string()];
        let taken = slots_to_take(&app, "kept", &rec, &paths).await.unwrap();
        assert_eq!(
            taken,
            [Taken {
                slot: movie_slot(7),
                path: "kept.mkv".into(),
                now: Some(slot_entry("other", "other.mkv")),
            }]
        );
        // A film's slot naming any file of the copy is the copy's already.
        app.store
            .put_selection(movie_slot(7), slot_entry("kept", "elsewhere.mkv"))
            .await
            .unwrap();
        let taken = slots_to_take(&app, "kept", &rec, &paths).await.unwrap();
        assert!(taken.is_empty(), "{taken:?}");
    }
}
