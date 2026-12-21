//! What the sound and subtitle languages of a file in the library mean (rules 12 to 20, 30, 34 and
//! 35 of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`): the tracks
//! read from a file are judged against the current settings and its title's languages each time the
//! answer is used. No I/O.

use crate::config::{AudioReq, QualityPrefs, SubReq};
use crate::probe::{
    is_known_language_code, lang_eq, to_iso639_2, verify, wanted_sound, LangReq, Track, TrackKind,
    Verify,
};
use crate::release::Container;
use crate::store::OwnedStatus;
use crate::torrents::{FileRecord, Origin, TorrentRecord};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// What was read from one file. The tracks are stored and not what they mean, so a changed setting
/// or a file moved to another title needs no new read (rule 14).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Reading {
    /// When the file was read.
    pub at: u64,
    /// The file's size, which with its name finds the file again in another debrid service's list.
    pub bytes: u64,
    /// Empty when the file was read and its tracks could not be parsed.
    pub tracks: Vec<Track>,
    /// When the upgrade engine last searched for a replacement and found nothing it could take
    /// (rule 30).
    #[serde(default)]
    pub searched_at: Option<u64>,
}

/// Every stored reading: by lowercased hash, then path.
pub type Readings = HashMap<String, HashMap<String, Reading>>;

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
}

/// Every stored decision to keep a file: by lowercased hash, then path. `None` is a row that does
/// not decode: its file counts as kept.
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
    /// There is no sound track, or no track could be read.
    Tracks,
    /// The languages of the file's title were never fetched, so the wanted sound is not known.
    LanguageUnknown,
}

/// The files of `record` that the reading job reads, whether it has read them yet or not (rule 1):
/// each file placed as a film or on an episode whose container the probe can parse, in a `Verified`
/// record that counts. A torrent DMM fetched that holds a single copy has none, since the check of
/// its fetch read that copy. A file the job does not read is never [`Standing::Due`].
pub fn files_to_read(record: &TorrentRecord) -> Vec<&FileRecord> {
    if !record.counts() || record.status != OwnedStatus::Verified {
        return Vec::new();
    }
    let mut copies: Vec<&FileRecord> = record
        .read_files()
        .iter()
        .filter(|f| f.placement.title().is_some())
        .collect();
    if record.origin == Origin::Fetched && copies.len() < 2 {
        return Vec::new();
    }
    copies.retain(|f| Container::from_name(&f.path).is_verifiable());
    copies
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

fn sound(tracks: &[Track]) -> impl Iterator<Item = &Track> {
    tracks.iter().filter(|t| t.kind == TrackKind::Audio)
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

/// How long after a change of a language setting nothing is replaced or deleted for its languages
/// (rule 14).
pub const SETTLE_SECS: u64 = 86_400;

/// How long after a search that found no replacement the next one waits (rule 30).
pub const SEARCH_AGAIN_SECS: u64 = 7 * 86_400;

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

/// Tracks and readings the tests of every module share.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// The tracks of an MKV with these sound and subtitle languages. `"?"` is a track that states no
    /// language, and `"eng*"` one with no language element, which the probe assumes is English.
    pub(crate) fn mkv(sound: &[&str], subtitles: &[&str]) -> Vec<Track> {
        let track = |kind: TrackKind, code: &str| Track {
            kind,
            language: (code != "?").then(|| code.trim_end_matches('*').to_string()),
            assumed: code.ends_with('*'),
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

    /// A reading of [`mkv`]'s tracks, made at 1 and never searched for.
    pub(crate) fn reading(sound: &[&str], subtitles: &[&str]) -> Reading {
        Reading {
            at: 1,
            bytes: 1,
            tracks: mkv(sound, subtitles),
            searched_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{mkv, reading};
    use super::*;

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
                }],
                searched_at: None,
            }
        );
    }
}
