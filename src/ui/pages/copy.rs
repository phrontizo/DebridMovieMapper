//! The page of a copy, for admins only (rules 31 to 39 of the re-match design,
//! `docs/superpowers/specs/2026-12-13-re-match-design.md`): what the debrid service holds for one
//! release, what DMM shows each of its files as and what it read of their languages (rules 39 and
//! 40 of the unread-files design,
//! `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`), what each scores (rule 33
//! of `docs/superpowers/specs/2026-12-21-points-design.md`), and the screens through which an admin
//! says what a file or a title of it really is, or removes such a correction.
//!
//! `/ui/copy/{id}` names the copy by the first 16 characters of its hash and by no title
//! (decision 15). `…/change` draws, by the fields it is given, the search for the right title,
//! the season and episode of a show chosen for one file, or the screen that says what the change
//! does and confirms it, which posts to the same address; `…/undo` confirms and makes the removal
//! of a correction. Each confirming form carries the fingerprint of the plan it was drawn from
//! (`correcting::Plan::fingerprint`), and a change answers 303 to the copy's page with a notice.
//!
//! `…/bad` marks the copy as bad, or with `file` one file of it placed on episodes (rules 22 to 26
//! of the releases design, `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md`):
//! it asks why, then turns the release away for everything it holds, or for those episodes, and
//! leaves the rest to the jobs that read the `turned_away` table. The copy keeps every slot it
//! fills until a replacement passes (rule 25). A mark ends any decision to keep what it marks.
//!
//! `…/keep` keeps a file that fails the language check whatever its languages, or with no `file`
//! every such file of the copy, and `…/unkeep` ends the decision (rules 33 to 37 of the unread-files
//! design): each draws a confirming screen, and its post leads back to the copy with a notice.

use super::steps::{Confirm, Steps, Words};
use super::{form_error, home_link, message, not_found};
use crate::correcting::{self, Plan, Refused, Subject, Target};
use crate::corrections::{by_listed_path, Correction};
use crate::fetch_pacing::FetchMiss;
use crate::languages::{slots_of, Judged, Keep, Keeps, Reading, Standing, Why};
use crate::numbering::FileNumbering;
use crate::points::{self, AKind, Channels, Codec, Points, Sound};
use crate::probe::{to_iso639_2, Track, TrackKind};
use crate::rd_client::TorrentInfo;
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::selection::served_quality;
use crate::short_hash;
use crate::store::{episode_slot, Store};
use crate::tasks::media_type_of;
use crate::titles::TitleRecord;
use crate::torrents::{FileRecord, Files, HeldTitle, Origin, Placement, TitleRef, TorrentRecord};
use crate::turned_away::{Reason, Scope, TurnedAwayRow, FORM_REASONS};
use crate::ui::html::{layout, title_path, Nav, Notice};
use crate::ui::http::{
    page, read_form, redirect, title_of_value, title_value, Form, MAX_FORM_BYTES,
};
use crate::ui::model::{
    episodes_fetched_again, in_a_sentence, possessives, short_date, UNKNOWN_TITLE,
};
use crate::ui::Ctx;
use crate::unfinished::Shown;
use crate::users::{Role, UserRecord};
use crate::vfs::{is_video_file, parse_se_all, MediaType};
use crate::watchlist::ListChange;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::{BTreeMap, HashMap, HashSet};
use tracing::{info, warn};

const COPY: &str = "/ui/copy/";

/// What the button of a search for the right title says while it waits is [`SEARCHING`]; the
/// season and episode form's says this while the confirming screen reads the show from TMDB.
pub(super) const CHECKING: &str = "Checking…";
/// What the confirming buttons say while the change, or the removal, is made.
pub(super) const CHANGING: &str = "Changing…";
const REMOVING: &str = "Removing…";

/// The way back from every screen of a change, which changes nothing.
const BACK: &str = "Back to the copy";

/// What the button of a mark as bad says while the mark is saved (decision 23).
const MARKING: &str = "Marking…";

/// What DMM does once a copy, or a file of it, is marked as bad (decision 23): it fetches a
/// replacement for what the mark leaves without one (rule 24), and nothing for a title nobody
/// lists (rule 32), or before setup is finished (rule 34). For an episode it fetches only what the
/// episode monitor fetches: never a special, and not an episode every lister has watched unless
/// one of them keeps the show forever.
const FETCHES_A_REPLACEMENT: &str =
    "DMM fetches a replacement and keeps this copy until one passes its checks.";
const NOBODY_LISTS_IT: &str = "Nothing is fetched, since nobody lists it.";
const NOT_UNTIL_SETUP: &str = "Nothing is fetched until setup is finished.";
const NO_SPECIALS: &str = "Nothing is fetched, since DMM does not fetch specials.";
const ALL_WATCHED: &str = "Nothing is fetched, since everyone who lists the show has watched it.";

/// What a mark says once a search for what it left without a copy missed (rule 26, decision 13).
const NOTHING_ELSE_FOUND: &str = "Nothing else was found.";

/// What an admin's pages say of a show's copy that lost its episodes when its show was placed again
/// (`TorrentRecord::lost_its_episodes`, rule 13 of the episode numbering design). The library does
/// nothing itself, so it is not the sentence's actor (ruling 28).
pub(super) const LOST_ITS_EPISODES: &str = "None of the episodes in this copy is one TMDB lists, \
    so they are not in the library. Correct it if you know which they are.";

/// [`LOST_ITS_EPISODES`] for several copies of a show, said once after their lines on the show's
/// page.
pub(super) const LOST_THEIR_EPISODES: &str = "None of the episodes in these copies is one TMDB \
    lists, so they are not in the library. Correct them if you know which they are.";

/// The `did` of the page a mark as bad leads back to.
const DID_BAD: &str = "bad";

/// Whether `path` is a copy's page or one of its addresses: `/ui/copy/` and one more segment,
/// alone or followed by `/change`, `/undo`, `/bad`, `/keep` or `/unkeep`. Whether a copy has that
/// id is for [`handle`].
pub(crate) fn is_copy_path(path: &str) -> bool {
    route(path).is_some()
}

/// The address of the page of the copy of the release `hash`: the first 16 characters of the hash
/// in lower case (decision 15). Only an admin's pages carry it.
pub(crate) fn copy_path(hash: &str) -> String {
    format!("{COPY}{}", id_of(hash))
}

fn id_of(hash: &str) -> String {
    hash.to_ascii_lowercase().chars().take(16).collect()
}

/// Which screen of a copy an address asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Page,
    Change,
    Undo,
    Bad,
    Keep,
    Unkeep,
}

/// The id and the screen `path` names.
fn route(path: &str) -> Option<(&str, Step)> {
    let rest = path.strip_prefix(COPY)?;
    let (id, step) = match rest.split_once('/') {
        None => (rest, Step::Page),
        Some((id, "change")) => (id, Step::Change),
        Some((id, "undo")) => (id, Step::Undo),
        Some((id, "bad")) => (id, Step::Bad),
        Some((id, "keep")) => (id, Step::Keep),
        Some((id, "unkeep")) => (id, Step::Unkeep),
        Some(_) => return None,
    };
    (!id.is_empty()).then_some((id, step))
}

/// An id [`copy_path`] writes: 16 lowercase hexadecimal digits.
fn is_copy_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A copy as its page reads it: the release's hash in lower case, its record, and the debrid
/// service's listing of it when the stored details hold one.
struct Held {
    hash: String,
    record: TorrentRecord,
    listing: Option<TorrentInfo>,
    /// The records that hold any title the copy holds, its own among them: what the page judges
    /// the languages of its files by.
    relatives: Vec<(String, TorrentRecord)>,
    /// The paths of its extras that the tree leaves out ([`left_out`]).
    left_out: HashSet<String>,
}

/// The copy whose hash starts with `id`: `None` when no copy's does, or more than one's.
async fn find(store: &Store, id: &str) -> Result<Option<Held>, crate::error::AppError> {
    if !is_copy_id(id) {
        return Ok(None);
    }
    let records = store.try_all_torrents().await?;
    let mut found = records
        .iter()
        .filter(|(hash, _)| hash.to_ascii_lowercase().starts_with(id));
    let (Some((hash, record)), None) = (found.next(), found.next()) else {
        return Ok(None);
    };
    let (hash, record) = (hash.to_ascii_lowercase(), record.clone());
    let titles = record.title_keys();
    let relatives = records
        .into_iter()
        .filter(|(other, rec)| {
            other.eq_ignore_ascii_case(&hash)
                || rec.title_keys().iter().any(|key| titles.contains(key))
        })
        .collect();
    let mut infos: Vec<(String, TorrentInfo)> = store.load_all_infos().await.into_iter().collect();
    infos.sort_by(|a, b| a.0.cmp(&b.0));
    let listing = infos
        .into_iter()
        .map(|(_, info)| info)
        .find(|info| info.hash.eq_ignore_ascii_case(&hash));
    // The page says itself what it cannot read of these two.
    let corrections = store.corrections_of(hash.clone()).await;
    let keeps = store.try_languages_of(&hash).await;
    let left_out = match (&corrections, &keeps) {
        (Ok(corrections), Ok((_, keeps))) => {
            left_out(&record, listing.as_ref(), corrections, Some(keeps))
        }
        _ => left_out(&record, listing.as_ref(), &[], None),
    };
    Ok(Some(Held {
        hash,
        record,
        listing,
        relatives,
        left_out,
    }))
}

/// Answer a request for a copy's page or one of its addresses. Only an admin may have any of
/// them, GET or POST, whether or not a copy has the id (rule 31); anyone else is refused as on
/// the Users page.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if ctx.user.role != Role::Admin {
        // A mark as bad, or a keep, changes nothing about what a copy is, so its address says what
        // it would have done.
        let why = match route(req.uri().path()) {
            Some((_, Step::Bad)) => "Only an admin can change a copy or mark it as bad. ",
            Some((_, Step::Keep | Step::Unkeep)) => {
                "Only an admin can keep a file whatever its languages, or stop keeping it. "
            }
            _ => "Only an admin can change what a copy is. ",
        };
        return message(
            StatusCode::FORBIDDEN,
            Some(&ctx.user),
            "Admins only",
            html! { (why) (home_link()) },
        );
    }
    let path = req.uri().path().to_string();
    let Some((id, step)) = route(&path) else {
        return not_found(Some(&ctx.user));
    };
    let copy = match find(&ctx.app.store, id).await {
        Ok(Some(copy)) => copy,
        Ok(None) => return not_found(Some(&ctx.user)),
        Err(e) => {
            warn!("A copy's page could not read the records: {e}");
            return copy_unavailable(&ctx);
        }
    };
    let here = copy_path(&copy.hash);
    let method = req.method().clone();
    let form = if method == Method::POST {
        read_form(req.into_body(), MAX_FORM_BYTES).await
    } else {
        Form::parse(req.uri().query().unwrap_or_default().as_bytes())
    };
    let form = match form {
        Ok(form) => form,
        Err(e) => return form_error(e, Some(&ctx.user), &here, "Back to the copy."),
    };
    match (method, step) {
        (Method::GET, Step::Page) => copy_page(&ctx, &copy, &form).await,
        (Method::GET, Step::Change) => change_screen(&ctx, &copy, &form).await,
        (Method::POST, Step::Change) => make_change(&ctx, &copy, &form).await,
        (Method::GET, Step::Undo) => undo_screen(&ctx, &copy, &form).await,
        (Method::POST, Step::Undo) => remove_correction(&ctx, &copy, &form).await,
        (Method::GET, Step::Bad) => bad_screen(&ctx, &copy, &form).await,
        (Method::POST, Step::Bad) => mark_bad(&ctx, &copy, &form).await,
        (Method::GET, Step::Keep) => keep_screen(&ctx, &copy, &form).await,
        (Method::POST, Step::Keep) => keep_files(&ctx, &copy, &form).await,
        (Method::GET, Step::Unkeep) => unkeep_screen(&ctx, &copy, &form).await,
        (Method::POST, Step::Unkeep) => unkeep_files(&ctx, &copy, &form).await,
        _ => not_found(Some(&ctx.user)),
    }
}

// ── what a page says of a file ───────────────────────────────────────────────

/// The names of the titles a screen speaks of: each title as the records and corrections it
/// draws from hold it, with its year.
#[derive(Default)]
pub(super) struct Names(Vec<HeldTitle>);

impl Names {
    pub(super) fn add<'a>(&mut self, titles: impl IntoIterator<Item = &'a HeldTitle>) {
        for title in titles {
            if !self
                .0
                .iter()
                .any(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
            {
                self.0.push(title.clone());
            }
        }
    }

    /// The title `title` as a page names it: "Skyfall (2012)", or the name `name_of` gives, or
    /// [`UNKNOWN_TITLE`], never its TMDB number.
    pub(super) fn of(
        &self,
        title: TitleRef,
        name_of: &dyn Fn(&(MediaType, u64)) -> Option<String>,
    ) -> String {
        self.0
            .iter()
            .find(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
            .map(named)
            .or_else(|| name_of(&(media_type_of(title.kind), title.tmdb_id)))
            .unwrap_or_else(|| UNKNOWN_TITLE.to_string())
    }
}

/// A stored title record's name with its year, when known; none for a record with no name.
pub(super) fn record_name(record: &TitleRecord) -> Option<String> {
    let name = record.title.trim();
    match &record.year {
        _ if name.is_empty() => None,
        Some(year) => Some(format!("{name} ({year})")),
        None => Some(name.to_string()),
    }
}

/// A title with its year, when known.
fn named(title: &HeldTitle) -> String {
    match &title.year {
        Some(year) => format!("{} ({year})", title.title),
        None => title.title.clone(),
    }
}

fn film(tmdb_id: u64) -> TitleRef {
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

/// The title a placement names or stands beside; none for a file on nothing.
fn placed_title(placement: &Placement) -> Option<TitleRef> {
    match placement {
        Placement::Film { tmdb_id } => Some(film(*tmdb_id)),
        Placement::Episodes { tmdb_id, .. } => Some(series(*tmdb_id)),
        Placement::Nothing { beside } => *beside,
    }
}

/// An episode as the pages write one: S01E02.
pub(super) fn code((season, episode): (u32, u32)) -> String {
    format!("S{season:02}E{episode:02}")
}

/// Episodes as a phrase: "S01E02", "S01E02 to S01E04" for a run of one season, else each code.
pub(super) fn codes(episodes: &[(u32, u32)]) -> String {
    let mut sorted = episodes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    match sorted.as_slice() {
        [] => "episodes".to_string(),
        [one] => code(*one),
        [first, .., last]
            if first.0 == last.0 && u64::from(last.1 - first.1) + 1 == sorted.len() as u64 =>
        {
            format!("{} to {}", code(*first), code(*last))
        }
        all => in_a_sentence(&all.iter().map(|e| code(*e)).collect::<Vec<_>>()),
    }
}

/// What one file is, as a noun phrase: "the film Skyfall (2012)", "S01E02 of Breaking Bad
/// (2008)", "a file beside Skyfall (2012)" or "not a film or an episode".
pub(super) fn what(placement: &Placement, name: &dyn Fn(TitleRef) -> String) -> String {
    match placement {
        Placement::Film { tmdb_id } => format!("the film {}", name(film(*tmdb_id))),
        Placement::Episodes { tmdb_id, episodes } => {
            format!("{} of {}", codes(episodes), name(series(*tmdb_id)))
        }
        Placement::Nothing {
            beside: Some(title),
        } => format!("a file beside {}", name(*title)),
        Placement::Nothing { beside: None } => "not a film or an episode".to_string(),
    }
}

/// The title the tree shows a copy's files placed on nothing beside (`vfs`, rule 11 of the re-match
/// design): the title of its largest video file placed on or beside a title it holds, among the
/// files the debrid service's `listing` keeps (`vfs::emittable_video_files`), as the tree chooses,
/// or among the record's files with no listing stored. `None` when it has no such file, and its
/// files on nothing are then not shown with any title.
fn served_beside(record: &TorrentRecord, listing: Option<&TorrentInfo>) -> Option<TitleRef> {
    let Files::Read(files) = &record.files else {
        return None;
    };
    let held = |title: &TitleRef| {
        record
            .titles
            .iter()
            .any(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
    };
    let placed = |path: &str| files.iter().find(|f| f.path == path).map(|f| &f.placement);
    let videos: Vec<(u64, &Placement)> = match listing {
        Some(info) => crate::vfs::emittable_video_files(info)
            .into_iter()
            .filter_map(|f| Some((f.bytes, placed(&f.path)?)))
            .collect(),
        None => files
            .iter()
            .filter(|f| is_video_file(&f.path))
            .map(|f| (f.bytes, &f.placement))
            .collect(),
    };
    videos
        .into_iter()
        .filter_map(|(bytes, placement)| Some((bytes, placed_title(placement).filter(held)?)))
        .max_by_key(|&(bytes, _)| bytes)
        .map(|(_, title)| title)
}

/// `placement` as the library shows it: a file placed on nothing in a copy whose files on nothing
/// are shown `beside` a title ([`served_beside`]) is a file beside that title.
fn as_served(placement: &Placement, beside: Option<TitleRef>) -> Placement {
    match placement {
        Placement::Nothing { beside: None } => Placement::Nothing { beside },
        placed => placed.clone(),
    }
}

/// The paths of the extras of `record` the tree leaves out since the copy holds their episodes in
/// other files, asked of the tree itself (`vfs::extras_left_out`) over the debrid service's
/// `listing`, or over the record's files with none stored. The tree still shows one placed on
/// nothing that a person placed, by the release's `corrections`, or an admin keeps, by its `keeps`,
/// and every such one while `keeps` could not be read, which is `None` here.
fn left_out(
    record: &TorrentRecord,
    listing: Option<&TorrentInfo>,
    corrections: &[Correction],
    keeps: Option<&HashMap<String, Option<Keep>>>,
) -> HashSet<String> {
    let Some(placed) = record.placed() else {
        return HashSet::new();
    };
    let of_its_files;
    let listing = match listing {
        Some(listing) => listing,
        None => {
            of_its_files = correcting::listing_of_files(&placed.files);
            &of_its_files
        }
    };
    let corrected = by_listed_path(corrections, listing);
    crate::vfs::extras_left_out(listing, &placed, |path| {
        corrected.contains_key(path) || keeps.is_none_or(|kept| kept.contains_key(path))
    })
}

/// Why the tree leaves `file` out, as the end of a sentence, or `None` when it shows it. It leaves
/// out a file whose name gives only episodes TMDB does not list (`FileNumbering::NotInTmdb`, rule
/// 12 of the episode numbering design), and the extras in `left_out` ([`left_out`]).
fn why_not_shown(file: &FileRecord, left_out: &HashSet<String>) -> Option<&'static str> {
    if file.numbering == FileNumbering::NotInTmdb {
        return Some("TMDB lists none of the episodes its name gives");
    }
    (left_out.contains(&file.path)).then_some("this copy holds the episode's own file")
}

/// `file` as the library shows it: as [`as_served`] has it, except a file the tree leaves out
/// ([`why_not_shown`]), which is shown as nothing.
fn served(file: &FileRecord, beside: Option<TitleRef>, left_out: &HashSet<String>) -> Placement {
    match why_not_shown(file, left_out) {
        Some(_) => Placement::Nothing { beside: None },
        None => as_served(&file.placement, beside),
    }
}

/// The line under a file of `copy` that says how the library shows it, "Shown as: S03E09 of Money
/// Heist (2017)", or that it is not shown and why ([`why_not_shown`]).
fn shown_line(
    copy: &Held,
    file: &FileRecord,
    beside: Option<TitleRef>,
    name: &dyn Fn(TitleRef) -> String,
) -> Markup {
    match why_not_shown(file, &copy.left_out) {
        Some(why) => html! { p.shown { "Not shown: " (why) "." } },
        None => html! {
            p.shown { "Shown as: " (what(&as_served(&file.placement, beside), name)) }
        },
    }
}

/// What a copy's page says while the readings of its files, or the decisions to keep one, cannot
/// be read (rule 11 of the unread-files design), in place of any file's languages.
const LANGUAGES_UNREAD: &str = "The languages of this copy's files could not be read.";

/// What a copy's page says of a sound or subtitle track that states no one language: one with no
/// language, one the probe only assumes is English, and one whose tag names no one language (rule
/// 39 and ruling G of the unread-files design).
const NOT_STATED: &str = "not stated";

/// The language of `track` as a copy's page names it: its English name, its code in capitals when
/// the pages know no name for it, or [`NOT_STATED`].
fn track_language(track: &Track) -> String {
    let code = match &track.language {
        Some(code) if !track.assumed => to_iso639_2(code),
        _ => return NOT_STATED.to_string(),
    };
    if code.is_empty() || ["und", "mul", "mis", "zxx"].contains(&code.as_str()) {
        return NOT_STATED.to_string();
    }
    super::releases::language_name(&code).map_or_else(|| code.to_uppercase(), str::to_string)
}

/// What DMM read of a file's languages, as its line on a copy's page says it (rule 39): "Sound:
/// English, Russian. Subtitles: English.", each language once, in the order of the tracks, and a
/// commentary as "English (commentary)"; "No sound." or "No subtitles." for a file without such a
/// track; and that DMM could not read them for a file whose tracks could not be parsed.
fn languages_line(reading: &Reading) -> String {
    if reading.tracks.is_empty() {
        return "DMM could not read its languages.".to_string();
    }
    let said = |kind: TrackKind, label: &str, none: &str| {
        let mut names: Vec<String> = Vec::new();
        for track in reading.tracks.iter().filter(|t| t.kind == kind) {
            let mut name = track_language(track);
            if track.commentary {
                name += " (commentary)";
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            none.to_string()
        } else {
            format!("{label}: {}.", names.join(", "))
        }
    };
    format!(
        "{} {}",
        said(TrackKind::Audio, "Sound", "No sound."),
        said(TrackKind::Subtitle, "Subtitles", "No subtitles.")
    )
}

/// What a copy's page says of a file that is still to be read for its languages.
const NOT_CHECKED_YET: &str = "DMM has not checked its languages yet.";

/// The sentence a copy's page adds under a file of `standing` (rules 39 and 40): what is wrong with
/// a file with the wrong sound or without the wanted subtitles, and, when the upgrade pass would
/// replace it, what DMM does about it; that a file due a read is not checked yet. None for any
/// other, a kept file's included. A file that is `ruled_out` gives way to any allowed release, so
/// nothing more is asked of the one that replaces it.
fn standing_line(
    standing: Standing,
    would_be_replaced: bool,
    ruled_out: bool,
) -> Option<&'static str> {
    Some(match (standing, would_be_replaced) {
        (Standing::WrongSound, true) => {
            "Its sound is not in the language set. DMM replaces it when it finds a better release."
        }
        (Standing::WrongSound, false) => "Its sound is not in the language set.",
        (Standing::Unchecked(Why::Subtitles), true) if ruled_out => {
            "It has no subtitles in the language set. DMM replaces it when it finds a release you \
             allow that has them."
        }
        (Standing::Unchecked(Why::Subtitles), true) => {
            "It has no subtitles in the language set. DMM replaces it when it finds one that has \
             them, with as many points and no worse a source."
        }
        (Standing::Unchecked(Why::Subtitles), false) => "It has no subtitles in the language set.",
        (Standing::Due, _) => NOT_CHECKED_YET,
        _ => return None,
    })
}

/// What DMM read of the languages of a copy's files, and what it makes of them under the settings
/// of the request, as the copy's page says it.
struct FileLanguages {
    judged: Judged,
    /// The files of the copy with their kinds as DMM weighs them (`Judged::as_judged`), by path.
    weighed: HashMap<String, QualitySummary>,
    /// The points an admin set.
    points: Points,
    /// The copy's readings, by path; `None` for a row that does not decode.
    readings: HashMap<String, Option<Reading>>,
    /// The decisions to keep a file of the copy whatever its languages, by path; `None` for a row
    /// that does not decode.
    keeps: HashMap<String, Option<Keep>>,
    /// The titles of the copy whose failing files the upgrade pass would replace.
    replaced: HashSet<(MediaType, u64)>,
}

/// What a copy's page offers under a file for its languages (rules 33 and 37).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Offer {
    Nothing,
    /// "Keep this file anyway": it fails the language check, and the copy is not turned away for
    /// it.
    Keep,
    /// "Stop keeping it": a decision to keep it holds.
    Stop,
}

/// What a copy's page says under a file of a film or episodes for its languages.
struct LanguageLines {
    /// What DMM read of its languages.
    read: Option<String>,
    /// What it counts as, or who keeps it.
    said: Option<String>,
    offer: Offer,
}

impl FileLanguages {
    /// Read what the page says of the languages of `copy`'s files. `None`, logged, when the
    /// readings or the decisions to keep a file cannot be read: the page then says so once, and
    /// nothing of any file (rule 11 of the unread-files design).
    async fn read(ctx: &Ctx, copy: &Held) -> Option<FileLanguages> {
        match Self::read_from(&ctx.app.store, &ctx.config, copy).await {
            Ok(languages) => Some(languages),
            Err(e) => {
                warn!(
                    "A copy's page could not read the languages of {}: {e}",
                    short_hash(&copy.hash)
                );
                None
            }
        }
    }

    /// [`Self::read`] from `store` under `config`. Only the copy's own readings and keeps are read,
    /// and its files are judged with the languages of their titles that any record of
    /// `copy.relatives` has.
    ///
    /// A failing file is promised a replacement only while the upgrade engine is on and the pass
    /// visits its title: not one that is leaving, nor one that only came along, as
    /// [`crate::upgrade::left_alone_for_the_lists`] says, nor any while the lists cannot be read
    /// (ruling AD of the unread-files plan). A set DMM could not split is promised its own, since
    /// its slots are replaced one at a time, and so is a file before setup is finished and in the
    /// day after a language setting changed, since the replacement only waits.
    async fn read_from(
        store: &Store,
        config: &crate::config::Config,
        copy: &Held,
    ) -> Result<FileLanguages, crate::error::AppError> {
        let (readings, keeps) = store.try_languages_of(&copy.hash).await?;
        let judged = Judged::of(
            &copy.relatives,
            &HashMap::from([(copy.hash.clone(), readings.clone())]),
            &HashMap::from([(copy.hash.clone(), keeps.clone())]),
            &config.acquisition.prefs,
        );
        let replaced = if !config.upgrade.enabled() {
            HashSet::new()
        } else {
            match store.list_snapshot().await {
                Ok(lists) => {
                    let (on_a_list, leaving) = crate::keeping::listed_and_leaving(&lists);
                    let left_alone = |key: &(MediaType, u64)| {
                        crate::upgrade::left_alone_for_the_lists(
                            &on_a_list,
                            &leaving,
                            &copy.relatives,
                            key,
                        )
                        .is_some()
                    };
                    let titles = copy.record.title_keys().into_iter();
                    titles.filter(|key| !left_alone(key)).collect()
                }
                Err(e) => {
                    warn!(
                        "A copy's page could not read the lists, so it promises no replacement \
                         for {}: {e}",
                        short_hash(&copy.hash)
                    );
                    HashSet::new()
                }
            }
        };
        let weighed = judged
            .as_judged(&copy.hash, &copy.record)
            .read_files()
            .iter()
            .filter(|file| file.placement.title().is_some())
            .filter_map(|file| {
                let quality = served_quality(file.quality.as_ref(), &file.path)?;
                Some((file.path.clone(), quality))
            })
            .collect();
        Ok(FileLanguages {
            judged,
            weighed,
            points: config.acquisition.prefs.points.clone(),
            readings,
            keeps,
            replaced,
        })
    }

    /// What `file` of the copy `hash` counts as on its page: as it does for its first slot that a
    /// decision to keep it does not hold, else `Kept` (ruling D of the unread-files plan). `None`
    /// for a file placed on no film or episode.
    fn shown_standing(&self, hash: &str, file: &FileRecord) -> Option<Standing> {
        file.placement.title()?;
        let slots = slots_of(&file.placement);
        if slots.is_empty() {
            return None;
        }
        let standing = slots
            .iter()
            .map(|slot| self.judged.standing(hash, &file.path, slot))
            .find(|standing| *standing != Standing::Kept)
            .unwrap_or(Standing::Kept);
        Some(standing)
    }

    /// Whether `file` of the copy `hash` fails the language check as its page shows it: it has the
    /// wrong sound, or no subtitles in the language set (rule 33).
    fn fails(&self, hash: &str, file: &FileRecord) -> bool {
        matches!(
            self.shown_standing(hash, file),
            Some(Standing::WrongSound | Standing::Unchecked(Why::Subtitles))
        )
    }

    /// Whether a decision to keep `file` of the copy `hash` holds for the slot its page shows it
    /// by: every slot of it is kept.
    fn kept(&self, hash: &str, file: &FileRecord) -> bool {
        self.shown_standing(hash, file) == Some(Standing::Kept)
    }

    /// What `file` of the copy `hash` scores (rules 33 and 42 of the points design): "1080p, BluRay,
    /// HEVC, SDR, DD+, 5.1: 1,155 points.", then what of it only its names say, whether its sound is
    /// still to be read, which of several sound tracks counts, and which of the kinds is marked
    /// "Never". None for a file placed on no film or episode, and for one with no quality on record,
    /// which has not been judged by its name yet.
    fn kinds_line(&self, hash: &str, file: &FileRecord) -> Option<String> {
        let quality = self.weighed.get(&file.path)?;
        let (parts, ruled_out) = points::shown_parts(quality, &self.points);
        // The words stand in one sentence, so after the first those that are no name start small.
        let no_names = [
            AKind::Codec(Codec::Another),
            AKind::Sound(Sound::Another),
            AKind::Channels(Channels::Stereo),
            AKind::Channels(Channels::Mono),
        ]
        .map(points::kind_words);
        let from = self.judged.kinds_from(hash, file);
        // Of a file with no sound track the page says "No sound." already, so the line says neither
        // that its sound is still to be read nor that it states none. The last two parts are the
        // sound and the channels.
        let silent = self.has_no_sound(file);
        let mut words = points::part_words(&parts, from.sound_unread);
        if let Some(AKind::Channels(channels)) = parts[5].0 {
            words[5] = super::releases::channels_in_a_line(channels);
        }
        let kinds: Vec<String> = words
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !(silent && *i >= 4 && parts[*i].0.is_none()))
            .map(|(i, words)| {
                let unnamed = [" not stated", " not known", " not read yet"];
                let unnamed = unnamed.iter().any(|end| words.ends_with(end));
                if i > 0 && (unnamed || no_names.contains(&words)) {
                    words.to_lowercase()
                } else {
                    words.to_string()
                }
            })
            .collect();
        let total = super::releases::total(&parts);
        let unit = if total.abs() == 1 { "point" } else { "points" };
        let mut line = format!(
            "{}: {} {unit}.",
            kinds.join(", "),
            super::releases::signed(total, false)
        );
        let by_name = match super::releases::by_name_only(&from, quality.sound) {
            _ if !from.has_the_file() => Some("By its name only.".to_string()),
            (None, in_part) if in_part.is_empty() => None,
            (Some(whole), in_part) if in_part.is_empty() => {
                Some(format!("Its {whole} by its name only."))
            }
            _ => super::releases::from_the_file(&from, quality.sound),
        };
        if let Some(by_name) = by_name {
            line += &format!(" {by_name}");
        }
        if from.names_an_unread_sound() && !silent {
            line += &format!(" {}", super::releases::SOUND_UNREAD);
        }
        let is_dd_plus = matches!(quality.sound, Some(Sound::DdPlus | Sound::DdPlusAtmos));
        if is_dd_plus && self.judged.waits_for_atmos_alone(hash, &file.path) {
            line += " DMM has not read yet whether its DD+ is Atmos.";
        }
        if let Some(track) = self.track_line(hash, file).filter(|_| !from.sound_unread) {
            line += &format!(" {track}");
        }
        if let Some(kind) = ruled_out {
            line += &format!(" You ruled out this kind: {}.", points::kind_words(kind));
        }
        Some(line)
    }

    /// Whether DMM read the tracks of `file` and none of them is a sound track.
    fn has_no_sound(&self, file: &FileRecord) -> bool {
        let reading = self.readings.get(&file.path).and_then(Option::as_ref);
        reading.is_some_and(|reading| {
            let mut tracks = reading.tracks.iter();
            !reading.tracks.is_empty() && !tracks.any(|t| t.kind == TrackKind::Audio)
        })
    }

    /// Which sound track `file` of the copy `hash` counts by (rule 38 of the points design), by its
    /// language: "DMM counts its English sound track.". `None` for a file with fewer than two, a
    /// commentary not counted.
    fn track_line(&self, hash: &str, file: &FileRecord) -> Option<String> {
        let tracks = &self.readings.get(&file.path)?.as_ref()?.tracks;
        let sounds = tracks.iter().filter(|t| t.is_sound());
        let languages: Vec<String> = sounds.map(track_language).collect();
        if languages.len() < 2 {
            return None;
        }
        let counted = track_language(self.judged.track_counted(hash, file)?);
        let alike = languages.iter().filter(|of| **of == counted).count();
        Some(match (counted == NOT_STATED, alike > 1) {
            (true, false) => "DMM counts its sound track that states no language.".to_string(),
            (true, true) => {
                "DMM counts one of its sound tracks that state no language.".to_string()
            }
            (false, false) => format!("DMM counts its {counted} sound track."),
            (false, true) => format!("DMM counts one of its {counted} sound tracks."),
        })
    }

    /// Whether `file` is of a kind marked "Never" and was read for its kinds, so that the upgrade
    /// pass takes any allowed release in its place (`points::improvement`).
    fn rules_out(&self, file: &FileRecord) -> bool {
        self.weighed.get(&file.path).is_some_and(|quality| {
            let (_, ruled_out) = points::shown_parts(quality, &self.points);
            !quality.kinds_due && ruled_out.is_some()
        })
    }

    /// Whether the upgrade pass would replace a failing file placed on `title`.
    fn replaces(&self, title: TitleRef) -> bool {
        self.replaced
            .contains(&(media_type_of(title.kind), title.tmdb_id))
    }

    /// The lines under `file` of the copy `hash`: what DMM read of its languages, the sentence of
    /// what it counts as or of who keeps it (rule 40), and what the page offers for it. None for a
    /// file placed on no film or episode (rule 39). `keepable` when the copy is not turned away
    /// for the file, so that keeping it would change what DMM does.
    fn lines(&self, hash: &str, file: &FileRecord, keepable: bool) -> LanguageLines {
        let (Some(title), Some(standing)) =
            (file.placement.title(), self.shown_standing(hash, file))
        else {
            return LanguageLines {
                read: None,
                said: None,
                offer: Offer::Nothing,
            };
        };
        let reading = self.readings.get(&file.path).and_then(Option::as_ref);
        let read = reading.map(languages_line);
        // A decision to keep the file that does not decode holds nothing (ruling AG of the
        // unread-files plan, as refined): the file is judged as one nobody keeps, so its lines are
        // those of such a file, and the page adds that whether it is kept could not be read. A
        // failing file offers a keep, which writes a decision in place of the damaged one; any other
        // offers the end, which deletes it.
        if matches!(self.keeps.get(&file.path), Some(None)) {
            let line = standing_line(standing, self.replaces(title), self.rules_out(file));
            let said = match line {
                Some(line) => format!("{line} {KEEP_UNREADABLE}"),
                None => KEEP_UNREADABLE.to_string(),
            };
            let offer = if keepable && self.fails(hash, file) {
                Offer::Keep
            } else {
                Offer::Stop
            };
            return LanguageLines {
                read,
                said: Some(said),
                offer,
            };
        }
        if standing == Standing::Kept {
            let Some(Some(keep)) = self.keeps.get(&file.path) else {
                return LanguageLines {
                    read,
                    said: None,
                    offer: Offer::Stop,
                };
            };
            let though = match self.judged.standing_unkept(hash, &file.path) {
                Standing::WrongSound => ", though its sound is not in the language set.",
                Standing::Unchecked(Why::Subtitles) => {
                    ", though it has no subtitles in the language set."
                }
                _ => ".",
            };
            let said = format!(
                "Kept by {} on {}{though}",
                keep.by_name,
                short_date(keep.at)
            );
            return LanguageLines {
                read,
                said: Some(said),
                offer: Offer::Stop,
            };
        }
        let offer = if keepable && self.fails(hash, file) {
            Offer::Keep
        } else {
            Offer::Nothing
        };
        LanguageLines {
            read,
            said: standing_line(standing, self.replaces(title), self.rules_out(file))
                .map(str::to_string),
            offer,
        }
    }
}

/// What a copy's page adds of a file whose decision to keep it does not decode (ruling AG of the
/// unread-files plan, as refined): the decision holds nothing, and the file is judged as one nobody
/// keeps.
const KEEP_UNREADABLE: &str = "Whether this file is kept could not be read.";

/// What a link under a file names it by, after its words, for a screen reader: the episodes it is
/// placed on, as "S01E03", or its name.
fn link_name(file: &FileRecord) -> String {
    match &file.placement {
        Placement::Episodes { episodes, .. } if !episodes.is_empty() => codes(episodes),
        _ => file_name(&file.path).to_string(),
    }
}

/// What one file or several are shown as, after "shown": "as the film Skyfall (2012)", "as 7
/// episodes of Breaking Bad (2008)", "beside Skyfall (2012)", "as or beside Skyfall (2012)" or
/// "as nothing".
fn shown(placements: &[&Placement], name: &dyn Fn(TitleRef) -> String) -> String {
    if let [one] = placements {
        return match one {
            Placement::Nothing {
                beside: Some(title),
            } => format!("beside {}", name(*title)),
            Placement::Nothing { beside: None } => "as nothing".to_string(),
            placed => format!("as {}", what(placed, name)),
        };
    }
    let mut titles: Vec<TitleRef> = Vec::new();
    for title in placements.iter().filter_map(|p| placed_title(p)) {
        if !titles.contains(&title) {
            titles.push(title);
        }
    }
    let all = |f: fn(&Placement) -> bool| placements.iter().all(|p| f(p));
    match titles.as_slice() {
        [] => "as nothing".to_string(),
        [title] if all(|p| matches!(p, Placement::Film { .. })) => {
            format!("as the film {}", name(*title))
        }
        [title] if all(|p| matches!(p, Placement::Episodes { .. })) => {
            format!("as {} of {}", episode_count(placements), name(*title))
        }
        [title] if all(|p| matches!(p, Placement::Nothing { beside: Some(_) })) => {
            format!("beside {}", name(*title))
        }
        _ => format!(
            "as or beside {}",
            in_a_sentence(&titles.iter().map(|t| name(*t)).collect::<Vec<_>>())
        ),
    }
}

/// "1 episode" or "7 episodes": the episodes `placements` name, each once.
fn episode_count(placements: &[&Placement]) -> String {
    let mut episodes: Vec<(u32, u32)> = placements
        .iter()
        .flat_map(|p| match p {
            Placement::Episodes { episodes, .. } => episodes.clone(),
            _ => Vec::new(),
        })
        .collect();
    episodes.sort_unstable();
    episodes.dedup();
    match episodes.len() {
        1 => "1 episode".to_string(),
        n => format!("{n} episodes"),
    }
}

/// What several files become, as a noun phrase; one file's is [`what`].
fn becoming(placements: &[&Placement], name: &dyn Fn(TitleRef) -> String) -> String {
    if let [one] = placements {
        return what(one, name);
    }
    let titles: Vec<TitleRef> = {
        let mut titles = Vec::new();
        for title in placements.iter().filter_map(|p| placed_title(p)) {
            if !titles.contains(&title) {
                titles.push(title);
            }
        }
        titles
    };
    let films = placements
        .iter()
        .any(|p| matches!(p, Placement::Film { .. }));
    let episodes = placements
        .iter()
        .any(|p| matches!(p, Placement::Episodes { .. }));
    let beside = placements
        .iter()
        .any(|p| matches!(p, Placement::Nothing { beside: Some(_) }));
    match titles.as_slice() {
        [title] => {
            let main = if films {
                Some(format!("the film {}", name(*title)))
            } else if episodes {
                Some(format!("{} of {}", episode_count(placements), name(*title)))
            } else {
                None
            };
            match (main, beside) {
                (Some(main), true) => format!("{main} and files beside it"),
                (Some(main), false) => main,
                (None, _) => format!("files beside {}", name(*title)),
            }
        }
        _ => format!(
            "files of {}",
            in_a_sentence(&titles.iter().map(|t| name(*t)).collect::<Vec<_>>())
        ),
    }
}

/// A size as the pages write one: "8 GB", "2.5 GB", "50 MB", "4 KB".
pub(super) fn size_text(bytes: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1_000_000_000, "GB"), (1_000_000, "MB"), (1_000, "KB")];
    for (unit, name) in UNITS {
        if bytes >= unit {
            let tenths = (bytes * 10 + unit / 2) / unit;
            return if tenths.is_multiple_of(10) || tenths >= 1000 {
                format!("{} {name}", (tenths + 5) / 10)
            } else {
                format!("{}.{} {name}", tenths / 10, tenths % 10)
            };
        }
    }
    match bytes {
        1 => "1 byte".to_string(),
        n => format!("{n} bytes"),
    }
}

/// The last part of a path: the file's own name.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

// ── the sentences of a change ────────────────────────────────────────────────

/// What `plan` does, in sentences (rule 37), told to the user whose id is `viewer`: what the files
/// become, which titles come off or go on whose list, whether DMM fetches the old titles again, and
/// whose plays move. They name no file and no release, so a member's screen can draw them too. A
/// title is named as the plan's records hold it, else as `name_of` names it; a user by their name
/// in `users`, in alphabetical order whatever its case. The viewer's list is "your list", as the
/// other pages name it ("your list and Jo's", "your list and on James's and Jo's"), and their play
/// "Your play". A copy's files on nothing are shown beside the title the tree shows them beside,
/// read from its listing in `listings`, keyed by hash in lower case ([`served_beside`]). The extras
/// the tree leaves out are shown as nothing ([`left_out`]); `keeps` holds the files an admin keeps,
/// `None` when they could not be read.
pub(crate) fn sentences_for(
    plan: &Plan,
    users: &HashMap<String, UserRecord>,
    listings: &HashMap<String, TorrentInfo>,
    keeps: Option<&Keeps>,
    name_of: &dyn Fn(&(MediaType, u64)) -> Option<String>,
    viewer: Option<&str>,
) -> Vec<String> {
    let mut names = Names::default();
    names.add(plan.to.iter().chain(&plan.from));
    for copy in &plan.copies {
        names.add(copy.before.titles.iter().chain(&copy.after.titles));
    }
    let name = |title: TitleRef| names.of(title, name_of);
    let key_name = |media_type: &MediaType, id: u64| {
        name(TitleRef {
            kind: MediaKind::from(media_type),
            tmdb_id: id,
        })
    };
    let user = |id: &str| {
        users
            .get(id)
            .map_or_else(|| "someone".to_string(), |u| u.name.clone())
    };
    let mut said = Vec::new();

    // The files each copy moves, together, each as the library shows it before and after: a file
    // on nothing is shown beside the copy's largest placed title, when it has one (rule 11), and a
    // file the tree leaves out is not shown ([`served`]).
    let (mut before, mut after, mut set_aside) = (Vec::new(), Vec::new(), true);
    let none_kept = HashMap::new();
    for copy in &plan.copies {
        if let (Files::Read(was), Files::Read(is)) = (&copy.before.files, &copy.after.files) {
            let hash = copy.hash.to_ascii_lowercase();
            let listing = listings.get(&hash);
            let kept = keeps.map(|keeps| keeps.get(&hash).unwrap_or(&none_kept));
            let (was_beside, is_beside) = (
                served_beside(&copy.before, listing),
                served_beside(&copy.after, listing),
            );
            let (was_left_out, is_left_out) = (
                left_out(&copy.before, listing, &copy.corrections_before, kept),
                left_out(&copy.after, listing, &copy.corrections, kept),
            );
            for (a, b) in was.iter().zip(is) {
                if a.placement != b.placement {
                    before.push(served(a, was_beside, &was_left_out));
                    after.push(served(b, is_beside, &is_left_out));
                    set_aside &= b.placement == Placement::Nothing { beside: None }
                        || why_not_shown(b, &is_left_out).is_some();
                }
            }
        }
    }
    if !before.is_empty() {
        let (before, after): (Vec<&Placement>, Vec<&Placement>) =
            (before.iter().collect(), after.iter().collect());
        let n = before.len();
        let subject = match n {
            1 => format!("The file shown {}", shown(&before, &name)),
            n => format!("The {n} files shown {}", shown(&before, &name)),
        };
        // A file set to nothing that the library still shows beside a title stays there.
        let beside: Vec<Option<TitleRef>> = after.iter().map(|p| placed_title(p)).collect();
        let never_again = match n {
            1 => "DMM will not read it as a film or an episode again",
            _ => "DMM will not read them as films or episodes again",
        };
        // An undo shortens the row of the copy it acts on. One that puts a file back on nothing,
        // or where the library already shows it, takes away a pin, so it says that (rule 13).
        let undo = plan
            .copies
            .iter()
            .any(|copy| copy.corrections.len() < copy.corrections_before.len());
        said.push(if undo && (set_aside || before == after) {
            match n {
                1 => format!("{subject} goes back to what DMM read it as."),
                _ => format!("{subject} go back to what DMM read them as."),
            }
        } else if !set_aside {
            match n {
                1 => format!("{subject} becomes {}.", becoming(&after, &name)),
                _ => format!("{subject} become {}.", becoming(&after, &name)),
            }
        } else if beside.iter().all(Option::is_none) {
            match n {
                1 => format!("{subject} is no longer shown as a film or an episode."),
                _ => format!("{subject} are no longer shown as a film or an episode."),
            }
        } else if before == after && beside.iter().all(|t| *t == beside[0]) {
            match n {
                1 => format!("{subject} stays beside it, and {never_again}."),
                _ => format!("{subject} stay beside it, and {never_again}."),
            }
        } else {
            match n {
                1 => format!(
                    "{subject} becomes {}, and {never_again}.",
                    becoming(&after, &name)
                ),
                _ => format!(
                    "{subject} become {}, and {never_again}.",
                    becoming(&after, &name)
                ),
            }
        });
    }

    // The lists, title by title: the entries that come off, then those that go on.
    let mut lists: BTreeMap<(bool, String), Vec<String>> = BTreeMap::new();
    for change in &plan.lists {
        let (on, user_id, media_type, id) = match change {
            ListChange::Add(e) => (true, &e.user_id, &e.media_type, e.tmdb_id),
            ListChange::Remove {
                user_id,
                media_type,
                tmdb_id,
                ..
            }
            | ListChange::RemoveFinished {
                user_id,
                media_type,
                tmdb_id,
                ..
            }
            | ListChange::Drop {
                user_id,
                media_type,
                tmdb_id,
                ..
            } => (false, user_id, media_type, *tmdb_id),
            ListChange::SetKeep { .. } => continue,
        };
        lists
            .entry((on, key_name(media_type, id)))
            .or_default()
            .push(user_id.clone());
    }
    for ((on, title), ids) in lists {
        let (goes, on_or_off) = if on {
            ("goes on", "on")
        } else {
            ("comes off", "off")
        };
        let yours = viewer.is_some_and(|v| ids.iter().any(|id| id == v));
        let mut whose: Vec<String> = ids
            .iter()
            .filter(|id| !yours || Some(id.as_str()) != viewer)
            .map(|id| user(id))
            .collect();
        // The others' names in order, as the other pages give them.
        whose.sort_by_key(|name| name.to_lowercase());
        let lists = match (yours, whose.len()) {
            (true, 0) => "your list".to_string(),
            (true, 1) => format!("your list and {}", possessives(&whose)),
            (true, _) => format!("your list and {on_or_off} {}", possessives(&whose)),
            (false, 1) => format!("{} list", possessives(&whose)),
            (false, _) => format!("{} lists", possessives(&whose)),
        };
        said.push(format!("{title} {goes} {lists}."));
    }

    // What DMM fetches again (rule 22).
    if plan.refetch.is_empty() {
        let from: Vec<String> = plan.from.iter().map(named).collect();
        if !from.is_empty() {
            said.push(format!(
                "DMM does not fetch {} again.",
                in_a_sentence(&from)
            ));
        }
    } else {
        for title in &plan.refetch {
            said.push(format!(
                "DMM fetches {} again, since a list still holds it.",
                name(*title)
            ));
        }
    }

    // The plays that move, by user, in alphabetical order, and by the two titles: the user's name
    // lowercased, then as written, whether it is the viewer, and the two titles' names.
    type Whose = (String, String, bool, String, String);
    let mut plays: BTreeMap<Whose, (usize, bool)> = BTreeMap::new();
    for moved in &plan.plays {
        let same = moved.from.0 == moved.to.0 && moved.from.1 == moved.to.1;
        let entry = plays
            .entry((
                user(&moved.user_id).to_lowercase(),
                user(&moved.user_id),
                viewer == Some(moved.user_id.as_str()),
                key_name(&moved.from.0, moved.from.1),
                key_name(&moved.to.0, moved.to.1),
            ))
            .or_insert((0, same));
        entry.0 += 1;
    }
    if plays.is_empty() {
        said.push("No plays move.".to_string());
    }
    for ((_, name, yours, from, to), (count, same)) in plays {
        let who = if yours {
            "Your".to_string()
        } else {
            format!("{name}'s")
        };
        let to = if same {
            if count == 1 {
                "another episode of it".to_string()
            } else {
                "other episodes of it".to_string()
            }
        } else {
            to
        };
        said.push(match count {
            1 => format!("{who} play of {from} moves to {to}."),
            n => format!("{who} plays of {n} episodes of {from} move to {to}."),
        });
    }
    said
}

// ── the copy's page ──────────────────────────────────────────────────────────

/// One file the debrid service lists for a copy, with the record's file it is, when DMM keeps one
/// for it, and that file's correction.
struct Row<'a> {
    path: &'a str,
    bytes: u64,
    /// Whether the debrid service keeps the file's data: a file it does not (one not selected) is
    /// listed with no control and left out of the heading's count and size (rulings 20 and 22).
    kept: bool,
    /// The record's file and its index among the record's files; none for a file not kept.
    file: Option<(usize, &'a FileRecord)>,
    correction: Option<&'a Correction>,
}

/// The files of `copy` as its page lists them: every file of the debrid service's listing, those
/// it keeps no data for included (ruling 20), each paired with the record's file it is as a
/// listing's files are (`torrents::pair_with_listing`), or, with no listing stored, the record's
/// files. The corrections are paired with every file at once (ruling 4).
fn rows<'a>(copy: &'a Held, corrections: &'a [Correction]) -> Vec<Row<'a>> {
    let files: &[FileRecord] = match &copy.record.files {
        Files::Read(files) => files,
        Files::Unread { .. } => &[],
    };
    let Some(info) = &copy.listing else {
        let corrected = by_listed_path(corrections, &correcting::listing_of_files(files));
        return files
            .iter()
            .enumerate()
            .map(|(i, f)| Row {
                path: &f.path,
                bytes: f.bytes,
                kept: true,
                file: Some((i, f)),
                correction: corrected.get(&f.path).copied(),
            })
            .collect();
    };
    let recorded: Vec<(&str, u64)> = files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
    let mut paired: HashMap<usize, usize> = HashMap::new();
    for (i, at) in crate::torrents::pair_with_listing(info, &recorded)
        .into_iter()
        .enumerate()
    {
        if let Some(at) = at {
            paired.insert(at, i);
        }
    }
    let corrected = by_listed_path(corrections, info);
    info.files
        .iter()
        .enumerate()
        .map(|(at, listed)| {
            let kept = listed.selected == 1;
            Row {
                path: &listed.path,
                bytes: listed.bytes,
                kept,
                file: paired.get(&at).filter(|_| kept).map(|&i| (i, &files[i])),
                correction: corrected.get(&listed.path).copied(),
            }
        })
        .collect()
}

/// Why no change can be made to `copy` now (rule 18, ruling 9), or its corrections.
async fn changeable(store: &Store, copy: &Held) -> Result<Vec<Correction>, Refused> {
    correcting::files_to_correct(&copy.record)?;
    store.corrections_of(copy.hash.clone()).await.map_err(|e| {
        warn!(
            "A copy's page could not read the corrections of {}: {e}",
            short_hash(&copy.hash)
        );
        Refused::Unreadable
    })
}

/// The sentence a refusal is drawn with. `Unreadable` is said of a copy whose corrections cannot
/// be read and of a store read that fails alike (ruling 9).
pub(super) fn refusal(refused: Refused) -> &'static str {
    match refused {
        Refused::NoSuchCopy => "DMM cannot change that part of this copy, so nothing was changed.",
        Refused::StillChecking => {
            "DMM is still checking this copy. It can be changed once the check is done."
        }
        Refused::NotReadYet => "DMM has not read this copy's files yet.",
        Refused::NotAllowed => "Only an admin can change what a copy is.",
        Refused::NoSuchEpisode => {
            "TMDB lists no such season or episode of that show, so nothing was changed."
        }
        Refused::TmdbUnavailable => {
            "TMDB gave no answer, so nothing was changed. Try again in a minute."
        }
        Refused::NothingToChange => "DMM shows it as that already, so nothing was changed.",
        Refused::Changed => {
            "The library changed while this page was open, so nothing was changed. Look at it again."
        }
        Refused::Unreadable => {
            "Something DMM needs to read for this copy could not be read, so nothing was changed."
        }
        Refused::Unsaved => "The change could not be saved, so nothing was changed. Try again.",
    }
}

/// The sentence a refusal is drawn with where no change was sent: a page or a screen loaded.
/// Nothing was tried, so none says that nothing was changed.
pub(super) fn refusal_unsent(refused: Refused) -> &'static str {
    match refused {
        Refused::NoSuchCopy => "DMM cannot change that part of this copy.",
        Refused::NoSuchEpisode => "TMDB lists no such season or episode of that show.",
        Refused::TmdbUnavailable => "TMDB gave no answer. Try again in a minute.",
        Refused::NothingToChange => "DMM shows it as that already, so there is nothing to change.",
        Refused::Unreadable => {
            "Something DMM needs to read for this copy could not be read, so it cannot be changed now."
        }
        Refused::Unsaved => "DMM could not prepare this change. Try again.",
        other => refusal(other),
    }
}

/// The status a screen drawn with a refusal answers with.
pub(super) fn refusal_status(refused: Refused) -> StatusCode {
    match refused {
        Refused::NoSuchCopy => StatusCode::NOT_FOUND,
        Refused::NotAllowed => StatusCode::FORBIDDEN,
        Refused::NoSuchEpisode => StatusCode::UNPROCESSABLE_ENTITY,
        Refused::TmdbUnavailable | Refused::Unreadable => StatusCode::SERVICE_UNAVAILABLE,
        Refused::Unsaved => StatusCode::INTERNAL_SERVER_ERROR,
        Refused::StillChecking
        | Refused::NotReadYet
        | Refused::NothingToChange
        | Refused::Changed => StatusCode::CONFLICT,
    }
}

/// The name the debrid service gives the copy, or, with no listing stored, its largest file's.
fn release_name(copy: &Held) -> String {
    if let Some(name) = copy
        .listing
        .as_ref()
        .map(|info| info.filename.trim())
        .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    match &copy.record.files {
        Files::Read(files) => files
            .iter()
            .max_by_key(|f| f.bytes)
            .map_or("A copy", |f| file_name(&f.path))
            .to_string(),
        Files::Unread { .. } => "A copy".to_string(),
    }
}

/// How the copy came to the library: added at the debrid service, or fetched by DMM for a title.
fn arrival(record: &TorrentRecord, names: &Names) -> String {
    match record.origin {
        Origin::AddedDirectly => "Added at the debrid service.".to_string(),
        Origin::Fetched => match record.fetched_for {
            Some(f) => format!(
                "DMM fetched it for {}.",
                names.of(
                    TitleRef {
                        kind: f.kind,
                        tmdb_id: f.tmdb_id
                    },
                    &|_| None
                )
            ),
            None => "DMM fetched it.".to_string(),
        },
    }
}

/// What a page says under its heading after a change made from it, from the address's `did` and
/// `file`, drawn only while the store agrees: a change, while the file has a correction, and the
/// removal of one, while it has none.
fn change_notice(
    form: &Form,
    rows: &[Row<'_>],
    beside: Option<TitleRef>,
    left_out: &HashSet<String>,
    name: &dyn Fn(TitleRef) -> String,
) -> Option<Notice> {
    if let Some(files) = form.get("files") {
        if form.get("did")? == "undone" {
            return undone_notice(files, rows);
        }
        let (media_type, tmdb_id) = title_of_value(form.get("title")?)?;
        let title = TitleRef {
            kind: MediaKind::from(&media_type),
            tmdb_id,
        };
        return title_notice(form.get("did")?, title, files, rows, beside, name);
    }
    let index: usize = form.get("file")?.parse().ok()?;
    let row = rows
        .iter()
        .find(|r| r.file.is_some_and(|(i, _)| i == index))?;
    let (_, file) = row.file?;
    let what = what(&as_served(&file.placement, beside), name);
    match form.get("did")? {
        "changed" if row.correction.is_some() => {
            Some(Notice::worked(match (&file.placement, beside) {
                (Placement::Nothing { beside: None }, Some(title)) => format!(
                    "Changed: DMM will not read {} as a film or an episode again, and shows it \
                     beside {}.",
                    file_name(&file.path),
                    name(title)
                ),
                _ => format!("Changed: {} is now {what}.", file_name(&file.path)),
            }))
        }
        "undone" if row.correction.is_none() => {
            let file_name = file_name(&file.path);
            Some(Notice::worked(match why_not_shown(file, left_out) {
                Some(why) => format!(
                    "Correction removed: {file_name} goes back to not being shown, since {why}."
                ),
                None => format!("Correction removed: {file_name} is {what} again."),
            }))
        }
        _ => None,
    }
}

/// The notice after the removal of a correction that put back several files, from the address's
/// `files`, the indexes of the files it moved: drawn only while none of them has a correction.
fn undone_notice(files: &str, rows: &[Row<'_>]) -> Option<Notice> {
    let mut indexes: Vec<usize> = files
        .split(',')
        .map(|i| i.parse().ok())
        .collect::<Option<_>>()?;
    indexes.sort_unstable();
    indexes.dedup();
    if indexes.len() < 2 {
        return None;
    }
    for index in &indexes {
        let row = rows
            .iter()
            .find(|r| r.file.is_some_and(|(i, _)| i == *index))?;
        if row.correction.is_some() {
            return None;
        }
    }
    Some(Notice::worked(format!(
        "Correction removed: the {} files it covered are as DMM read them again.",
        indexes.len()
    )))
}

/// The notice after a change of a whole title, from the address's `title`, the title the admin
/// changed, and `files`, the indexes of the files the change moved: what they are now, drawn only
/// while each still has a correction.
fn title_notice(
    did: &str,
    title: TitleRef,
    files: &str,
    rows: &[Row<'_>],
    beside: Option<TitleRef>,
    name: &dyn Fn(TitleRef) -> String,
) -> Option<Notice> {
    if did != "changed" {
        return None;
    }
    let mut indexes: Vec<usize> = files
        .split(',')
        .map(|i| i.parse().ok())
        .collect::<Option<_>>()?;
    indexes.sort_unstable();
    indexes.dedup();
    let (mut now, mut not_shown) = (Vec::new(), 0);
    for index in indexes {
        let row = rows
            .iter()
            .find(|r| r.file.is_some_and(|(i, _)| i == index))?;
        row.correction?;
        let file = row.file?.1;
        // A file whose name gives only episodes TMDB does not list is left out of the tree (rule
        // 12 of the episode numbering design), so it is said apart, as not shown.
        match file.numbering {
            FileNumbering::NotInTmdb => not_shown += 1,
            _ => now.push(&file.placement),
        }
    }
    let why = "since TMDB lists none of the episodes";
    let subject = match (now.len(), not_shown) {
        (0, 0) => return None,
        (0, 1) => {
            return Some(Notice::worked(format!(
                "Changed: the file of {} is not shown, {why} its name gives.",
                name(title)
            )))
        }
        (0, n) => {
            return Some(Notice::worked(format!(
                "Changed: the {n} files of {} are not shown, {why} their names give.",
                name(title)
            )))
        }
        (1, _) => format!("the file of {}", name(title)),
        (n, _) => format!("the {n} files of {}", name(title)),
    };
    let others = match not_shown {
        0 => String::new(),
        1 => format!(" The other file is not shown, {why} its name gives."),
        n => format!(" The other {n} files are not shown, {why} their names give."),
    };
    let set_aside = now
        .iter()
        .all(|p| matches!(p, Placement::Nothing { beside: None }));
    let served: Vec<Placement> = now.iter().map(|p| as_served(p, beside)).collect();
    let now: Vec<&Placement> = served.iter().collect();
    let changed = match (now.len(), set_aside, beside) {
        (1, true, Some(shown_with)) => format!(
            "Changed: DMM will not read {subject} as a film or an episode again, and shows it \
             beside {}.",
            name(shown_with)
        ),
        (_, true, Some(shown_with)) => format!(
            "Changed: DMM will not read {subject} as films or episodes again, and shows them \
             beside {}.",
            name(shown_with)
        ),
        (1, true, None) => {
            format!("Changed: {subject} is no longer shown as a film or an episode.")
        }
        (_, true, None) => {
            format!("Changed: {subject} are no longer shown as a film or an episode.")
        }
        (1, false, _) => format!("Changed: {subject} is now {}.", becoming(&now, name)),
        (_, false, _) => format!("Changed: {subject} are now {}.", becoming(&now, name)),
    };
    Some(Notice::worked(format!("{changed}{others}")))
}

/// The copy's page (rules 32 and 33): its name at the debrid service, how it arrived, how many
/// files it has and their size, then each title it holds and each file, with its size and what
/// DMM shows it as. While no change can be made, the page says why and offers none.
async fn copy_page(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    copy_page_with(ctx, copy, form, None).await
}

/// [`copy_page`], answering with `answer`'s status and notice in place of the one the address
/// asks for when it is given: a post that changed nothing says so on the copy's page.
async fn copy_page_with(
    ctx: &Ctx,
    copy: &Held,
    form: &Form,
    answer: Option<(StatusCode, Notice)>,
) -> Response<Body> {
    let state = changeable(&ctx.app.store, copy).await;
    let none = Vec::new();
    let corrections = state.as_ref().unwrap_or(&none);
    let rows = rows(copy, corrections);
    let mut names = Names::default();
    names.add(&copy.record.titles);
    for c in corrections {
        names.add(c.title.iter().chain(&c.was_title));
    }
    // The title a whole title's change named, as the address carries it, by its stored name when
    // the records and corrections no longer hold it.
    let changed = form.get("title").and_then(title_of_value);
    let changed_name = match &changed {
        Some((media_type, id)) => ctx
            .app
            .store
            .get_title(media_type.clone(), *id)
            .await
            .and_then(|r| record_name(&r)),
        None => None,
    };
    let name_of = |key: &(MediaType, u64)| {
        if changed.as_ref() == Some(key) {
            changed_name.clone()
        } else {
            None
        }
    };
    let name = |title: TitleRef| names.of(title, &name_of);
    let can_change = state.is_ok();
    let base = format!("{}/change", copy_path(&copy.hash));
    let undo = format!("{}/undo", copy_path(&copy.hash));
    // The heading counts the files the debrid service keeps (ruling 22).
    let kept: Vec<&Row<'_>> = rows.iter().filter(|r| r.kept).collect();
    let total: u64 = kept.iter().map(|r| r.bytes).sum();
    let count = match kept.len() {
        1 => format!("1 file, {}.", size_text(total)),
        n => format!("{n} files, {}.", size_text(total)),
    };
    let beside = served_beside(&copy.record, copy.listing.as_ref());
    let notice = change_notice(form, &rows, beside, &copy.left_out, &name);
    // The titles a change of a whole title can name: those a video file is shown as or beside.
    let files: &[FileRecord] = match &copy.record.files {
        Files::Read(files) => files,
        Files::Unread { .. } => &[],
    };
    let titles: Vec<(&HeldTitle, bool)> = copy
        .record
        .titles
        .iter()
        .map(|t| {
            let shown = files.iter().any(|f| {
                is_video_file(&f.path)
                    && placed_title(&f.placement)
                        == Some(TitleRef {
                            kind: t.kind,
                            tmdb_id: t.tmdb_id,
                        })
            });
            (t, shown)
        })
        .collect();
    let release = release_name(copy);
    let marks = Marks::read(&ctx.app.store, &copy.hash).await;
    let languages = FileLanguages::read(ctx, copy).await;
    let (status, notice) = match answer {
        Some((status, notice)) => (status, Some(notice)),
        None => (StatusCode::OK, notice),
    };
    let (notice, onward) = match notice {
        Some(notice) => (Some(notice), None),
        None => match bad_notice(ctx, copy, form, &marks).await {
            Some((notice, onward)) => (Some(notice), onward),
            None => (
                languages.as_ref().and_then(|l| keep_notice(copy, form, l)),
                None,
            ),
        },
    };
    let bad = format!("{}/bad", copy_path(&copy.hash));
    let keep = format!("{}/keep", copy_path(&copy.hash));
    let unkeep = format!("{}/unkeep", copy_path(&copy.hash));
    let whole_mark = marks.whole();
    // "Keep this copy anyway" is offered while two of its files or more may be kept.
    // A copy the debrid service no longer lists is kept by nothing (ruling AI), so it offers no
    // keep.
    let listed = copy.listing.is_some();
    let keep_the_copy = languages
        .as_ref()
        .is_some_and(|l| keepable_files(copy, l, &marks).len() >= 2);
    // Only a film or episode file DMM reads would have said anything of its languages.
    let languages_unread = languages.is_none()
        && files.iter().any(|f| {
            f.placement.title().is_some()
                && crate::release::Container::from_name(&f.path).is_verifiable()
        });
    page(
        status,
        layout(
            &release,
            Some(&ctx.user),
            Nav::None,
            html! {
                article.copy-page {
                    h1 { (release) }
                    @if let Some(notice) = &notice {
                        (notice)
                    }
                    @if let Some((href, words)) = &onward {
                        p.alone { a href=(href) { (words) } }
                    }
                    p.facts { (arrival(&copy.record, &names)) " " (count) }
                    @if let Err(refused) = state {
                        p.problem { (refusal_unsent(refused)) }
                    }
                    @if marks.rows.is_none() {
                        p.problem { "Whether this copy is marked as bad could not be read." }
                    } @else if marks.unreadable {
                        p.marked { "DMM never fetches this release again: why could not be read." }
                    } @else if let Some(row) = whole_mark {
                        p.marked { (marks.line(row)) }
                    } @else {
                        div.actions { a href=(bad) { "Mark as bad" } }
                    }
                    @if !titles.is_empty() {
                        section.box.held {
                            h2 { "What it holds" }
                            ul {
                                @for (title, shown) in &titles {
                                    li {
                                        p.line {
                                            (named(title)) ", "
                                            @if title.kind == MediaKind::Movie { "a film" } @else { "a show" }
                                        }
                                        @if title.kind == MediaKind::Series && copy.record.lost_its_episodes(title.tmdb_id) {
                                            p.lost { (LOST_ITS_EPISODES) }
                                        }
                                        @if can_change && *shown {
                                            @let value = title_value(&media_type_of(title.kind), title.tmdb_id);
                                            div.actions {
                                                a href=(format!("{base}?title={value}")) { "Change" }
                                                a href=(format!("{base}?title={value}&to=none")) { "Not a film or an episode" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    section.box.files {
                        h2 { "Files" }
                        @if languages_unread {
                            p.problem { (LANGUAGES_UNREAD) }
                        }
                        @if keep_the_copy {
                            div.actions { a href=(keep) { "Keep this copy anyway" } }
                        }
                        ul {
                            @for row in &rows {
                                li {
                                    p.file {
                                        span.name { (row.path) }
                                        " "
                                        span.size { (size_text(row.bytes)) }
                                    }
                                    @if let Some((index, file)) = row.file {
                                        (shown_line(copy, file, beside, &name))
                                        @let lines = languages.as_ref().map(|l| l.lines(&copy.hash, file, listed && marks.keepable(file)));
                                        @if let Some(lines) = &lines {
                                            @if let Some(read) = &lines.read {
                                                p.languages { (read) }
                                            }
                                            @if let Some(kinds) = languages.as_ref().and_then(|l| l.kinds_line(&copy.hash, file)) {
                                                p.kinds { (kinds) }
                                            }
                                            @if let Some(said) = &lines.said {
                                                p.languages { (said) }
                                            }
                                            @match lines.offer {
                                                Offer::Keep => div.actions { a href=(format!("{keep}?file={index}")) aria-label=(format!("Keep this file anyway: {}", link_name(file))) { "Keep this file anyway" } },
                                                Offer::Stop => div.actions { a href=(format!("{unkeep}?file={index}")) aria-label=(format!("Stop keeping it: {}", link_name(file))) { "Stop keeping it" } },
                                                Offer::Nothing => {},
                                            }
                                        }
                                        @if let Some(c) = row.correction {
                                            p.corrected {
                                                "Corrected by " (c.by_name) " on " (short_date(c.at)) ". "
                                                "Before: " (what(&c.was, &name)) "."
                                            }
                                        }
                                        @let episodes = episode_marks(&marks, file);
                                        @for row in episodes.iter().filter_map(|(_, row)| *row) {
                                            p.marked { (marks.line(row)) }
                                        }
                                        // An episode file offers its own mark while one of its
                                        // episodes is not turned away yet, and the copy is not.
                                        @let markable = marks.markable() && is_video_file(&file.path)
                                            && episodes.iter().any(|(_, row)| row.is_none());
                                        @if (can_change && is_video_file(&file.path)) || markable {
                                            div.actions {
                                                @if can_change && is_video_file(&file.path) {
                                                    a href=(format!("{base}?file={index}")) { "Change" }
                                                    // A file shown as nothing already has nothing
                                                    // to become.
                                                    @if file.placement != (Placement::Nothing { beside: None }) {
                                                        a href=(format!("{base}?file={index}&to=none")) { "Not a film or an episode" }
                                                    }
                                                    @if row.correction.is_some() {
                                                        a href=(format!("{undo}?file={index}")) { "Remove this correction" }
                                                    }
                                                }
                                                @if markable {
                                                    a href=(format!("{bad}?file={index}")) aria-label=(format!("Mark this episode as bad: {}", link_name(file))) { "Mark this episode as bad" }
                                                }
                                            }
                                        }
                                    } @else if !row.kept {
                                        p.shown { "The debrid service keeps no data for this file." }
                                    } @else if files.is_empty() {
                                    } @else {
                                        p.shown { "DMM does not show this file." }
                                    }
                                }
                            }
                        }
                    }
                }
            },
        ),
    )
}

// ── mark as bad ──────────────────────────────────────────────────────────────

/// The marks as bad of one copy, as its page reads them (rules 22, 26 and 31).
struct Marks {
    /// The copy's rows in `turned_away`; `None` when the table could not be read.
    rows: Option<Vec<TurnedAwayRow>>,
    /// Whether a row of the copy does not decode, which turns it away for everything.
    unreadable: bool,
    /// The `selection` slots the copy fills.
    filled: HashSet<String>,
    /// The fetch misses, by slot.
    misses: HashMap<String, FetchMiss>,
}

impl Marks {
    /// The marks of the copy `hash`. A read of the slots that fails is logged and reads as none
    /// filled, so no mark says that nothing else was found.
    async fn read(store: &Store, hash: &str) -> Marks {
        let (rows, unreadable) = match store.try_turned_away().await {
            Ok(turned) => (
                Some(turned.of(hash).to_vec()),
                turned.unreadable.contains(hash),
            ),
            Err(e) => {
                warn!(
                    "A copy's page could not read the turned-away releases for {}: {e}",
                    short_hash(hash)
                );
                (None, false)
            }
        };
        let filled = match store.try_all_selection().await {
            Ok(selection) => selection
                .into_iter()
                .filter(|(_, entry)| entry.hash.eq_ignore_ascii_case(hash))
                .map(|(slot, _)| slot)
                .collect(),
            Err(e) => {
                warn!(
                    "A copy's page could not read the slots of {}: {e}",
                    short_hash(hash)
                );
                HashSet::new()
            }
        };
        Marks {
            rows,
            unreadable,
            filled,
            misses: store.all_fetch_misses().await,
        }
    }

    /// Whether the copy may be marked as bad, whole or a file of it: its marks were read and it is
    /// not turned away for everything.
    fn markable(&self) -> bool {
        self.rows.is_some() && !self.unreadable && self.whole().is_none()
    }

    /// Whether an admin may keep `file` whatever its languages (rule 33): the marks were read, and
    /// the copy is turned away neither for everything nor for every episode the file is placed on.
    /// A mark as bad ends a decision to keep the file, so a file marked is offered none.
    fn keepable(&self, file: &FileRecord) -> bool {
        self.markable()
            && match &file.placement {
                Placement::Episodes { .. } => episode_marks(self, file)
                    .iter()
                    .any(|(_, row)| row.is_none()),
                _ => true,
            }
    }

    /// The row that turns the copy away for everything.
    fn whole(&self) -> Option<&TurnedAwayRow> {
        self.rows
            .as_deref()?
            .iter()
            .find(|row| row.scope == Scope::Everything)
    }

    /// The row that turns the copy away for the episode `(season, episode)` of the show `show`.
    fn of_episode(&self, show: u64, (season, episode): (u32, u32)) -> Option<&TurnedAwayRow> {
        let scope = Scope::Episode {
            show,
            season,
            episode,
        };
        self.rows.as_deref()?.iter().find(|row| row.scope == scope)
    }

    /// Whether a search for a slot the copy still fills, and that `row` turns it away from, missed
    /// at or after the mark (decision 13): nothing else was found.
    fn nothing_else_found(&self, row: &TurnedAwayRow) -> bool {
        let missed_since = |slot: &String| {
            self.misses
                .get(slot)
                .is_some_and(|miss| !miss.no_imdb_id && miss.last_at >= row.at)
        };
        match row.scope {
            Scope::Everything => self.filled.iter().any(missed_since),
            Scope::Episode {
                show,
                season,
                episode,
            } => {
                let slot = episode_slot(show, season, episode);
                self.filled.contains(&slot) && missed_since(&slot)
            }
        }
    }

    /// The line of `row`: who marked what as bad, when and why, and that nothing else was found
    /// when that is so. "Marked as bad by Ada on 3 Dec: Poor sound.", or for an episode "S02E03
    /// marked as bad by Ada on 3 Dec: Wrong language.". A release turned away with "Never fetch
    /// this" was not marked as bad, and reads as the title page's mark words it: "Never fetched
    /// since 3 Dec, by Ada.", or "S02E03 never fetched since 3 Dec, by Ada.".
    fn line(&self, row: &TurnedAwayRow) -> String {
        let episode = match row.scope {
            Scope::Everything => None,
            Scope::Episode {
                season, episode, ..
            } => Some(code((season, episode))),
        };
        let mut line = if row.reason == Reason::TurnedAway {
            let what = match episode {
                None => "Never fetched".to_string(),
                Some(code) => format!("{code} never fetched"),
            };
            format!("{what} since {}, by {}.", short_date(row.at), row.by_name)
        } else {
            let what = match episode {
                None => "Marked as bad".to_string(),
                Some(code) => format!("{code} marked as bad"),
            };
            format!(
                "{what} by {} on {}: {}.",
                row.by_name,
                short_date(row.at),
                row.reason.words()
            )
        };
        if self.nothing_else_found(row) {
            line.push(' ');
            line.push_str(NOTHING_ELSE_FOUND);
        }
        line
    }
}

/// Each episode `file` is placed on, with the row that turns the copy away for it; none for a file
/// placed on no episode.
fn episode_marks<'a>(
    marks: &'a Marks,
    file: &FileRecord,
) -> Vec<((u32, u32), Option<&'a TurnedAwayRow>)> {
    match &file.placement {
        Placement::Episodes { tmdb_id, episodes } => episodes
            .iter()
            .map(|&episode| (episode, marks.of_episode(*tmdb_id, episode)))
            .collect(),
        _ => Vec::new(),
    }
}

/// What a mark as bad is of: the whole copy, or the file at `index` among the record's files, a
/// video file placed on `episodes` of the show `show`.
enum Marked {
    Whole,
    Episodes {
        index: usize,
        show: u64,
        episodes: Vec<(u32, u32)>,
    },
}

impl Marked {
    /// What the address or the form names: with no `file`, the whole copy; with one, the copy's
    /// video file at that index when it is placed on episodes. `None` for any other `file`.
    fn of(copy: &Held, form: &Form) -> Option<Marked> {
        let Some(index) = form.get("file") else {
            return Some(Marked::Whole);
        };
        let index: usize = index.parse().ok()?;
        let Files::Read(files) = &copy.record.files else {
            return None;
        };
        let file = files.get(index).filter(|f| is_video_file(&f.path))?;
        match &file.placement {
            Placement::Episodes { tmdb_id, episodes } => Some(Marked::Episodes {
                index,
                show: *tmdb_id,
                episodes: episodes.clone(),
            }),
            _ => None,
        }
    }

    /// The titles a mark of this leaves without the copy: every title the copy holds, or the show.
    fn titles(&self, copy: &Held) -> Vec<(MediaType, u64)> {
        match self {
            Marked::Whole => copy.record.title_keys(),
            Marked::Episodes { show, .. } => vec![(MediaType::Show, *show)],
        }
    }

    /// The address of the copy's page after this was marked.
    fn back(&self, copy: &Held) -> String {
        match self {
            Marked::Whole => format!("{}?did={DID_BAD}", copy_path(&copy.hash)),
            Marked::Episodes { index, .. } => {
                format!("{}?did={DID_BAD}&file={index}", copy_path(&copy.hash))
            }
        }
    }
}

/// What DMM does once `marked` is marked as bad (rules 24, 32 and 34): nothing before setup is
/// finished, nothing when DMM fetches for none of the titles the mark leaves without the copy, and
/// otherwise a replacement. `None` when the lists or the records could not be read, and the page
/// then says nothing of it.
async fn next_after_mark(ctx: &Ctx, copy: &Held, marked: &Marked) -> Option<&'static str> {
    let episodes = match marked {
        Marked::Whole => None,
        Marked::Episodes { show, episodes, .. } => Some((*show, episodes.as_slice())),
    };
    next_after_turning_away(ctx, &copy.hash, &marked.titles(copy), episodes).await
}

/// What DMM does once the release `hash` the library holds is turned away for everything, for
/// the titles `titles` it holds: the words [`next_after_mark`] gives a mark of the whole copy, so a
/// title's page says what the copy's page says (minor 6 of the releases plan's pages review).
pub(super) async fn next_after_never(
    ctx: &Ctx,
    hash: &str,
    titles: &[(MediaType, u64)],
) -> Option<&'static str> {
    next_after_turning_away(ctx, hash, titles, None).await
}

/// What DMM does once the release `hash` is turned away from `titles`, or from `episodes` of a
/// show when they are given ([`next_after_mark`]).
async fn next_after_turning_away(
    ctx: &Ctx,
    hash: &str,
    titles: &[(MediaType, u64)],
    episodes: Option<(u64, &[(u32, u32)])>,
) -> Option<&'static str> {
    let store = &ctx.app.store;
    if store.setup_finished_at().await.is_none() {
        return Some(NOT_UNTIL_SETUP);
    }
    let lists = match store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            warn!(
                "A copy's mark as bad could not read the lists for {}: {e}",
                short_hash(hash)
            );
            return None;
        }
    };
    let records = match store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!(
                "A copy's mark as bad could not read the records for {}: {e}",
                short_hash(hash)
            );
            return None;
        }
    };
    let fetched = titles
        .iter()
        .any(|title| super::releases::is_fetched_for(title, &lists, &records));
    if !fetched {
        return Some(NOBODY_LISTS_IT);
    }
    let Some((show, episodes)) = episodes else {
        return Some(FETCHES_A_REPLACEMENT);
    };
    match episodes_fetched_again(store, &lists.entries, show, episodes).await {
        Ok(fetched) if !fetched.is_empty() => Some(FETCHES_A_REPLACEMENT),
        Ok(_)
            if episodes
                .iter()
                .all(|e| !crate::wanted::is_regular_episode(e)) =>
        {
            Some(NO_SPECIALS)
        }
        Ok(_) => Some(ALL_WATCHED),
        Err(e) => {
            warn!(
                "A copy's mark as bad could not read the plays for {}: {e}",
                short_hash(hash)
            );
            None
        }
    }
}

/// The notice after a mark as bad, from the address's `did` and `file`, drawn only while the store
/// agrees: the copy, or each episode of the file, is turned away. It says what DMM does next, and
/// for an episode file it comes with the link to the first of its episodes on the show's page,
/// where another release can be picked, unless nobody lists the show.
async fn bad_notice(
    ctx: &Ctx,
    copy: &Held,
    form: &Form,
    marks: &Marks,
) -> Option<(Notice, Option<(String, String)>)> {
    if form.get("did")? != DID_BAD {
        return None;
    }
    let marked = Marked::of(copy, form)?;
    let (done, onward) = match &marked {
        Marked::Whole => {
            marks.whole()?;
            ("Marked as bad.".to_string(), None)
        }
        Marked::Episodes { show, episodes, .. } => {
            if episodes
                .iter()
                .any(|&episode| marks.of_episode(*show, episode).is_none())
            {
                return None;
            }
            let first = *episodes.iter().min()?;
            let href = format!(
                "{}?season={}&episode={}#{}",
                title_path(&(MediaType::Show, *show)),
                first.0,
                first.1,
                super::releases::RELEASES_ID
            );
            (
                format!("{} marked as bad.", codes(episodes)),
                Some((href, format!("Pick another release for {}", code(first)))),
            )
        }
    };
    let next = next_after_mark(ctx, copy, &marked).await;
    let text = match next {
        Some(next) => format!("{done} {next}"),
        None => done,
    };
    let onward = onward.filter(|_| next != Some(NOBODY_LISTS_IT));
    Some((Notice::worked(text), onward))
}

/// `GET …/bad`: the form that marks the copy, or with `file` one episode file of it, as bad.
async fn bad_screen(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    match Marked::of(copy, form) {
        Some(marked) => bad_form(ctx, copy, &marked, false).await,
        None => not_found(Some(&ctx.user)),
    }
}

/// The form that marks `marked` as bad (rule 22): what is marked, what the mark does, the five
/// reasons, and one filled button beside the way back. `refused` when a mark was sent with no
/// reason the form offers, which answers 422 with the refusal above the reasons.
async fn bad_form(ctx: &Ctx, copy: &Held, marked: &Marked, refused: bool) -> Response<Body> {
    let here = copy_path(&copy.hash);
    let names = names_of(&ctx.app.store, copy).await;
    let name = |title: TitleRef| names.of(title, &|_| None);
    let beside = served_beside(&copy.record, copy.listing.as_ref());
    let (heading, subject, effect) = match marked {
        Marked::Whole => {
            let effect = if copy.record.titles.len() > 1 {
                "DMM never fetches this set again, for any of its titles.".to_string()
            } else {
                "DMM never fetches this release again.".to_string()
            };
            let subject = html! { p.subject { span.name { (release_name(copy)) } } };
            ("Mark as bad", subject, effect)
        }
        Marked::Episodes {
            index, episodes, ..
        } => {
            let Files::Read(files) = &copy.record.files else {
                return not_found(Some(&ctx.user));
            };
            let Some(file) = files.get(*index) else {
                return not_found(Some(&ctx.user));
            };
            let subject = html! {
                p.subject {
                    span.name { (file.path) }
                    " "
                    span.size { (size_text(file.bytes)) }
                }
                (shown_line(copy, file, beside, &name))
            };
            let effect = format!(
                "DMM never fetches this release again for {}.",
                codes(episodes)
            );
            ("Mark this episode as bad", subject, effect)
        }
    };
    let next = next_after_mark(ctx, copy, marked).await;
    let status = if refused {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    page(
        status,
        layout(
            heading,
            Some(&ctx.user),
            Nav::None,
            html! {
                article.copy-page {
                    h1 { (heading) }
                    (subject)
                    ul.effects {
                        li { (effect) }
                        @if let Some(next) = next {
                            li { (next) }
                        }
                    }
                    @if refused {
                        p.problem role="alert" { "Choose why it is bad." }
                    }
                    form.fields method="post" action=(format!("{here}/bad")) data-busy=(MARKING) {
                        @if let Marked::Episodes { index, .. } = marked {
                            input type="hidden" name="file" value=(index);
                        }
                        fieldset.reasons {
                            legend { "Why is it bad?" }
                            @for reason in FORM_REASONS {
                                label.choice {
                                    input type="radio" name="reason" value=(reason.form_value()) required;
                                    " " (reason.words())
                                }
                            }
                        }
                        div.actions {
                            button.primary type="submit" { "Mark as bad" }
                            a href=(here) { (BACK) }
                        }
                    }
                }
            },
        ),
    )
}

/// `POST …/bad` (rules 23 and 25): turn the release away for everything the copy holds, with the
/// titles its record holds, or with `file` for each episode of that file, for the reason the form
/// sends, and lead back to the copy. Nothing is fetched or removed here, and no slot is changed:
/// the jobs that read the `turned_away` table do the rest, and the copy keeps serving meanwhile.
async fn mark_bad(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let Some(marked) = Marked::of(copy, form) else {
        return not_found(Some(&ctx.user));
    };
    let Some(reason) = form.get("reason").and_then(Reason::from_form) else {
        return bad_form(ctx, copy, &marked, true).await;
    };
    let name = copy
        .listing
        .as_ref()
        .map(|info| info.filename.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let row = |scope: Scope, titles: Vec<TitleRef>| TurnedAwayRow {
        hash: copy.hash.clone(),
        name: name.clone(),
        scope,
        titles,
        reason,
        by: ctx.user.id.clone(),
        by_name: ctx.user.name.clone(),
        at: ctx.now,
    };
    let rows = match &marked {
        Marked::Whole => vec![row(
            Scope::Everything,
            copy.record
                .titles
                .iter()
                .map(|t| TitleRef {
                    kind: t.kind,
                    tmdb_id: t.tmdb_id,
                })
                .collect(),
        )],
        Marked::Episodes { show, episodes, .. } => episodes
            .iter()
            .map(|&(season, episode)| {
                row(
                    Scope::Episode {
                        show: *show,
                        season,
                        episode,
                    },
                    Vec::new(),
                )
            })
            .collect(),
    };
    // A mark ends the decision to keep what it marks (rule 37): every file of the copy, or the one
    // file, in the transaction that writes the mark, so a mark that cannot be written ends no keep.
    // A mark sent again, from a stale form or a second tab, keeps the first one. It is written
    // under the run gate and `redundant_removal`, taken in the order a keep takes them, so a keep
    // under way either is ended by it or, once it has the lock, sees it.
    let store = &ctx.app.store;
    let saved = {
        let _run = ctx.app.run_gate.run().await;
        let _keeps = ctx.app.redundant_removal.lock().await;
        match &marked {
            Marked::Whole => {
                let every = crate::store::StopKeeping::Every;
                store
                    .mark_and_stop_keeping(rows, copy.hash.clone(), every)
                    .await
            }
            Marked::Episodes { index, .. } => match copy.record.read_files().get(*index) {
                Some(file) => {
                    let one = crate::store::StopKeeping::File(file.path.clone());
                    store
                        .mark_and_stop_keeping(rows, copy.hash.clone(), one)
                        .await
                }
                None => store.turn_away_unless_there(rows).await,
            },
        }
    };
    if let Err(e) = saved {
        warn!(
            "The mark as bad of {} could not be saved: {e}",
            short_hash(&copy.hash)
        );
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(&ctx.user),
            "Not marked",
            html! {
                "The mark could not be saved, so nothing was changed. Try again. "
                a href=(copy_path(&copy.hash)) { "Back to the copy." }
            },
        );
    }
    match &marked {
        Marked::Whole => info!(
            "{} marked the release {} as bad: {}",
            ctx.user.name,
            short_hash(&copy.hash),
            reason.words()
        ),
        Marked::Episodes { show, episodes, .. } => info!(
            "{} marked the release {} as bad for {} of show {show}: {}",
            ctx.user.name,
            short_hash(&copy.hash),
            codes(episodes),
            reason.words()
        ),
    }
    redirect(&marked.back(copy))
}

// ── keeping a file anyway ────────────────────────────────────────────────────

/// What the buttons that keep a file, or stop keeping one, say while the change is saved.
const KEEPING: &str = "Keeping…";
const STOPPING: &str = "Stopping…";

/// The `did` of the page a keep, or its end, leads back to.
const DID_KEPT: &str = "kept";
const DID_UNKEPT: &str = "unkept";

/// What keeping a file does (rule 34). The first sentence alone where DMM would not replace it
/// anyway (ruling AD of the unread-files plan).
const KEEP_SAID: &str = "DMM no longer judges it by its languages, and no upgrade replaces it.";
const KEEP_SAID_SHORT: &str = "DMM no longer judges it by its languages.";
/// What stopping does (rule 37), and its first sentence alone where DMM would not replace it.
const STOP_SAID: &str =
    "DMM judges it by its languages again, and replaces it when it finds a better release.";
const STOP_SAID_SHORT: &str = "DMM judges it by its languages again.";

/// What a keep sent for a file that passes the language check by now answers on the copy's page, and
/// the sentence of the screen of such a file. DMM can still replace the file, for its kind or its
/// points.
const NO_LONGER_FAILS: &str = "Nothing was changed: the file no longer fails the language check.";
const NO_LONGER_FAILS_UNSENT: &str = "The file no longer fails the language check.";
/// The same of a copy the debrid service no longer lists (ruling AI).
const NO_LONGER_LISTED: &str = "Nothing was changed: the debrid service no longer lists this copy.";
const NO_LONGER_LISTED_UNSENT: &str = "The debrid service no longer lists this copy.";
/// The same of a keep, or its end, of a file that is no longer the one its screen named.
const FILES_CHANGED: &str = "Nothing was changed: the copy's files have changed.";
const FILES_CHANGED_UNSENT: &str = "The copy's files have changed.";
/// The same of a file marked as bad, before the keep or while it waited (rule 37).
const MARKED_MEANWHILE: &str = "Nothing was changed: the file is marked as bad.";
const MARKED_UNSENT: &str = "The file is marked as bad.";
/// The same of a file whose release was turned away with "Never fetch this", which is no mark as bad.
const NEVER_FETCHED: &str = "Nothing was changed: DMM never fetches this release again.";
const NEVER_FETCHED_UNSENT: &str = "DMM never fetches this release again.";
/// The same of a file still to be read for its languages, whose screen says [`NOT_CHECKED_YET`].
const NOT_CHECKED_SENT: &str = "Nothing was changed: DMM has not checked its languages yet.";

/// What a keep screen, or its post, says while the marks of the copy cannot be read.
const MARKS_UNREAD: &str = "Whether this copy is marked as bad could not be read.";

/// What the screens say of a file kept already, and of one nobody keeps, as plain notices.
const KEPT: &str = "Kept.";
const NO_LONGER_KEPT: &str = "No longer kept.";

/// The files of `copy` an admin may keep now (rule 33): those that fail the language check as the
/// page shows them, and that the copy is not turned away for, of a copy the debrid service lists
/// (ruling AI). With their index among the record's files.
fn keepable_files<'a>(
    copy: &'a Held,
    languages: &FileLanguages,
    marks: &Marks,
) -> Vec<(usize, &'a FileRecord)> {
    if copy.listing.is_none() {
        return Vec::new();
    }
    copy.record
        .read_files()
        .iter()
        .enumerate()
        .filter(|(_, f)| marks.keepable(f) && languages.fails(&copy.hash, f))
        .collect()
}

/// Why a keep of `asked`, a file of `copy` or with `None` the whole of it, finds nothing to keep
/// ([`keepable_files`]), where nothing is kept already: the sentence of its screen, and that of the
/// keep sent.
fn nothing_to_keep(
    copy: &Held,
    asked: Option<(usize, &FileRecord)>,
    languages: &FileLanguages,
    marks: &Marks,
) -> [&'static str; 2] {
    if copy.listing.is_none() {
        return [NO_LONGER_LISTED_UNSENT, NO_LONGER_LISTED];
    }
    let failing: Vec<&FileRecord> = match asked {
        Some((_, file)) => vec![file],
        None => copy.record.read_files().iter().collect(),
    }
    .into_iter()
    .filter(|file| languages.fails(&copy.hash, file))
    .collect();
    if !failing.is_empty() {
        // Of a copy that is listed, only a row that turns it away leaves out a file that fails.
        return turned_away_for(marks, &failing);
    }
    let due = |(_, file)| languages.shown_standing(&copy.hash, file) == Some(Standing::Due);
    if asked.is_some_and(due) {
        [NOT_CHECKED_YET, NOT_CHECKED_SENT]
    } else {
        [NO_LONGER_FAILS_UNSENT, NO_LONGER_FAILS]
    }
}

/// The sentences of [`nothing_to_keep`] for `files`, which `marks` turn the copy away for: that they
/// are marked as bad, or, where every row that covers them came from "Never fetch this", that.
fn turned_away_for(marks: &Marks, files: &[&FileRecord]) -> [&'static str; 2] {
    let of_episodes = || files.iter().flat_map(|file| episode_marks(marks, file));
    let marked_as_bad = match marks.whole() {
        Some(row) => row.reason != Reason::TurnedAway,
        None => of_episodes()
            .filter_map(|(_, row)| row)
            .any(|row| row.reason != Reason::TurnedAway),
    };
    if marked_as_bad {
        [MARKED_UNSENT, MARKED_MEANWHILE]
    } else {
        [NEVER_FETCHED_UNSENT, NEVER_FETCHED]
    }
}

/// Why a keep, or its end, names no file of the record it can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotAsked {
    /// `file` is not an index.
    Malformed,
    /// No file of the record has the index, or the one that has it is not at the `path` the form
    /// carries: the record's files changed after the screen was drawn.
    Gone,
}

/// What a keep, or its end, is asked of: the file at an index among the record's files, or with
/// `None` the whole copy. A form sent from a screen carries the file's `path` too, which must name
/// the file at the index; the link that leads to the screen carries only the index.
fn keep_asked<'a>(
    copy: &'a Held,
    form: &Form,
) -> Result<Option<(usize, &'a FileRecord)>, NotAsked> {
    let Some(index) = form.get("file") else {
        return Ok(None);
    };
    let index: usize = index.parse().map_err(|_| NotAsked::Malformed)?;
    let file = copy.record.read_files().get(index).ok_or(NotAsked::Gone)?;
    match form.get("path") {
        Some(path) if path != file.path => Err(NotAsked::Gone),
        _ => Ok(Some((index, file))),
    }
}

/// [`keep_asked`] for a post, whose form must carry the file's path with its index.
fn keep_sent<'a>(copy: &'a Held, form: &Form) -> Result<Option<(usize, &'a FileRecord)>, NotAsked> {
    let asked = keep_asked(copy, form)?;
    if asked.is_some() && form.get("path").is_none() {
        return Err(NotAsked::Gone);
    }
    Ok(asked)
}

/// The address of the copy's page after a keep, or its end, of `asked`.
fn kept_back(copy: &Held, did: &str, asked: Option<(usize, &FileRecord)>) -> String {
    match asked {
        None => format!("{}?did={did}", copy_path(&copy.hash)),
        Some((index, _)) => format!("{}?did={did}&file={index}", copy_path(&copy.hash)),
    }
}

/// The notice of the page a keep, or its end, leads back to: "Kept." while a decision to keep the
/// file, or a file of the copy, holds, and "No longer kept." while none does. None otherwise, so a
/// notice the store does not agree with is not drawn.
fn keep_notice(copy: &Held, form: &Form, languages: &FileLanguages) -> Option<Notice> {
    let did = form.get("did")?;
    let asked = keep_asked(copy, form).ok()?;
    let files = copy.record.read_files();
    match did {
        DID_KEPT => {
            let kept = match asked {
                Some((_, file)) => languages.kept(&copy.hash, file),
                None => files.iter().any(|f| languages.kept(&copy.hash, f)),
            };
            kept.then(|| Notice::worked(KEPT))
        }
        DID_UNKEPT => {
            let none = match asked {
                Some((_, file)) => !languages.keeps.contains_key(&file.path),
                None => languages.keeps.is_empty(),
            };
            none.then(|| Notice::worked(NO_LONGER_KEPT))
        }
        _ => None,
    }
}

/// The screen that says what a keep screen, or its post, needs could not be read: `sentence`,
/// with 503.
fn keep_unread(ctx: &Ctx, copy: &Held, sentence: &str) -> Box<Response<Body>> {
    Box::new(message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Not read",
        html! {
            (sentence) " Try again. "
            a href=(copy_path(&copy.hash)) { "Back to the copy." }
        },
    ))
}

/// The languages of a copy's files, or the screen that says they could not be read.
async fn keep_languages(ctx: &Ctx, copy: &Held) -> Result<FileLanguages, Box<Response<Body>>> {
    FileLanguages::read(ctx, copy)
        .await
        .ok_or_else(|| keep_unread(ctx, copy, LANGUAGES_UNREAD))
}

/// What a copy's keep screens need: the languages of its files and its marks, or the screen that
/// says they could not be read. Marks that cannot be read, or a row of them that does not decode,
/// are a read fault, not a file that no longer fails.
async fn keep_state(ctx: &Ctx, copy: &Held) -> Result<(FileLanguages, Marks), Box<Response<Body>>> {
    let languages = keep_languages(ctx, copy).await?;
    let marks = Marks::read(&ctx.app.store, &copy.hash).await;
    if marks.rows.is_none() || marks.unreadable {
        return Err(keep_unread(ctx, copy, MARKS_UNREAD));
    }
    Ok((languages, marks))
}

/// The copy's page with nothing changed and `sentence` as its notice, answering 409.
async fn nothing_changed(ctx: &Ctx, copy: &Held, sentence: &str) -> Response<Body> {
    let Ok(plain) = Form::parse(b"") else {
        return not_found(Some(&ctx.user));
    };
    let answer = (StatusCode::CONFLICT, Notice::plain(sentence));
    copy_page_with(ctx, copy, &plain, Some(answer)).await
}

/// The screens of a keep, or of its end, of `asked`, headed `heading`. Their form carries the
/// file's index and its path.
fn keep_steps<'a>(
    ctx: &'a Ctx,
    copy: &Held,
    asked: Option<(usize, &FileRecord)>,
    heading: &str,
    names: &Names,
) -> Steps<'a> {
    let name = |title: TitleRef| names.of(title, &|_| None);
    let beside = served_beside(&copy.record, copy.listing.as_ref());
    let (subject, carried) = match asked {
        None => (
            html! { p.subject { span.name { (release_name(copy)) } } },
            Vec::new(),
        ),
        Some((index, file)) => (
            html! {
                p.subject {
                    span.name { (file.path) }
                    " "
                    span.size { (size_text(file.bytes)) }
                }
                (shown_line(copy, file, beside, &name))
            },
            vec![("file", index.to_string()), ("path", file.path.clone())],
        ),
    };
    Steps {
        ctx,
        words: &COPY_WORDS,
        base: copy_path(&copy.hash),
        heading: heading.to_string(),
        subject,
        carried,
        sent: false,
    }
}

/// The confirming form of a keep, or of its end, sending `steps`' fields to `step`.
fn keep_confirm(
    steps: &Steps<'_>,
    step: &'static str,
    button: &'static str,
    busy: &'static str,
) -> Confirm {
    Confirm {
        step,
        fields: steps.carried.clone(),
        button,
        busy,
        nothing: [NO_LONGER_FAILS_UNSENT, NO_LONGER_FAILS],
    }
}

/// `names` joined as a sentence lists them, with `and` (or `or`) before the last: "Skyfall
/// (2012)", "Skyfall (2012) and S01E02", "A (2001), B (2002) or C (2003)".
fn joined(names: &[String], and: &str) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} {and} {last}", rest.join(", ")),
    }
}

/// `GET …/keep`: the screen that keeps a failing file, or with no `file` every failing file of
/// the copy, whatever its languages (rules 33 and 34). It says what keeping does: DMM no longer
/// judges the file by its languages, and no upgrade replaces it; the library plays it for its film
/// or episodes when another copy is played now and the keep would take the slot; and it still goes
/// with its title, unless it is a set DMM could not split, which never goes. A file that does not
/// fail, or is gone, gets its sentence and no button, and one kept already says "Kept." as a plain
/// notice.
async fn keep_screen(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let names = names_of(&ctx.app.store, copy).await;
    let asked = match keep_asked(copy, form) {
        Ok(asked) => asked,
        Err(NotAsked::Malformed) => return not_found(Some(&ctx.user)),
        Err(NotAsked::Gone) => {
            let steps = keep_steps(ctx, copy, None, "Keep this file anyway", &names);
            return steps.stopped(StatusCode::CONFLICT, FILES_CHANGED_UNSENT);
        }
    };
    let (languages, marks) = match keep_state(ctx, copy).await {
        Ok(state) => state,
        Err(screen) => return *screen,
    };
    let heading = match asked {
        Some(_) => "Keep this file anyway",
        None => "Keep this copy anyway",
    };
    let steps = keep_steps(ctx, copy, asked, heading, &names);
    let keepable = keepable_files(copy, &languages, &marks);
    let files: Vec<&FileRecord> = match asked {
        Some((index, file)) => keepable
            .iter()
            .filter(|(i, _)| *i == index)
            .map(|_| file)
            .collect(),
        None => keepable.iter().map(|(_, f)| *f).collect(),
    };
    if files.is_empty() {
        let kept = match asked {
            Some((_, file)) => languages.kept(&copy.hash, file),
            None => copy
                .record
                .read_files()
                .iter()
                .any(|f| languages.kept(&copy.hash, f)),
        };
        if kept {
            return steps.done_already(KEPT);
        }
        let [unsent, _] = nothing_to_keep(copy, asked, &languages, &marks);
        return steps.stopped(StatusCode::CONFLICT, unsent);
    }
    let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
    let mut said = Vec::new();
    let replaced = files
        .iter()
        .filter_map(|f| f.placement.title())
        .any(|title| languages.replaces(title));
    said.push(if replaced { KEEP_SAID } else { KEEP_SAID_SHORT }.to_string());
    // The film or episodes the keep takes from another copy, as the library plays them now.
    let taken = crate::languages::slots_to_take(&ctx.app, &copy.hash, &copy.record, &paths)
        .await
        .unwrap_or_else(|e| {
            warn!(
                "A copy's keep screen could not read the slots of {}: {e}",
                short_hash(&copy.hash)
            );
            Vec::new()
        });
    let from_another = taken.iter().filter_map(|t| {
        let now = t.now.as_ref()?;
        let another = !now.hash.eq_ignore_ascii_case(&copy.hash);
        another.then(|| (t, ctx.app.engine.unfinished().shown(&now.hash)))
    });
    // A slot that names a copy whose files are lost does not say what plays now: the library plays
    // a whole copy in its place, which can be this one.
    let (from_lost, from_playing): (Vec<_>, Vec<_>) =
        from_another.partition(|(_, shown)| *shown == Shown::Lost);
    let name = |title: TitleRef| names.of(title, &|_| None);
    let titles_of = |taken: &[(&crate::languages::Taken, Shown)]| {
        let mut films = Vec::new();
        let mut episodes = Vec::new();
        for (t, _) in taken {
            match crate::store::episode_of_slot(&t.slot) {
                Some((_, s, e)) => episodes.push((s, e)),
                None => {
                    let film = files
                        .iter()
                        .find(|f| f.path == t.path)
                        .and_then(|f| f.placement.title());
                    if let Some(film) = film {
                        let named = name(film);
                        if !films.contains(&named) {
                            films.push(named);
                        }
                    }
                }
            }
        }
        episodes.sort_unstable();
        if !episodes.is_empty() {
            films.push(codes(&episodes));
        }
        joined(&films, "and")
    };
    if !from_playing.is_empty() {
        said.push(format!(
            "The library plays it for {}, in place of the copy it plays now.",
            titles_of(&from_playing)
        ));
    }
    if !from_lost.is_empty() {
        said.push(format!(
            "The library plays it for {}.",
            titles_of(&from_lost)
        ));
    }
    // A set DMM could not split never goes; without its corrections that cannot be told, so the
    // sentence is left out rather than said of one that never goes.
    match ctx.app.store.corrections_of(copy.hash.clone()).await {
        Ok(corrections) if !crate::keeping::is_unsplit_set(&copy.record, &corrections) => {
            let mut titles: Vec<String> = Vec::new();
            for title in files.iter().filter_map(|f| f.placement.title()) {
                let named = name(title);
                if !titles.contains(&named) {
                    titles.push(named);
                }
            }
            if !titles.is_empty() {
                said.push(format!(
                    "It still goes when nobody lists {}.",
                    joined(&titles, "or")
                ));
            }
        }
        Ok(_) => {}
        Err(e) => warn!(
            "A copy's keep screen could not read the corrections of {}: {e}",
            short_hash(&copy.hash)
        ),
    }
    let confirm = keep_confirm(&steps, "keep", "Keep it", KEEPING);
    steps.confirms(StatusCode::OK, None, &said, &confirm)
}

/// `POST …/keep` (rules 33, 34 and 36): keep the file, or every failing file of the copy, under the
/// admin's name and now, give each the slots of its film or episodes, and lead back to the copy,
/// which says "Kept.". Sent again for a file kept already, it leads back with nothing changed. A
/// file that no longer fails, one that is gone or is no longer the file the screen named, and a
/// copy the debrid service no longer lists (ruling AI) change nothing, and the copy's page says so.
/// It holds the run gate for reading, as the runs that write the store do, so a move to another
/// account does not rename the kept files while the keep is written.
async fn keep_files(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let _run = ctx.app.run_gate.run().await;
    let asked = match keep_sent(copy, form) {
        Ok(asked) => asked,
        Err(NotAsked::Malformed) => return not_found(Some(&ctx.user)),
        Err(NotAsked::Gone) => return nothing_changed(ctx, copy, FILES_CHANGED).await,
    };
    let (languages, marks) = match keep_state(ctx, copy).await {
        Ok(state) => state,
        Err(screen) => return *screen,
    };
    let keepable = keepable_files(copy, &languages, &marks);
    let paths: Vec<String> = keepable
        .iter()
        .filter(|(i, _)| asked.is_none_or(|(index, _)| index == *i))
        .map(|(_, f)| f.path.clone())
        .collect();
    let back = kept_back(copy, DID_KEPT, asked);
    if paths.is_empty() {
        let kept = match asked {
            Some((_, file)) => languages.kept(&copy.hash, file),
            None => copy
                .record
                .read_files()
                .iter()
                .any(|f| languages.kept(&copy.hash, f)),
        };
        if kept {
            return redirect(&back);
        }
        let [_, sent] = nothing_to_keep(copy, asked, &languages, &marks);
        return nothing_changed(ctx, copy, sent).await;
    }
    match crate::languages::keep(&ctx.app, &copy.hash, &paths, &ctx.user, ctx.now).await {
        Ok(crate::languages::KeepAnswer::Kept) => redirect(&back),
        Ok(crate::languages::KeepAnswer::NotHeld) => {
            nothing_changed(ctx, copy, NO_LONGER_LISTED).await
        }
        Ok(crate::languages::KeepAnswer::Marked) => {
            // The row was written after the marks above were read.
            let marks = Marks::read(&ctx.app.store, &copy.hash).await;
            let files: Vec<&FileRecord> = (copy.record.read_files().iter())
                .filter(|file| paths.contains(&file.path))
                .collect();
            let [_, sent] = turned_away_for(&marks, &files);
            nothing_changed(ctx, copy, sent).await
        }
        Err(e) => {
            warn!(
                "The keep of {} could not be saved: {e}",
                short_hash(&copy.hash)
            );
            message(
                StatusCode::SERVICE_UNAVAILABLE,
                Some(&ctx.user),
                "Not kept",
                html! {
                    "The decision could not be saved, so nothing was changed. Try again. "
                    a href=(copy_path(&copy.hash)) { "Back to the copy." }
                },
            )
        }
    }
}

/// `GET …/unkeep`: the screen that ends the decision to keep the file, or with no `file` every
/// decision to keep a file of the copy (rule 37). The file is judged again by what was read of it,
/// and replaced when DMM finds a better release, where the upgrade pass would replace it. A file
/// nobody keeps says "No longer kept." as a plain notice, and a file that is gone says so.
async fn unkeep_screen(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let names = names_of(&ctx.app.store, copy).await;
    let asked = match keep_asked(copy, form) {
        Ok(asked) => asked,
        Err(NotAsked::Malformed) => return not_found(Some(&ctx.user)),
        Err(NotAsked::Gone) => {
            let steps = keep_steps(ctx, copy, None, "Stop keeping it", &names);
            return steps.stopped(StatusCode::CONFLICT, FILES_CHANGED_UNSENT);
        }
    };
    let languages = match keep_languages(ctx, copy).await {
        Ok(languages) => languages,
        Err(screen) => return *screen,
    };
    let steps = keep_steps(ctx, copy, asked, "Stop keeping it", &names);
    let files: Vec<&FileRecord> = copy
        .record
        .read_files()
        .iter()
        .filter(|f| languages.keeps.contains_key(&f.path))
        .filter(|f| asked.is_none_or(|(_, file)| file.path == f.path))
        .collect();
    if files.is_empty() && (asked.is_some() || languages.keeps.is_empty()) {
        return steps.done_already(NO_LONGER_KEPT);
    }
    // Judged again, a file that fails is replaced only where the upgrade pass would replace it.
    let replaced = files.iter().any(|f| {
        let fails = matches!(
            languages.judged.standing_unkept(&copy.hash, &f.path),
            Standing::WrongSound | Standing::Unchecked(Why::Subtitles)
        );
        fails && f.placement.title().is_some_and(|t| languages.replaces(t))
    });
    let said = vec![if replaced { STOP_SAID } else { STOP_SAID_SHORT }.to_string()];
    let confirm = keep_confirm(&steps, "unkeep", "Stop keeping it", STOPPING);
    steps.confirms(StatusCode::OK, None, &said, &confirm)
}

/// `POST …/unkeep` (rule 37): delete the decision to keep the file, or every decision to keep a
/// file of the copy, and lead back to the copy, which says "No longer kept.". Nothing is read
/// again: the file is judged by what was read of it. Sent again, it changes nothing. A file that is
/// no longer the one the screen named changes nothing, and the copy's page says so. It holds the
/// run gate for reading, as [`keep_files`] does.
async fn unkeep_files(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let _run = ctx.app.run_gate.run().await;
    let asked = match keep_sent(copy, form) {
        Ok(asked) => asked,
        Err(NotAsked::Malformed) => return not_found(Some(&ctx.user)),
        Err(NotAsked::Gone) => return nothing_changed(ctx, copy, FILES_CHANGED).await,
    };
    let path = asked.map(|(_, file)| file.path.clone());
    if let Err(e) = ctx.app.store.stop_keeping(copy.hash.clone(), path).await {
        warn!(
            "The end of a keep of {} could not be saved: {e}",
            short_hash(&copy.hash)
        );
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(&ctx.user),
            "Still kept",
            html! {
                "The decision could not be saved, so nothing was changed. Try again. "
                a href=(copy_path(&copy.hash)) { "Back to the copy." }
            },
        );
    }
    info!(
        "{} no longer keeps {} of {} whatever its languages",
        ctx.user.name,
        if asked.is_some() {
            "a file"
        } else {
            "the files"
        },
        short_hash(&copy.hash)
    );
    redirect(&kept_back(copy, DID_UNKEPT, asked))
}

// ── the screens of a change ──────────────────────────────────────────────────

/// What a change is asked of: one file of the copy, by its index among the record's files, or
/// every file shown as or beside a title.
#[derive(Clone, Copy)]
enum Asked {
    File(usize),
    Title(TitleRef),
}

/// What a change says the subject is, as an address carries it: `m.<id>`, `s.<id>` or `none`.
#[derive(Clone, Copy)]
pub(super) enum To {
    Film(u64),
    Show(u64),
    Nothing,
}

impl To {
    pub(super) fn parse(value: &str) -> Option<To> {
        if value == "none" {
            return Some(To::Nothing);
        }
        Some(match title_of_value(value)? {
            (MediaType::Movie, id) => To::Film(id),
            (MediaType::Show, id) => To::Show(id),
        })
    }

    pub(super) fn value(self) -> String {
        match self {
            To::Film(id) => title_value(&MediaType::Movie, id),
            To::Show(id) => title_value(&MediaType::Show, id),
            To::Nothing => "none".to_string(),
        }
    }
}

/// The subject a form names: `file`, an index among the record's files, or `title`, a title the
/// copy holds.
fn asked_of(form: &Form) -> Option<Asked> {
    if let Some(file) = form.get("file") {
        return file.parse().ok().map(Asked::File);
    }
    let (media_type, tmdb_id) = title_of_value(form.get("title")?)?;
    Some(Asked::Title(TitleRef {
        kind: MediaKind::from(&media_type),
        tmdb_id,
    }))
}

/// The record's file a subject names, when it is one.
fn asked_file(copy: &Held, asked: Asked) -> Option<&FileRecord> {
    match (asked, &copy.record.files) {
        (Asked::File(i), Files::Read(files)) => files.get(i),
        _ => None,
    }
}

/// The subject of `correcting::plan` a request names. A file of a copy whose files are not read
/// is named by no path, which the plan refuses as the copy's state says.
fn subject_of(copy: &Held, asked: Asked, undo: bool) -> Subject {
    let hash = copy.hash.clone();
    match asked {
        Asked::File(_) => {
            let path = asked_file(copy, asked).map_or_else(String::new, |f| f.path.clone());
            if undo {
                Subject::Undo { hash, path }
            } else {
                Subject::File { hash, path }
            }
        }
        Asked::Title(title) => Subject::Title { hash, title },
    }
}

/// The fields that name the subject, as the next screen's form carries them.
fn subject_fields(asked: Asked) -> (&'static str, String) {
    match asked {
        Asked::File(i) => ("file", i.to_string()),
        Asked::Title(t) => ("title", title_value(&media_type_of(t.kind), t.tmdb_id)),
    }
}

/// The season, first and last episode a form gives for a show chosen for one file: numbers, the
/// episodes from 1, the last no earlier than the first, and an empty last the same as the first.
/// `None` when the form gives no season, `Some(Err)` when what it gives is not that.
pub(super) fn episodes_of(form: &Form) -> Option<Result<(u32, u32, u32), ()>> {
    let season = form.get("season")?;
    let number = |s: &str| s.trim().parse::<u32>().ok();
    let parsed = (|| {
        let season = number(season)?;
        let first = number(form.get("episode")?).filter(|e| *e >= 1)?;
        let last = match form.get("last").map(str::trim) {
            None | Some("") => first,
            Some(last) => number(last).filter(|l| *l >= first)?,
        };
        Some((season, first, last))
    })();
    Some(parsed.ok_or(()))
}

/// The heading of a change's screens, and the line that says what is changed.
fn subject_lines(copy: &Held, asked: Asked, names: &Names) -> Result<(String, Markup), Refused> {
    let name = |title: TitleRef| names.of(title, &|_| None);
    match asked {
        Asked::File(_) => {
            let file = asked_file(copy, asked).ok_or(Refused::NoSuchCopy)?;
            if !is_video_file(&file.path) {
                return Err(Refused::NoSuchCopy);
            }
            Ok((
                "Change what this file is".to_string(),
                html! {
                    p.subject {
                        span.name { (file.path) }
                        " "
                        span.size { (size_text(file.bytes)) }
                    }
                    (shown_line(copy, file, served_beside(&copy.record, copy.listing.as_ref()), &name))
                },
            ))
        }
        Asked::Title(title) => {
            let Files::Read(files) = &copy.record.files else {
                return Err(Refused::NotReadYet);
            };
            let shown: Vec<&Placement> = files
                .iter()
                .filter(|f| is_video_file(&f.path) && placed_title(&f.placement) == Some(title))
                .map(|f| &f.placement)
                .collect();
            if shown.is_empty() {
                return Err(Refused::NoSuchCopy);
            }
            let line = match shown.len() {
                1 => format!(
                    "1 file of this copy is shown {}.",
                    self::shown(&shown, &name)
                ),
                n => format!(
                    "{n} files of this copy are shown {}.",
                    self::shown(&shown, &name)
                ),
            };
            Ok((
                format!("Change {}", name(title)),
                html! { p.subject { (line) } },
            ))
        }
    }
}

/// What a copy's screens say: the refusals' sentences and the way back to the copy.
static COPY_WORDS: Words = Words {
    unsent: refusal_unsent,
    sent: refusal,
    status: refusal_status,
    back: BACK,
    which: "this file",
    class: "copy-page",
    asker: "A copy's confirming screen",
    searcher: "A copy's search",
};

/// What the screens of one change are drawn for: the copy, and the screens' own drawing, the
/// heading and the lines that say what is changed.
struct Drawing<'a> {
    steps: Steps<'a>,
    copy: &'a Held,
}

impl<'a> std::ops::Deref for Drawing<'a> {
    type Target = Steps<'a>;

    fn deref(&self) -> &Steps<'a> {
        &self.steps
    }
}

/// The drawing of a change of `asked`, or the screen that refuses it: when no change can be made
/// to the copy now, or the subject is no video file or no title of it. `sent` when it answers a
/// change sent.
async fn drawing<'a>(
    ctx: &'a Ctx,
    copy: &'a Held,
    asked: Asked,
    heading: Option<&str>,
    sent: bool,
) -> Result<Drawing<'a>, Box<Response<Body>>> {
    let names = names_of(&ctx.app.store, copy).await;
    let plain = Steps {
        ctx,
        words: &COPY_WORDS,
        base: copy_path(&copy.hash),
        heading: heading.unwrap_or("Change what this file is").to_string(),
        subject: html! {},
        carried: vec![subject_fields(asked)],
        sent,
    };
    if let Err(refused) = changeable(&ctx.app.store, copy).await {
        return Err(Box::new(plain.refuse(refused)));
    }
    match subject_lines(copy, asked, &names) {
        Ok((own, subject)) => Ok(Drawing {
            steps: Steps {
                heading: heading.map_or(own, str::to_string),
                subject,
                ..plain
            },
            copy,
        }),
        Err(refused) => Err(Box::new(plain.refuse(refused))),
    }
}

/// The names a change's screens use: the record's titles and those its corrections name.
async fn names_of(store: &Store, copy: &Held) -> Names {
    let mut names = Names::default();
    names.add(&copy.record.titles);
    if let Ok(corrections) = store.corrections_of(copy.hash.clone()).await {
        for c in &corrections {
            names.add(c.title.iter().chain(&c.was_title));
        }
    }
    names
}

/// `GET …/change`: by the fields given, the search for the right title (rule 35), the season and
/// episode of a show chosen for one file, or the confirming screen (rule 37).
async fn change_screen(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let Some(asked) = asked_of(form) else {
        return not_found(Some(&ctx.user));
    };
    let drawing = match drawing(ctx, copy, asked, None, false).await {
        Ok(drawing) => drawing,
        Err(refused) => return *refused,
    };
    let Some(to) = form.get("to") else {
        return search_screen(&drawing, asked, form).await;
    };
    let Some(to) = To::parse(to) else {
        return not_found(Some(&ctx.user));
    };
    match target_of(asked, to, form) {
        Ok(target) => confirm_screen(&drawing, asked, to, target, None).await,
        Err(given) => episode_screen(&drawing, asked, to, given).await,
    }
}

/// The target a change of `asked` to `to` names, with the season and episodes `form` gives for a
/// show chosen for one file; `Err` when it gives none, `Err(true)` when what it gives is not a
/// season and episodes.
fn target_of(asked: Asked, to: To, form: &Form) -> Result<Target, bool> {
    Ok(match (to, asked) {
        (To::Film(id), _) => Target::Film(id),
        (To::Nothing, _) => Target::Nothing,
        (To::Show(id), Asked::Title(_)) => Target::Show(id),
        (To::Show(id), Asked::File(_)) => match episodes_of(form) {
            Some(Ok((season, first, last))) => Target::Episodes {
                show: id,
                season,
                first,
                last,
            },
            given => return Err(given.is_some()),
        },
    })
}

/// The search for the right title, with TMDB's films and shows for `q` when it is given, each a
/// link that carries the choice. The form is the Search page's, with its one filled button.
async fn search_screen(d: &Drawing<'_>, asked: Asked, form: &Form) -> Response<Body> {
    // The title a choice would change nothing to: the film the file is shown as, or the title
    // asked about itself. A show the file is an episode of is still a choice, of another episode.
    let now = match asked {
        Asked::Title(title) => Some(title),
        Asked::File(_) => match asked_file(d.copy, asked).map(|f| &f.placement) {
            Some(Placement::Film { tmdb_id }) => Some(film(*tmdb_id)),
            _ => None,
        },
    };
    d.search(form, now).await
}

/// The season and episode of the show `to` chosen for one file (rule 35), filled in from the
/// file's name, with what was not a season and episode said in the problem colour when `given`.
/// A file whose name was not read as it is, in a show's translation, is filled in with the TMDB
/// episodes it is placed on, none when it has none.
async fn episode_screen(d: &Drawing<'_>, asked: Asked, to: To, given: bool) -> Response<Body> {
    let codes = asked_file(d.copy, asked)
        .map(|f| match (&f.numbering, &f.placement) {
            (FileNumbering::AsNamed, _) => parse_se_all(file_name(&f.path)),
            (_, Placement::Episodes { episodes, .. }) => episodes.clone(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
    let filled = match codes.as_slice() {
        [] => [String::new(), String::new(), String::new()],
        [first, rest @ ..] => {
            let last = rest
                .last()
                .filter(|l| l.0 == first.0 && l.1 > first.1)
                .map_or_else(String::new, |l| l.1.to_string());
            [first.0.to_string(), first.1.to_string(), last]
        }
    };
    d.episode(to, filled, given).await
}

/// The confirming screen (rule 37): what the change does, in sentences, and a form that carries
/// the subject, the target and the plan's fingerprint (rule 38), with one filled button. A plan
/// refused draws its sentence in the problem colour and no button. `problem` is a refusal of the
/// change just sent, drawn above the screen as it is now.
async fn confirm_screen(
    d: &Drawing<'_>,
    asked: Asked,
    to: To,
    target: Target,
    problem: Option<Refused>,
) -> Response<Body> {
    let planned = correcting::plan(
        &d.ctx.app,
        &d.ctx.user,
        &subject_of(d.copy, asked, false),
        Some(&target),
        d.ctx.now,
        d.ctx.tmdb_wait,
    )
    .await;
    d.confirm_change(planned, problem, to, target).await
}

/// `POST …/change`: make the change the confirming screen was drawn for (rules 38 and 39). It
/// answers 303 to the copy's page with the notice of what was done; a refusal draws the screen as
/// it is now under its sentence, with 409 when the copy changed meanwhile.
async fn make_change(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let (Some(asked), Some(to)) = (asked_of(form), form.get("to").and_then(To::parse)) else {
        return not_found(Some(&ctx.user));
    };
    let target = match target_of(asked, to, form) {
        Ok(target) => target,
        // A show for one file sent with no season and episodes, or with ones that are not
        // numbers: the screen that asks for them, with 422.
        Err(_) => {
            return match drawing(ctx, copy, asked, None, true).await {
                Ok(d) => episode_screen(&d, asked, to, true).await,
                Err(refused) => *refused,
            }
        }
    };
    let subject = subject_of(copy, asked, false);
    let drawn = form.get("drawn").unwrap_or_default();
    let made = correcting::apply(
        &ctx.app,
        &ctx.user,
        &subject,
        Some(&target),
        drawn,
        ctx.now,
        ctx.tmdb_wait,
    )
    .await;
    match made {
        Ok(plan) => {
            let back = match asked {
                Asked::File(i) => format!("{}?did=changed&file={i}", copy_path(&copy.hash)),
                Asked::Title(title) => {
                    let moved: Vec<String> = moved(&plan).iter().map(usize::to_string).collect();
                    format!(
                        "{}?did=changed&title={}&files={}",
                        copy_path(&copy.hash),
                        title_value(&media_type_of(title.kind), title.tmdb_id),
                        moved.join(",")
                    )
                }
            };
            redirect(&back)
        }
        Err(refused) => {
            // The screen as it is now, read afresh.
            let copy = match read_again(ctx, &copy.hash).await {
                Ok(now) => now,
                Err(answer) => return *answer,
            };
            let d = match drawing(ctx, &copy, asked, None, true).await {
                Ok(d) => d,
                Err(now) => return *now,
            };
            // TMDB was asked once already within the bound; the screen is drawn without its
            // sentences rather than ask again.
            if refused == Refused::TmdbUnavailable {
                return d.refused(refused, refusal(refused));
            }
            confirm_screen(&d, asked, to, target, Some(refused)).await
        }
    }
}

/// The indexes of the record's files a change moved.
fn moved(plan: &Plan) -> Vec<usize> {
    let Some(copy) = plan.copies.first() else {
        return Vec::new();
    };
    let (Files::Read(before), Files::Read(after)) = (&copy.before.files, &copy.after.files) else {
        return Vec::new();
    };
    before
        .iter()
        .zip(after)
        .enumerate()
        .filter(|(_, (a, b))| a.placement != b.placement)
        .map(|(i, _)| i)
        .collect()
}

/// The copy `hash` read again after a refusal, or the answer when it cannot be: 404 when it is
/// gone, 503 when the read fails, logged at warn as the page's first read is.
async fn read_again(ctx: &Ctx, hash: &str) -> Result<Held, Box<Response<Body>>> {
    match find(&ctx.app.store, &id_of(hash)).await {
        Ok(Some(now)) => Ok(now),
        Ok(None) => Err(Box::new(not_found(Some(&ctx.user)))),
        Err(e) => {
            warn!("A copy's page could not read the records again after a refusal: {e}");
            Err(Box::new(copy_unavailable(ctx)))
        }
    }
}

/// The answer when the records cannot be read: 503, "Copy unavailable".
fn copy_unavailable(ctx: &Ctx) -> Response<Body> {
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Copy unavailable",
        html! { "The library could not be read. Try again. " a href="/ui/library" { "Back to the library." } },
    )
}

/// `GET …/undo`: the confirming screen of the removal of a file's correction (rule 13).
async fn undo_screen(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    undo_confirm(ctx, copy, form, None).await
}

/// The confirming screen of the removal of a file's correction, with `problem`, the refusal of
/// the removal just sent, above it.
async fn undo_confirm(
    ctx: &Ctx,
    copy: &Held,
    form: &Form,
    problem: Option<Refused>,
) -> Response<Body> {
    let Some(asked @ Asked::File(index)) = asked_of(form) else {
        return not_found(Some(&ctx.user));
    };
    let sent = problem.is_some();
    let d = match drawing(ctx, copy, asked, Some("Remove a correction"), sent).await {
        Ok(d) => d,
        Err(refused) => return *refused,
    };
    let planned = correcting::plan(
        &ctx.app,
        &ctx.user,
        &subject_of(copy, asked, true),
        None,
        ctx.now,
        ctx.tmdb_wait,
    )
    .await;
    let confirm = Confirm {
        step: "undo",
        fields: vec![("file", index.to_string())],
        button: "Remove the correction",
        busy: REMOVING,
        nothing: [
            "This file has no correction to remove.",
            "This file has no correction to remove, so nothing was changed.",
        ],
    };
    d.confirming(planned, problem, confirm).await
}

/// `POST …/undo`: remove the correction the confirming screen was drawn for, as a change is made.
async fn remove_correction(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
    let Some(asked @ Asked::File(index)) = asked_of(form) else {
        return not_found(Some(&ctx.user));
    };
    let made = correcting::apply(
        &ctx.app,
        &ctx.user,
        &subject_of(copy, asked, true),
        None,
        form.get("drawn").unwrap_or_default(),
        ctx.now,
        ctx.tmdb_wait,
    )
    .await;
    match made {
        // A correction made with a whole title's goes with the others of that act (decision 3),
        // and the notice then covers every file it put back.
        Ok(plan) => match moved(&plan).as_slice() {
            moved @ [_, _, ..] => {
                let moved: Vec<String> = moved.iter().map(usize::to_string).collect();
                redirect(&format!(
                    "{}?did=undone&files={}",
                    copy_path(&copy.hash),
                    moved.join(",")
                ))
            }
            _ => redirect(&format!(
                "{}?did=undone&file={index}",
                copy_path(&copy.hash)
            )),
        },
        Err(refused) => match read_again(ctx, &copy.hash).await {
            Ok(now) => undo_confirm(ctx, &now, form, Some(refused)).await,
            Err(answer) => *answer,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::corrections::fixtures::correction;
    use crate::rd_client::{TorrentFile, TorrentInfo};
    use crate::store::{OwnedStatus, Store};
    use crate::test_loopback::{serve_fn_or_hold, Loopback, Reply};
    use crate::tmdb_client::TmdbClient;
    use crate::torrents::fixtures::{added_directly, beside, episode_file, film, film_file, show};
    use crate::torrents::{Files, Placement, TorrentRecord};
    use crate::ui::html::wording::{assert_wording, readable};
    use crate::ui::test_support::*;
    use crate::ui::title_search::{NO_NUMBER_MATCH, UNAVAILABLE};
    use crate::ui::UiService;
    use crate::users::Role;
    use crate::watchlist::{new_entry, EntryOrigin, ListChange};
    use hyper::StatusCode;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    const HASH: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const ID: &str = "abcdef0123456789";
    const GB: u64 = 1_000_000_000;
    const FOLDER: &str = "Skyfall.2012.1080p.BluRay";
    const MAIN: &str = "Skyfall.2012.1080p.BluRay/Skyfall.2012.1080p.BluRay.mkv";
    const SMALL: &str = "Skyfall.2012.1080p.BluRay/Skyfall.2012.720p.mkv";
    const SAMPLE: &str = "Skyfall.2012.1080p.BluRay/Sample/skyfall.sample.mkv";

    /// TMDB's answer to a request for `path`: Skyfall and Spectre, a film whose name holds markup,
    /// the shows Better Call Saul and Breaking Bad, the latter with its seasons 0 to 2, a search that finds Spectre and Breaking Bad whatever was typed, a find that
    /// knows no title for tt0000002, and a 404 for anything else.
    fn tmdb_answer(path: &str) -> Reply {
        let body = match path {
            "/find/tt0000002" => Some(
                r#"{"movie_results":[],"person_results":[],"tv_results":[],"tv_episode_results":[]}"#
                    .to_string(),
            ),
            "/movie/37724" => Some(
                r#"{"title":"Skyfall","release_date":"2012-10-25","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#.to_string(),
            ),
            "/movie/37724/external_ids" => Some(r#"{"imdb_id":"tt1074638"}"#.to_string()),
            "/movie/206647" => Some(
                r#"{"title":"Spectre","release_date":"2015-10-26","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#.to_string(),
            ),
            "/movie/206647/external_ids" => Some(r#"{"imdb_id":"tt2379713"}"#.to_string()),
            "/tv/1396" => Some(
                r#"{"name":"Breaking Bad","first_air_date":"2008-01-20","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#.to_string(),
            ),
            "/tv/1396/external_ids" => Some(r#"{"imdb_id":"tt0903747"}"#.to_string()),
            "/tv/60059" => Some(
                r#"{"name":"Better Call Saul","first_air_date":"2015-02-08","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#.to_string(),
            ),
            "/tv/60059/external_ids" => Some(r#"{"imdb_id":"tt3032476"}"#.to_string()),
            "/movie/999" => Some(
                r#"{"title":"Tom & <i>Jerry</i>","release_date":"2021-02-11","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#.to_string(),
            ),
            "/movie/999/external_ids" => Some(r#"{"imdb_id":"tt1361336"}"#.to_string()),
            "/search/movie" => Some(
                r#"{"results":[{"id":206647,"title":"Spectre","release_date":"2015-10-26"}],"total_pages":1,"total_results":1}"#.to_string(),
            ),
            "/search/tv" => Some(
                r#"{"results":[{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20"}],"total_pages":1,"total_results":1}"#.to_string(),
            ),
            _ => path
                .strip_prefix("/tv/1396/season/")
                .and_then(|n| n.parse::<u32>().ok())
                .and_then(|season| [(0, 3), (1, 7), (2, 13)].into_iter().find(|(n, _)| *n == season))
                .map(|(_, last)| {
                    let episodes: Vec<String> = (1..=last)
                        .map(|e| format!(r#"{{"episode_number":{e},"air_date":"2010-01-01"}}"#))
                        .collect();
                    format!(r#"{{"episodes":[{}]}}"#, episodes.join(","))
                }),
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

    struct Rig {
        ui: UiService,
        app: AppState,
        store: Store,
        admin: UserRecord,
        admin_token: String,
        member_token: String,
        /// While set, TMDB answers nothing.
        tmdb_down: Arc<AtomicBool>,
        /// How many requests TMDB was sent.
        tmdb_asked: Arc<AtomicUsize>,
        _tmdb: Loopback,
    }

    /// A UI after setup over a TMDB that answers as [`tmdb_answer`] says, with an admin, Ada, and a
    /// member, Sam, each signed in.
    async fn rig() -> Rig {
        rig_with(before_setup(None).await).await
    }

    /// The [`rig`] over the UI `f`, such as one on a store whose writes can be made to fail.
    async fn rig_with(f: BeforeSetup) -> Rig {
        crate::tasks::test_support::finish_setup(&f.store).await;
        let down = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicUsize::new(0));
        let (held, counted) = (down.clone(), asked.clone());
        let tmdb = serve_fn_or_hold(move |request| {
            counted.fetch_add(1, Ordering::SeqCst);
            (!held.load(Ordering::SeqCst)).then(|| tmdb_answer(&path_of(request)))
        })
        .await;
        let mut app = f.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        let admin = person(&f.store, "Ada", Role::Admin).await;
        let member = person(&f.store, "Sam", Role::User).await;
        let admin_token = session(&f.store, &admin).await;
        let member_token = session(&f.store, &member).await;
        Rig {
            ui: UiService::new(app.clone()).with_tmdb_wait(Duration::from_secs(5)),
            app,
            store: f.store,
            admin,
            admin_token,
            member_token,
            tmdb_down: down,
            tmdb_asked: asked,
            _tmdb: tmdb,
        }
    }

    impl Rig {
        async fn get_as(&self, token: &str, path: &str) -> (StatusCode, String) {
            let resp = self.ui.handle(signed(get(path), token)).await;
            let status = resp.status();
            (status, body_text(resp).await)
        }

        async fn page(&self, path: &str) -> (StatusCode, String) {
            self.get_as(&self.admin_token, path).await
        }

        async fn post_as(&self, token: &str, path: &str, form: &str) -> hyper::Response<Body> {
            self.ui.handle(signed(post(path, form), token)).await
        }
    }

    fn skyfall() -> crate::torrents::HeldTitle {
        film(37724, "Skyfall", "2012")
    }

    /// Skyfall's copy, added at the debrid service directly: the film, and a smaller stream of it
    /// beside it.
    fn skyfall_copy() -> TorrentRecord {
        added_directly(
            vec![skyfall()],
            vec![
                film_file(MAIN, 8 * GB, 37724),
                beside(SMALL, 2 * GB, crate::scraper::MediaKind::Movie, 37724),
            ],
        )
    }

    /// The debrid service's listing of Skyfall's copy: its two video files, a sample and an NFO.
    fn skyfall_listing() -> TorrentInfo {
        let file = |id: u32, path: &str, bytes: u64| TorrentFile {
            id,
            path: path.to_string(),
            bytes,
            selected: 1,
        };
        TorrentInfo {
            id: "listed-1".into(),
            filename: FOLDER.into(),
            hash: HASH.into(),
            bytes: 10 * GB + 50_000_000 + 4_000,
            status: "downloaded".into(),
            files: vec![
                file(1, MAIN, 8 * GB),
                file(2, SMALL, 2 * GB),
                file(3, SAMPLE, 50_000_000),
                file(4, "Skyfall.2012.1080p.BluRay/Skyfall.nfo", 4_000),
            ],
            ..Default::default()
        }
    }

    async fn hold(store: &Store, hash: &str, record: TorrentRecord, listing: Option<TorrentInfo>) {
        store.put_torrent(hash.into(), record).await.unwrap();
        if let Some(listing) = listing {
            store
                .put_infos(vec![(listing.id.clone(), listing)])
                .await
                .unwrap();
        }
    }

    async fn skyfall_held(store: &Store) {
        hold(store, HASH, skyfall_copy(), Some(skyfall_listing())).await;
    }

    /// The copy's page, in the words the pages keep to, with neither a hash nor an IMDB id in it.
    fn reads_as_a_copy_page_should(body: &str) {
        assert!(!body.contains(HASH), "{body}");
        assert!(!body.contains(&HASH.to_uppercase()), "{body}");
        assert!(!body.contains("tt1074638"), "{body}");
        let text = readable(body);
        assert!(!text.contains("37724"), "{text}");
        assert_wording(body);
    }

    /// The page's own content, without the bar, whose form signs out.
    fn main_of(body: &str) -> &str {
        let start = body.find("<main>").expect("a main");
        let end = body.find("</main>").expect("the end of main");
        &body[start..end]
    }

    /// How often `needle` is in the page's own content.
    fn count(body: &str, needle: &str) -> usize {
        main_of(body).matches(needle).count()
    }

    // ── who may see it ─────────────────────────────────────────────────────

    /// Rule 31: a member is refused the page and each of its addresses, GET and POST, as the Users
    /// page refuses them, whether or not a copy has the id.
    #[tokio::test]
    async fn a_member_is_refused_the_page_and_every_address_of_it() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        for path in [
            format!("/ui/copy/{ID}"),
            format!("/ui/copy/{ID}/change?file=0"),
            format!("/ui/copy/{ID}/change?file=0&to=m.206647"),
            format!("/ui/copy/{ID}/undo?file=0"),
            "/ui/copy/0000000000000000".to_string(),
        ] {
            let (status, body) = r.get_as(&r.member_token, &path).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            assert!(body.contains("<h1>Admins only</h1>"), "{path}: {body}");
            assert!(!body.contains(FOLDER), "{path}: {body}");
        }
        for path in [
            format!("/ui/copy/{ID}/change"),
            format!("/ui/copy/{ID}/undo"),
        ] {
            let resp = r
                .post_as(
                    &r.member_token,
                    &path,
                    "file=0&to=none&drawn=0000000000000000",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            assert!(body_text(resp).await.contains("Admins only"), "{path}");
        }
        // Nothing was changed.
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
    }

    /// Decision 15: an id no copy has, an id two copies share, and anything but the first 16
    /// characters of a hash, are not found.
    #[tokio::test]
    async fn an_id_no_copy_has_or_two_copies_share_is_not_found() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (status, _) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(status, StatusCode::OK);
        for path in [
            "/ui/copy/0000000000000000".to_string(),
            format!("/ui/copy/{HASH}"),
            format!("/ui/copy/{}", &ID[..15]),
            format!("/ui/copy/{}", ID.to_uppercase()),
            format!("/ui/copy/{ID}/elsewhere"),
        ] {
            let (status, _) = r.page(&path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
        // A second copy whose hash starts as the first's: neither id names one copy.
        let twin = format!("{ID}ffffffffffffffffffffffff");
        hold(&r.store, &twin, skyfall_copy(), None).await;
        for path in [
            format!("/ui/copy/{ID}"),
            format!("/ui/copy/{ID}/change?file=0"),
        ] {
            let (status, _) = r.page(&path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    // ── what the page says ─────────────────────────────────────────────────

    /// Rules 32 and 33, ruling 11: the page names the copy as the debrid service does, says how it
    /// arrived, how many files it has and their size, and lists each file with its size and what
    /// DMM shows it as. Each video file has "Change" and "Not a film or an episode", and so has each
    /// title the copy holds; a file DMM does not treat as a video is listed with its size alone.
    #[tokio::test]
    async fn the_page_says_what_the_copy_is_and_what_each_file_is_shown_as() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (status, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&format!("<h1>{FOLDER}</h1>")), "{body}");
        let text = readable(&body);
        assert!(text.contains("Added at the debrid service."), "{text}");
        assert!(text.contains("4 files, 10.1 GB."), "{text}");
        for (name, size) in [
            ("Skyfall.2012.1080p.BluRay.mkv", "8 GB"),
            ("Skyfall.2012.720p.mkv", "2 GB"),
            ("skyfall.sample.mkv", "50 MB"),
            ("Skyfall.nfo", "4 KB"),
        ] {
            assert!(body.contains(name), "{name}: {body}");
            assert!(text.contains(size), "{size}: {text}");
        }
        assert!(text.contains("Shown as: the film Skyfall (2012)"), "{text}");
        assert!(
            text.contains("Shown as: a file beside Skyfall (2012)"),
            "{text}"
        );
        assert_eq!(
            text.matches("DMM does not show this file.").count(),
            2,
            "{text}"
        );
        // One "Change" and one "Not a film or an episode" for each video file and for the title.
        let base = format!("/ui/copy/{ID}/change");
        for (href, words) in [
            (format!("{base}?file=0"), "Change"),
            (
                format!("{base}?file=0&amp;to=none"),
                "Not a film or an episode",
            ),
            (format!("{base}?file=1"), "Change"),
            (
                format!("{base}?file=1&amp;to=none"),
                "Not a film or an episode",
            ),
            (format!("{base}?title=m.37724"), "Change"),
            (
                format!("{base}?title=m.37724&amp;to=none"),
                "Not a film or an episode",
            ),
        ] {
            assert!(
                body.contains(&format!(r#"<a href="{href}">{words}</a>"#)),
                "{href}: {body}"
            );
        }
        assert_eq!(count(&body, ">Change</a>"), 3, "{body}");
        assert_eq!(count(&body, ">Not a film or an episode</a>"), 3, "{body}");
        assert!(text.contains("Skyfall (2012), a film"), "{text}");
        assert!(!body.contains("Remove this correction"), "{body}");
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 33: a corrected file says who corrected it, when, and what it was shown as before, and
    /// offers to remove the correction.
    #[tokio::test]
    async fn a_corrected_file_says_who_corrected_it_and_what_it_was() {
        let r = rig().await;
        let mut record = skyfall_copy();
        let Files::Read(files) = &mut record.files else {
            unreachable!()
        };
        files[1].placement = Placement::Nothing { beside: None };
        hold(&r.store, HASH, record, Some(skyfall_listing())).await;
        let mut made = correction(
            SMALL,
            2 * GB,
            Placement::Nothing {
                beside: Some(crate::torrents::TitleRef {
                    kind: crate::scraper::MediaKind::Movie,
                    tmdb_id: 37724,
                }),
            },
            Placement::Nothing { beside: None },
        );
        made.by = r.admin.id.clone();
        made.by_name = "Ada".into();
        made.at = 1_765_000_000;
        r.store
            .put_corrections(HASH.into(), vec![made])
            .await
            .unwrap();
        let (_, body) = r.page(&format!("/ui/copy/{ID}")).await;
        let text = readable(&body);
        // The library still shows the file beside the film (rule 11).
        assert!(
            text.contains("Shown as: a file beside Skyfall (2012)"),
            "{text}"
        );
        let date = crate::ui::model::short_date(1_765_000_000);
        assert!(
            text.contains(&format!(
                "Corrected by Ada on {date}. Before: a file beside Skyfall (2012)."
            )),
            "{text}"
        );
        assert!(
            body.contains(&format!(
                r#"<a href="/ui/copy/{ID}/undo?file=1">Remove this correction</a>"#
            )),
            "{body}"
        );
        assert_eq!(count(&body, "Remove this correction"), 1, "{body}");
        // A file DMM shows as nothing already is offered no change to nothing, which would change
        // nothing; it can still be changed to a title.
        assert!(
            !body.contains(&format!("/ui/copy/{ID}/change?file=1&amp;to=none")),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                r#"<a href="/ui/copy/{ID}/change?file=1">Change</a>"#
            )),
            "{body}"
        );
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 18 and ruling 9: a copy DMM is still checking, one whose files it has not read, and one
    /// whose corrections cannot be read each say why, and offer no change.
    #[tokio::test]
    async fn a_copy_that_cannot_be_changed_yet_says_why_and_offers_no_change() {
        let r = rig().await;
        let checking = TorrentRecord {
            status: OwnedStatus::Pending,
            ..skyfall_copy()
        };
        let unread = TorrentRecord {
            files: Files::Unread {
                episodes: Vec::new(),
                quality: None,
            },
            ..skyfall_copy()
        };
        for (record, sentence, broken_row) in [
            (
                checking,
                "DMM is still checking this copy. It can be changed once the check is done.",
                false,
            ),
            (unread, "DMM has not read this copy's files yet.", false),
            // No change was tried, so the sentence says only that none can be made now.
            (
                skyfall_copy(),
                "Something DMM needs to read for this copy could not be read, so it cannot be changed now.",
                true,
            ),
        ] {
            r.store.put_corrections(HASH.into(), Vec::new()).await.unwrap();
            hold(&r.store, HASH, record, Some(skyfall_listing())).await;
            if broken_row {
                r.store.put_raw_row("corrections", HASH, b"not a correction");
            }
            let (status, body) = r.page(&format!("/ui/copy/{ID}")).await;
            assert_eq!(status, StatusCode::OK, "{sentence}");
            assert!(readable(&body).contains(sentence), "{sentence}: {body}");
            // In the problem colour, as `docs/modules/ui.md` says.
            assert!(
                body.contains(&format!(r#"<p class="problem">{sentence}</p>"#)),
                "{sentence}: {body}"
            );
            assert!(!body.contains("/change"), "{sentence}: {body}");
            assert!(!body.contains("/undo"), "{sentence}: {body}");
            // The files are still listed, each with its size.
            assert!(body.contains("Skyfall.2012.720p.mkv"), "{body}");
            reads_as_a_copy_page_should(&body);
        }
    }

    // ── what each file holds ───────────────────────────────────────────────

    mod languages {
        use super::*;

        /// The hash of a pack of Breaking Bad's first season, and the id of its page.
        const PACK: &str = "bbbbbbbbbbbbbbbb0123456789abcdef01234567";
        const PACK_ID: &str = "bbbbbbbbbbbbbbbb";
        /// A file of the pack that is shown beside the show.
        const MAKING_OF: &str = "Breaking.Bad.S01.1080p/Breaking.Bad.Making.Of.mkv";

        /// The path of the pack's file of S01E0`e`.
        fn pack_file(e: u32) -> String {
            format!("Breaking.Bad.S01.1080p/Breaking.Bad.S01E0{e}.1080p.mkv")
        }

        /// Put in the library a pack of Breaking Bad's first four episodes, added at the debrid
        /// service, with a making-of beside them. The show's languages are fetched: it is made in
        /// English. DMM read that S01E01 has English sound and subtitles, S01E02 Russian sound and
        /// English subtitles, S01E03 English sound and no subtitles, and the making-of Russian
        /// sound; S01E04 is not read yet.
        async fn pack_held(store: &Store) {
            use crate::languages::fixtures::{in_english, mkv};
            let mut files: Vec<FileRecord> = (1..=4)
                .map(|e| episode_file(&pack_file(e), GB, 1396, &[(1, e)]))
                .collect();
            files.push(beside(MAKING_OF, GB, MediaKind::Series, 1396));
            let titles = vec![in_english(show(1396, "Breaking Bad", "2008"))];
            hold(store, PACK, added_directly(titles, files), None).await;
            // The debrid service lists it, as the last scan stored it.
            let mut paths: Vec<String> = (1..=4).map(pack_file).collect();
            paths.push(MAKING_OF.to_string());
            list(store, PACK, &paths).await;
            let read: [(String, &[&str], &[&str]); 4] = [
                (pack_file(1), &["eng"], &["eng"]),
                (pack_file(2), &["rus"], &["eng"]),
                (pack_file(3), &["eng"], &[]),
                (MAKING_OF.to_string(), &["rus"], &[]),
            ];
            for (path, sound, subtitles) in read {
                store
                    .put_reading(PACK.into(), path, GB, mkv(sound, subtitles).into(), 1)
                    .await
                    .unwrap();
            }
        }

        /// Set the subtitle language to English, and the upgrade engine on or off.
        fn set_languages(r: &Rig, engine_on: bool) {
            let mut config = (*r.app.config.get()).clone();
            config.acquisition.prefs.subtitle = crate::config::SubReq::Lang("en".into());
            config.upgrade.interval_secs = if engine_on { 86_400 } else { 0 };
            r.app.config.set(config);
        }

        /// The block of lines of the file named `name` on a copy's page, as a person reads it.
        fn file_block(body: &str, name: &str) -> String {
            let start = body
                .find(&format!(">{name}<"))
                .unwrap_or_else(|| panic!("{name}: {body}"));
            let end = start
                + body[start..]
                    .find("</li>")
                    .expect("the end of the file's block");
            readable(&body[start..end])
        }

        const WRONG_SOUND: &str =
            "Its sound is not in the language set. DMM replaces it when it finds a better release.";
        const NO_SUBTITLES: &str = "It has no subtitles in the language set. DMM replaces it \
            when it finds one that has them, with as many points and no worse a source.";
        const NOT_CHECKED: &str = "DMM has not checked its languages yet.";

        /// Rule 39: the languages each sound and subtitle track states, each once and in the order
        /// of the tracks, however the file writes its code.
        #[test]
        fn the_line_names_each_language_once() {
            use crate::languages::fixtures::reading;
            for (sound, subtitles, said) in [
                (
                    &["eng", "rus", "eng"][..],
                    &["eng", "en"][..],
                    "Sound: English, Russian. Subtitles: English.",
                ),
                (
                    &["fra", "fre", "fr"],
                    &["ger", "deu", "eng"],
                    "Sound: French. Subtitles: German, English.",
                ),
                (&["jpn"], &["ENG"], "Sound: Japanese. Subtitles: English."),
            ] {
                assert_eq!(languages_line(&reading(sound, subtitles)), said);
            }
        }

        /// A commentary is named as one, apart from the sound of the film in the same language.
        #[test]
        fn the_line_names_a_commentary() {
            use crate::languages::fixtures::reading;
            for (sound, said) in [
                (
                    &["eng", "eng commentary", "eng commentary", "rus"][..],
                    "Sound: English, English (commentary), Russian. No subtitles.",
                ),
                (
                    &["rus", "? commentary"],
                    "Sound: Russian, not stated (commentary). No subtitles.",
                ),
            ] {
                assert_eq!(languages_line(&reading(sound, &[])), said);
            }
        }

        /// The line of the points says which sound track counts of those the film can be watched
        /// by, so one track beside its commentary is the only one.
        #[tokio::test]
        async fn no_commentary_is_among_the_tracks_that_can_count() {
            let read = |sound: &[&str]| crate::probe::Probed {
                tracks: crate::languages::fixtures::mkv(sound, &["eng"]),
                video: crate::probe::Video {
                    codec: Some(crate::points::Codec::H264),
                    picture: Some(crate::points::Picture::Sdr),
                    ..Default::default()
                },
            };
            let one = "Pack/One.S01E01.mkv";
            let two = "Pack/Two.S01E02.mkv";
            let files = [
                (one, bluray(), Some(read(&["eng", "eng commentary"]))),
                (two, bluray(), Some(read(&["eng", "eng commentary", "rus"]))),
            ];
            let body = scored_pack_read_as(&files, |_| {}).await;
            let scored = with_no_sound("1080p, BluRay, H.264, SDR: 1,140 points.");
            assert_eq!(kinds_of(&body, one), Some(scored.clone()));
            let counts = format!("{scored} DMM counts its English sound track.");
            assert_eq!(kinds_of(&body, two), Some(counts));
            let block = file_block(&body, one);
            assert!(
                block.contains("Sound: English, English (commentary). Subtitles: English."),
                "{block}"
            );
            assert_wording(&body);
        }

        /// Rule 39 and ruling G: a track with no language, one the probe assumes is English, and
        /// one whose tag names no one language are "not stated", once.
        #[test]
        fn an_assumed_language_is_not_stated() {
            use crate::languages::fixtures::reading;
            for (sound, subtitles, said) in [
                (
                    &["eng*", "?"][..],
                    &["und"][..],
                    "Sound: not stated. Subtitles: not stated.",
                ),
                (
                    &["rus", "eng*"],
                    &["eng"],
                    "Sound: Russian, not stated. Subtitles: English.",
                ),
                (
                    &["mul", "zxx", "mis"],
                    &["?", "eng"],
                    "Sound: not stated. Subtitles: not stated, English.",
                ),
            ] {
                assert_eq!(languages_line(&reading(sound, subtitles)), said);
            }
        }

        /// Rule 39: a file with no subtitle track says "No subtitles.", one with no sound track
        /// "No sound.", and one whose tracks could not be read at all says that DMM could not read
        /// them.
        #[test]
        fn a_file_with_no_subtitles_says_so() {
            use crate::languages::fixtures::reading;
            assert_eq!(
                languages_line(&reading(&["eng"], &[])),
                "Sound: English. No subtitles."
            );
            assert_eq!(
                languages_line(&reading(&[], &["eng"])),
                "No sound. Subtitles: English."
            );
            let unparsed = Reading {
                tracks: Vec::new(),
                ..reading(&[], &[])
            };
            assert_eq!(
                languages_line(&unparsed),
                "DMM could not read its languages."
            );
        }

        /// A language with no English name on the pages is shown as its code, in capitals.
        #[test]
        fn a_code_without_a_name_is_shown_in_capitals() {
            use crate::languages::fixtures::reading;
            assert_eq!(
                languages_line(&reading(&["haw", "eng"], &["qaa"])),
                "Sound: HAW, English. Subtitles: QAA."
            );
        }

        /// A language whose code has two three-letter forms, one for libraries and one for
        /// terminology, has its name under both.
        #[test]
        fn both_forms_of_a_code_name_the_language() {
            use crate::ui::pages::releases::language_name;
            for (b, t) in [
                ("alb", "sqi"),
                ("arm", "hye"),
                ("baq", "eus"),
                ("bur", "mya"),
                ("chi", "zho"),
                ("cze", "ces"),
                ("dut", "nld"),
                ("fre", "fra"),
                ("geo", "kat"),
                ("ger", "deu"),
                ("gre", "ell"),
                ("ice", "isl"),
                ("mac", "mkd"),
                ("may", "msa"),
                ("per", "fas"),
                ("rum", "ron"),
                ("slo", "slk"),
                ("wel", "cym"),
            ] {
                assert!(language_name(b).is_some(), "{b}");
                assert_eq!(language_name(b), language_name(t), "{b} {t}");
                assert_eq!(to_iso639_2(t), b, "{t}");
            }
        }

        /// The common languages a file's tracks name have their English names, whichever of a
        /// code's two forms, or its two-letter one, the file writes.
        #[test]
        fn common_languages_have_their_names() {
            use crate::languages::fixtures::reading;
            for (sound, subtitles, said) in [
                (
                    &["ron", "rum", "ro"][..],
                    &["hrv", "srp", "per", "fas"][..],
                    "Sound: Romanian. Subtitles: Croatian, Serbian, Persian.",
                ),
                (
                    &["yue", "cmn", "zho"],
                    &["may", "msa", "ind", "tgl", "fil"],
                    "Sound: Cantonese, Mandarin, Chinese. Subtitles: Malay, Indonesian, Tagalog, \
                     Filipino.",
                ),
                (
                    &["est", "lav", "lit", "ice", "isl"],
                    &["cat", "baq", "eus", "glg", "slo", "slk", "slv", "bul"],
                    "Sound: Estonian, Latvian, Lithuanian, Icelandic. Subtitles: Catalan, Basque, \
                     Galician, Slovak, Slovenian, Bulgarian.",
                ),
                (
                    &["ukr", "heb", "tha", "vie"],
                    &["tam", "tel", "ben"],
                    "Sound: Ukrainian, Hebrew, Thai, Vietnamese. Subtitles: Tamil, Telugu, \
                     Bengali.",
                ),
            ] {
                assert_eq!(languages_line(&reading(sound, subtitles)), said);
            }
        }

        /// Rules 39 and 40: a file with the wrong sound, and one without the wanted subtitles, say
        /// what DMM does about it; a file due a read says it was not checked yet; any other says
        /// nothing.
        #[test]
        fn each_standing_has_its_sentence() {
            for (standing, said) in [
                (Standing::WrongSound, Some(WRONG_SOUND)),
                (Standing::Unchecked(Why::Subtitles), Some(NO_SUBTITLES)),
                (Standing::Due, Some(NOT_CHECKED)),
                (Standing::Passed { stated: true }, None),
                (Standing::Passed { stated: false }, None),
                (Standing::Unchecked(Why::AssumedSound), None),
                (Standing::Unchecked(Why::Tracks), None),
                (Standing::Unchecked(Why::LanguageUnknown), None),
                (Standing::Kept, None),
                (Standing::Unjudged, None),
            ] {
                assert_eq!(standing_line(standing, true, false), said, "{standing:?}");
                // That it is ruled out changes only what is asked of a release with the subtitles.
                if said != Some(NO_SUBTITLES) {
                    assert_eq!(standing_line(standing, true, true), said, "{standing:?}");
                }
            }
        }

        /// Rule 40: with the upgrade engine off, nothing replaces a failing file, so its sentence
        /// stops after saying what is wrong.
        #[tokio::test]
        async fn with_the_engine_off_nothing_is_promised() {
            for (standing, said) in [
                (
                    Standing::WrongSound,
                    Some("Its sound is not in the language set."),
                ),
                (
                    Standing::Unchecked(Why::Subtitles),
                    Some("It has no subtitles in the language set."),
                ),
                (Standing::Due, Some(NOT_CHECKED)),
                (Standing::Passed { stated: true }, None),
                (Standing::Kept, None),
            ] {
                for ruled_out in [false, true] {
                    let line = standing_line(standing, false, ruled_out);
                    assert_eq!(line, said, "{standing:?} {ruled_out}");
                }
            }

            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, false);
            let (status, body) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
            assert_eq!(status, StatusCode::OK);
            let wrong = file_block(&body, &pack_file(2));
            assert!(
                wrong.contains("Its sound is not in the language set."),
                "{wrong}"
            );
            let bare = file_block(&body, &pack_file(3));
            assert!(
                bare.contains("It has no subtitles in the language set."),
                "{bare}"
            );
            assert!(!main_of(&body).contains("DMM replaces it"), "{body}");
            assert_wording(&body);
        }

        /// Rules 39 and 40: under each film or episode file the page says what languages DMM read
        /// in it, and, for a file that fails the check or is not read yet, one more sentence.
        #[tokio::test]
        async fn each_file_says_what_languages_it_has() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            let (status, body) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
            assert_eq!(status, StatusCode::OK);
            for (e, says, adds) in [
                (1, Some("Sound: English. Subtitles: English."), None),
                (
                    2,
                    Some("Sound: Russian. Subtitles: English."),
                    Some(WRONG_SOUND),
                ),
                (3, Some("Sound: English. No subtitles."), Some(NO_SUBTITLES)),
                (4, None, Some(NOT_CHECKED)),
            ] {
                let block = file_block(&body, &pack_file(e));
                let lines = [says, adds];
                for line in lines.iter().flatten() {
                    assert!(block.contains(line), "S01E0{e}: {line}: {block}");
                }
                if says.is_none() {
                    assert!(!block.contains("Sound"), "S01E0{e}: {block}");
                }
                for other in [WRONG_SOUND, NO_SUBTITLES, NOT_CHECKED] {
                    if adds != Some(other) {
                        assert!(!block.contains(other), "S01E0{e}: {other}: {block}");
                    }
                }
            }
            // Each line stands under the file's "Shown as" line, as a line of its own.
            assert!(
                body.contains(r#"<p class="languages">Sound: Russian. Subtitles: English.</p>"#),
                "{body}"
            );
            assert!(
                body.contains(&format!(r#"<p class="languages">{WRONG_SOUND}</p>"#)),
                "{body}"
            );
            let block = file_block(&body, &pack_file(1));
            assert!(
                block.find("Shown as") < block.find("Sound: English"),
                "{block}"
            );
            assert_wording(&body);
        }

        /// Rule 39 speaks of film and episode files: a file DMM shows beside a title says nothing
        /// of its languages, whatever was read of it.
        #[tokio::test]
        async fn a_file_placed_on_nothing_has_no_line() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            let (_, body) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
            let block = file_block(&body, MAKING_OF);
            assert!(block.contains("Shown as: a file beside"), "{block}");
            for said in ["Sound", "Russian", "subtitles", NOT_CHECKED, "language set"] {
                assert!(!block.contains(said), "{said}: {block}");
            }
        }

        /// Rule 11: while the stored readings or the decisions to keep a file cannot be read, the
        /// page is drawn as before, with its files and their links, and says in the problem colour
        /// that the languages could not be read in place of any file's languages.
        #[tokio::test]
        async fn readings_that_cannot_be_read_leave_the_page_whole() {
            for table in ["file_languages", "kept_files"] {
                let r = rig().await;
                pack_held(&r.store).await;
                set_languages(&r, true);
                r.store.make_json_table_unreadable(table);
                let (status, body) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
                assert_eq!(status, StatusCode::OK, "{table}");
                let text = readable(&body);
                assert!(
                    text.contains("Shown as: S01E02 of Breaking Bad (2008)"),
                    "{table}: {text}"
                );
                assert!(
                    body.contains(&format!("/ui/copy/{PACK_ID}/change?file=1")),
                    "{table}: {body}"
                );
                let said = "The languages of this copy's files could not be read.";
                assert!(
                    body.contains(&format!(r#"<p class="problem">{said}</p>"#)),
                    "{table}: {body}"
                );
                for said in ["Sound:", NOT_CHECKED, "language set"] {
                    assert!(!text.contains(said), "{table}: {said}: {text}");
                }
                assert_wording(&body);
            }
        }

        // ── each file's kinds and points (rule 33 of the points design) ───────

        /// The page of a pack of Breaking Bad whose files are `files`, one for each episode: a path,
        /// the quality its names gave, and what DMM read of its picture, `None` for a file it has
        /// not read. The points are DMM's own as `set` leaves them.
        async fn scored_pack(
            files: &[(
                &str,
                crate::release::QualitySummary,
                Option<crate::probe::Video>,
            )],
            set: impl FnOnce(&mut crate::points::Points),
        ) -> String {
            let tracks = || crate::languages::fixtures::mkv(&["eng"], &["eng"]);
            let read = |video: crate::probe::Video| crate::probe::Probed {
                tracks: tracks(),
                video,
            };
            let files: Vec<_> = (files.iter())
                .map(|(path, quality, video)| (*path, quality.clone(), video.map(read)))
                .collect();
            scored_pack_read_as(&files, set).await
        }

        /// [`scored_pack`] of files each with all that DMM read of it.
        async fn scored_pack_read_as(
            files: &[(
                &str,
                crate::release::QualitySummary,
                Option<crate::probe::Probed>,
            )],
            set: impl FnOnce(&mut crate::points::Points),
        ) -> String {
            scored_pack_with_rows(files, set, &[]).await
        }

        /// [`scored_pack_read_as`], with `rows`, each a path and the reading an older build stored
        /// of it.
        async fn scored_pack_with_rows(
            files: &[(
                &str,
                crate::release::QualitySummary,
                Option<crate::probe::Probed>,
            )],
            set: impl FnOnce(&mut crate::points::Points),
            rows: &[(&str, &str)],
        ) -> String {
            use crate::languages::fixtures::in_english;
            let r = rig().await;
            set_languages(&r, true);
            let mut config = (*r.app.config.get()).clone();
            set(&mut config.acquisition.prefs.points);
            r.app.config.set(config);
            let records = (1..)
                .zip(files)
                .map(|(e, (path, quality, _))| FileRecord {
                    quality: Some(quality.clone()),
                    ..episode_file(path, GB, 1396, &[(1, e)])
                })
                .collect();
            let titles = vec![in_english(show(1396, "Breaking Bad", "2008"))];
            hold(&r.store, PACK, added_directly(titles, records), None).await;
            for (path, _, read) in files {
                let Some(read) = read.clone() else { continue };
                r.store
                    .put_reading(PACK.into(), path.to_string(), GB, read, 1)
                    .await
                    .unwrap();
            }
            for (path, row) in rows {
                let key = format!("{PACK}|{path}");
                r.store.put_raw_row("file_languages", &key, row.as_bytes());
            }
            copy_page_of(&r, PACK_ID).await
        }

        /// Rules 40 and 42 of the points design: 99f926c read a file for its picture and not for its
        /// sound. Its line says that the sound is not read yet where the name gives none, and where
        /// the name gives it, that it is the name's and that DMM has yet to read it.
        #[tokio::test]
        async fn a_file_not_read_for_its_sound_says_so() {
            const ROW: &str = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"eng"},{"kind":"Audio","language":"rus"}],"video":{"codec":"H264","picture":"Sdr","width":0,"height":0}}"#;
            const YET: &str = "DMM has not read the format of its sound yet.";
            let cases = [
                (
                    "Pack/One.S01E01.mkv",
                    "1080p, BluRay, H.264, SDR, sound not read yet, channels not read yet: 1,140 points.".to_string(),
                ),
                (
                    "Pack/Two.S01E02.TrueHD.7.1.mkv",
                    format!("1080p, BluRay, H.264, SDR, TrueHD, 7.1: 1,140 points. Its sound and channels by its name only. {YET}"),
                ),
                (
                    "Pack/Three.S01E03.DTS.mkv",
                    format!("1080p, BluRay, H.264, SDR, DTS, channels not read yet: 1,140 points. Its sound by its name only. {YET}"),
                ),
            ];
            let files = cases.each_ref().map(|(path, _)| (*path, bluray(), None));
            let rows = cases.each_ref().map(|(path, _)| (*path, ROW));
            // Whether or not the points weigh the sound.
            for truehd in [0, 1] {
                let set = |points: &mut crate::points::Points| points.dts_x.points = truehd;
                let body = scored_pack_with_rows(&files, set, &rows).await;
                for (path, said) in &cases {
                    assert_eq!(kinds_of(&body, path).as_ref(), Some(said), "{path}");
                }
                assert_wording(&body);
            }
        }

        /// A file read before DMM read whether DD+ is Atmos says that this is still to come, whatever
        /// its name says, and one with another sound says nothing of it.
        #[tokio::test]
        async fn a_file_not_read_for_atmos_says_so() {
            let row = |format: &str| {
                format!(
                    r#"{{"at":5,"bytes":9,"tracks":[{{"kind":"Audio","language":"eng","format":"{format}","channels":6}}],"video":{{"codec":"H264","picture":"Sdr","width":0,"height":0}},"sound_read":true}}"#
                )
            };
            const YET: &str = "DMM has not read yet whether its DD+ is Atmos.";
            let cases = [
                (
                    "Pack/One.S01E01.mkv",
                    row("DdPlus"),
                    format!("1080p, BluRay, H.264, SDR, DD+, 5.1: 1,140 points. {YET}"),
                ),
                (
                    "Pack/Two.S01E02.DDP5.1.Atmos.mkv",
                    row("DdPlus"),
                    format!("1080p, BluRay, H.264, SDR, DD+ Atmos, 5.1: 1,140 points. From the file itself, but the Atmos of its sound from its name only. {YET}"),
                ),
                (
                    "Pack/Three.S01E03.mkv",
                    row("Aac"),
                    "1080p, BluRay, H.264, SDR, AAC, 5.1: 1,140 points.".to_string(),
                ),
            ];
            let files = cases.each_ref().map(|(path, ..)| (*path, bluray(), None));
            let rows = cases.each_ref().map(|(path, row, _)| (*path, row.as_str()));
            let body = scored_pack_with_rows(&files, |_| {}, &rows).await;
            for (path, _, said) in &cases {
                assert_eq!(kinds_of(&body, path).as_ref(), Some(said), "{path}");
            }
            assert_wording(&body);
        }

        /// A file known to have no sound track says "No sound." and nothing more of a sound: not that
        /// one is still to be read, while the file waits for its second read, nor that it states
        /// none. A sound its name gives has points, so the line still shows it as the name's.
        #[tokio::test]
        async fn a_file_with_no_sound_track_says_only_that() {
            const ROW: &str = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Subtitle","language":"eng"}],"video":{"codec":"H264","picture":"Sdr","width":0,"height":0}}"#;
            let read = crate::probe::Probed {
                tracks: crate::languages::fixtures::mkv(&[], &["eng"]),
                video: crate::probe::Video {
                    codec: Some(crate::points::Codec::H264),
                    picture: Some(crate::points::Picture::Sdr),
                    ..Default::default()
                },
            };
            const UNNAMED: &str = "1080p, BluRay, H.264, SDR: 1,140 points.";
            const NAMED: &str = "1080p, BluRay, H.264, SDR, DTS, 5.1: 1,140 points. Its sound and \
                                 channels by its name only.";
            let cases = [
                ("Pack/One.S01E01.mkv", UNNAMED, None),
                ("Pack/Two.S01E02.DTS.5.1.mkv", NAMED, None),
                ("Pack/Three.S01E03.mkv", UNNAMED, Some(read.clone())),
                ("Pack/Four.S01E04.DTS.5.1.mkv", NAMED, Some(read)),
            ];
            let files = cases
                .each_ref()
                .map(|(path, _, read)| (*path, bluray(), read.clone()));
            let rows = [(cases[0].0, ROW), (cases[1].0, ROW)];
            let body = scored_pack_with_rows(&files, |_| {}, &rows).await;
            for (path, said, _) in &cases {
                assert_eq!(kinds_of(&body, path).as_deref(), Some(*said), "{path}");
            }
            let none = body.matches("No sound. Subtitles: English.").count();
            assert_eq!(none, cases.len(), "{body}");
            assert_wording(&body);
        }

        /// `said`, the line of a file whose sound neither it nor its names state, given without that.
        fn with_no_sound(said: &str) -> String {
            said.replacen(": ", ", sound not stated, channels not stated: ", 1)
        }

        /// Rules 38 and 42 of the points design: the line of a file names the sound and the channels
        /// of the track that counts, and says which of the two came from its name only, and that
        /// Atmos, DTS:X or DTS-HD MA did. Of several sound tracks it says which one counted.
        #[tokio::test]
        async fn a_file_says_its_sound_and_its_channels() {
            use crate::points::{Channels, Codec, Picture, Sound};
            let heard = |tracks: &[(&str, Option<Sound>, Option<u32>)], codec| {
                let languages: Vec<&str> = tracks.iter().map(|(language, ..)| *language).collect();
                let mut read = crate::languages::fixtures::mkv(&languages, &["eng"]);
                for (track, (_, format, channels)) in read.iter_mut().zip(tracks) {
                    (track.format, track.channels) = (*format, *channels);
                }
                let video = crate::probe::Video {
                    codec,
                    picture: Some(Picture::Sdr),
                    ..Default::default()
                };
                Some(crate::probe::Probed {
                    tracks: read,
                    video,
                })
            };
            let named = |sound, channels| crate::release::QualitySummary {
                sound: Some(sound),
                channels: Some(channels),
                ..bluray()
            };
            let h264 = Some(Codec::H264);
            let (dts, aac) = (
                ("eng", Some(Sound::Dts), Some(6)),
                ("eng", Some(Sound::Aac), Some(1)),
            );
            let body = scored_pack_read_as(
                &[
                    (
                        "Pack/One.S01E01.mkv",
                        named(Sound::TrueHdAtmos, Channels::SevenOne),
                        heard(
                            &[
                                ("rus", Some(Sound::TrueHd), Some(8)),
                                ("eng", Some(Sound::Dd), Some(2)),
                            ],
                            h264,
                        ),
                    ),
                    (
                        "Pack/Two.S01E02.mkv",
                        named(Sound::DdPlusAtmos, Channels::FiveOne),
                        heard(&[("eng", Some(Sound::DdPlus), Some(6))], h264),
                    ),
                    ("Pack/Three.S01E03.DTS-X.mkv", bluray(), heard(&[dts], None)),
                    (
                        "Pack/Four.S01E04.mkv",
                        named(Sound::Dd, Channels::FiveOne),
                        heard(&[("eng", None, None)], h264),
                    ),
                    (
                        "Pack/Five.S01E05.avi",
                        named(Sound::Another, Channels::Stereo),
                        None,
                    ),
                    ("Pack/Six.S01E06.mkv", bluray(), heard(&[dts, aac], h264)),
                    ("Pack/Seven.S01E07.mkv", bluray(), heard(&[dts], h264)),
                    (
                        "Pack/Eight.S01E08.mkv",
                        bluray(),
                        heard(
                            &[
                                ("rus", Some(Sound::Dd), Some(2)),
                                ("?", Some(Sound::TrueHd), Some(8)),
                            ],
                            h264,
                        ),
                    ),
                ],
                |points| {
                    points.mono.points = -40;
                    points.dts.never = true;
                },
            )
            .await;
            for (path, said) in [
                (
                    "Pack/One.S01E01.mkv",
                    "1080p, BluRay, H.264, SDR, DD, stereo: 1,140 points. DMM counts its English sound track.",
                ),
                (
                    "Pack/Two.S01E02.mkv",
                    "1080p, BluRay, H.264, SDR, DD+ Atmos, 5.1: 1,140 points. From the file itself, but the Atmos of its sound from its name only.",
                ),
                (
                    "Pack/Three.S01E03.DTS-X.mkv",
                    "1080p, BluRay, H.264, SDR, DTS:X, 5.1: 1,140 points. From the file itself, but its codec and the X of DTS:X from its name only.",
                ),
                (
                    "Pack/Four.S01E04.mkv",
                    "1080p, BluRay, H.264, SDR, DD, 5.1: 1,140 points. Its sound and channels by its name only.",
                ),
                (
                    "Pack/Five.S01E05.avi",
                    "1080p, BluRay, H.264, SDR (not stated), another sound format, stereo: 1,140 points. By its name only.",
                ),
                (
                    "Pack/Six.S01E06.mkv",
                    "1080p, BluRay, H.264, SDR, AAC, mono: 1,100 points. DMM counts one of its English sound tracks.",
                ),
                (
                    "Pack/Seven.S01E07.mkv",
                    "1080p, BluRay, H.264, SDR, DTS, 5.1: 1,140 points. You ruled out this kind: DTS.",
                ),
                (
                    "Pack/Eight.S01E08.mkv",
                    "1080p, BluRay, H.264, SDR, TrueHD, 7.1: 1,140 points. DMM counts its sound track that states no language.",
                ),
            ] {
                assert_eq!(kinds_of(&body, path).as_deref(), Some(said), "{path}");
            }
        }

        /// What the page says of the kinds and the points of the file `path`.
        fn kinds_of(body: &str, path: &str) -> Option<String> {
            let start = body.find(&format!(">{path}<")).expect("the file");
            let block = &body[start..start + body[start..].find("</li>").expect("its end")];
            let said = block.split(r#"<p class="kinds">"#).nth(1)?;
            said.split("</p>").next().map(str::to_string)
        }

        fn bluray() -> crate::release::QualitySummary {
            crate::release::QualitySummary {
                cached: true,
                resolution: 1080,
                source_tier: 6_000,
                codec: Some(crate::points::Codec::H264),
                ..Default::default()
            }
        }

        /// Rules 15 and 33: under a file's languages the page says the kinds it counts as, its
        /// codec and picture from the file itself, and their sum, as DMM weighs the file: one named
        /// 720p whose image is 1080p is 1080p. A kind nothing states says so.
        #[tokio::test]
        async fn a_file_shows_its_kinds_and_points() {
            use crate::points::{Codec, Picture};
            use crate::probe::Video;
            let video = |codec, picture| {
                Some(Video {
                    codec: Some(codec),
                    picture,
                    width: 1920,
                    height: 1080,
                    ..Default::default()
                })
            };
            let untagged = crate::release::QualitySummary {
                source_tier: 0,
                codec: None,
                ..bluray()
            };
            let body = scored_pack(
                &[
                    (
                        "Pack/One.S01E01.mkv",
                        bluray(),
                        video(Codec::Hevc, Some(Picture::DolbyVisionWithHdr10)),
                    ),
                    (
                        "Pack/Two.S01E02.720p.mkv",
                        bluray(),
                        video(Codec::Av1, Some(Picture::Hlg)),
                    ),
                    (
                        "Pack/Three.S01E03.mkv",
                        untagged,
                        video(Codec::Another, None),
                    ),
                    (
                        "Pack/Four.S01E04.mkv",
                        bluray(),
                        video(Codec::Another, Some(Picture::Sdr)),
                    ),
                ],
                |points| {
                    points.hlg.points = -900;
                    points.another.points = -1_139;
                },
            )
            .await;
            for (path, said) in [
                (
                    "Pack/One.S01E01.mkv",
                    "1080p, BluRay, HEVC, Dolby Vision with an HDR10 picture: 1,155 points.",
                ),
                (
                    "Pack/Two.S01E02.720p.mkv",
                    "1080p, BluRay, AV1, HLG: 240 points.",
                ),
                (
                    "Pack/Three.S01E03.mkv",
                    "1080p, source not known, another codec, picture not stated: \u{2212}949 points.",
                ),
                (
                    "Pack/Four.S01E04.mkv",
                    "1080p, BluRay, another codec, SDR: 1 point.",
                ),
            ] {
                assert_eq!(kinds_of(&body, path), Some(with_no_sound(said)), "{path}");
            }
            let block = file_block(&body, "Pack/One.S01E01.mkv");
            assert!(
                block.find("Sound: English") < block.find("1080p, BluRay"),
                "{block}"
            );
        }

        /// Rule 33: a file whose kinds nothing but its names gave says so: one DMM has not read for
        /// its picture yet, one in a container it cannot read, and one that states neither. One that
        /// states its codec or its picture says which of them its name alone gives, and nothing where
        /// its name gives none either.
        #[tokio::test]
        async fn a_file_not_read_yet_says_its_name_is_all() {
            use crate::points::{Codec, Picture};
            use crate::probe::Video;
            let states_its_codec = Video {
                codec: Some(Codec::H264),
                ..Default::default()
            };
            let states_its_picture = Video {
                picture: Some(Picture::Sdr),
                ..Default::default()
            };
            let states_its_size = Video {
                width: 1920,
                height: 1080,
                ..Default::default()
            };
            let named_dolby_vision = crate::release::QualitySummary {
                picture: Some(Picture::DolbyVisionWithHdr10),
                ..bluray()
            };
            let with_no_resolution = crate::release::QualitySummary {
                resolution: 0,
                ..named_dolby_vision.clone()
            };
            let body = scored_pack(
                &[
                    ("Pack/One.S01E01.mkv", bluray(), None),
                    ("Pack/Two.S01E02.avi", bluray(), None),
                    ("Pack/Three.S01E03.mkv", bluray(), Some(Video::default())),
                    ("Pack/Four.S01E04.mkv", bluray(), Some(states_its_codec)),
                    (
                        "Pack/Five.S01E05.mkv",
                        named_dolby_vision,
                        Some(states_its_codec),
                    ),
                    ("Pack/Six.S01E06.mkv", bluray(), Some(states_its_picture)),
                    (
                        "Pack/Seven.S01E07.mkv",
                        with_no_resolution,
                        Some(states_its_size),
                    ),
                ],
                |_| {},
            )
            .await;
            const SAID: &str = "1080p, BluRay, H.264, SDR (not stated): 1,140 points.";
            for path in [
                "Pack/One.S01E01.mkv",
                "Pack/Two.S01E02.avi",
                "Pack/Three.S01E03.mkv",
            ] {
                let by_name = with_no_sound(&format!("{SAID} By its name only."));
                assert_eq!(kinds_of(&body, path), Some(by_name), "{path}");
            }
            const DOLBY_VISION: &str =
                "1080p, BluRay, H.264, Dolby Vision with an HDR10 picture: 1,140 points.";
            for (path, said) in [
                ("Pack/Four.S01E04.mkv", SAID.to_string()),
                (
                    "Pack/Five.S01E05.mkv",
                    format!("{DOLBY_VISION} Its picture by its name only."),
                ),
                (
                    "Pack/Six.S01E06.mkv",
                    "1080p, BluRay, H.264, SDR: 1,140 points. Its codec by its name only."
                        .to_string(),
                ),
                (
                    "Pack/Seven.S01E07.mkv",
                    format!("{DOLBY_VISION} Its codec and picture by its name only."),
                ),
            ] {
                assert_eq!(kinds_of(&body, path), Some(with_no_sound(&said)), "{path}");
            }
        }

        /// Rule 14 of the points design: a file read as HDR10 whose name says HDR10+ counts as
        /// HDR10+, and says that the plus is its name's, in the words of a title's releases. One
        /// that left its codec out as well says both.
        #[tokio::test]
        async fn a_file_read_as_hdr10_and_named_hdr10_plus_says_where_the_plus_is_from() {
            use crate::points::{Codec, Picture};
            let hdr10 = |codec| crate::probe::Video {
                codec,
                picture: Some(Picture::Hdr10),
                ..Default::default()
            };
            let body = scored_pack(
                &[
                    (
                        "Pack/One.S01E01.HDR10+.mkv",
                        bluray(),
                        Some(hdr10(Some(Codec::H264))),
                    ),
                    ("Pack/Two.S01E02.HDR10+.mkv", bluray(), Some(hdr10(None))),
                    (
                        "Pack/Three.S01E03.HDR.mkv",
                        bluray(),
                        Some(hdr10(Some(Codec::H264))),
                    ),
                ],
                |_| {},
            )
            .await;
            for (path, said) in [
                (
                    "Pack/One.S01E01.HDR10+.mkv",
                    "1080p, BluRay, H.264, HDR10+: 1,140 points. From the file itself, but the plus of HDR10+ from its name only.",
                ),
                (
                    "Pack/Two.S01E02.HDR10+.mkv",
                    "1080p, BluRay, H.264, HDR10+: 1,140 points. From the file itself, but its codec and the plus of HDR10+ from its name only.",
                ),
                (
                    "Pack/Three.S01E03.HDR.mkv",
                    "1080p, BluRay, H.264, HDR10: 1,140 points.",
                ),
            ] {
                assert_eq!(kinds_of(&body, path), Some(with_no_sound(said)), "{path}");
            }
        }

        /// Rule 33: a file of a kind marked "Never" says so, and keeps the points its kinds have.
        #[tokio::test]
        async fn a_ruled_out_file_says_so() {
            use crate::points::{Codec, Picture};
            use crate::probe::Video;
            let only = Video {
                codec: Some(Codec::Hevc),
                picture: Some(Picture::DolbyVisionOnly),
                ..Default::default()
            };
            let by_its_name = crate::release::QualitySummary {
                picture: Some(Picture::DolbyVisionOnly),
                ..bluray()
            };
            let web = crate::release::QualitySummary {
                source_tier: 3_000,
                ..by_its_name
            };
            let body = scored_pack(
                &[
                    ("Pack/One.S01E01.mkv", bluray(), Some(only)),
                    ("Pack/Two.S01E02.mkv", web, None),
                    ("Pack/Three.S01E03.mkv", bluray(), None),
                ],
                |points| points.dolby_vision_only.never = true,
            )
            .await;
            for (path, said) in [
                (
                    "Pack/One.S01E01.mkv",
                    "1080p, BluRay, HEVC, Dolby Vision only: 1,155 points. You ruled out this kind: Dolby Vision only.",
                ),
                (
                    "Pack/Two.S01E02.mkv",
                    "1080p, WEB, H.264, Dolby Vision only: 1,110 points. By its name only. You ruled out this kind: Dolby Vision only.",
                ),
                (
                    "Pack/Three.S01E03.mkv",
                    "1080p, BluRay, H.264, SDR (not stated): 1,140 points. By its name only.",
                ),
            ] {
                assert_eq!(kinds_of(&body, path), Some(with_no_sound(said)), "{path}");
            }
        }

        /// A file shown beside a title is no copy, one with no quality on record has not been judged
        /// by its name yet, and while the readings cannot be read nobody can say what a file counts
        /// as: none of them says any kind.
        #[tokio::test]
        async fn a_file_dmm_does_not_weigh_says_no_kinds() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            let body = copy_page_of(&r, PACK_ID).await;
            for path in [MAKING_OF.to_string(), pack_file(4)] {
                assert_eq!(kinds_of(&body, &path), None, "{path}");
            }
            r.store.make_json_table_unreadable("file_languages");
            let body = copy_page_of(&r, PACK_ID).await;
            assert!(!body.contains(r#"class="kinds""#), "{body}");
        }

        const WRONG_SOUND_ONLY: &str = "Its sound is not in the language set.";
        const NO_SUBTITLES_ONLY: &str = "It has no subtitles in the language set.";

        /// The page of `id`, which must be drawn.
        async fn copy_page_of(r: &Rig, id: &str) -> String {
            let (status, body) = r.page(&format!("/ui/copy/{id}")).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_wording(&body);
            body
        }

        /// Whether the pack's failing files are promised a replacement: S01E02 with the wrong sound
        /// and S01E03 without subtitles. Both say what is wrong either way.
        fn pack_is_promised(body: &str) -> bool {
            let (wrong, bare) = (
                file_block(body, &pack_file(2)),
                file_block(body, &pack_file(3)),
            );
            assert!(wrong.contains(WRONG_SOUND_ONLY), "{wrong}");
            assert!(bare.contains(NO_SUBTITLES_ONLY), "{bare}");
            let promised = wrong.contains(WRONG_SOUND) && bare.contains(NO_SUBTITLES);
            assert_eq!(
                promised,
                main_of(body).contains("DMM replaces it"),
                "{body}"
            );
            promised
        }

        /// Ruling AD: the upgrade pass skips a title that is on no list and leaving, so the page
        /// promises its failing files nothing; once a list holds it again, it does.
        #[tokio::test]
        async fn a_leaving_title_is_promised_no_replacement() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            let breaking_bad = (MediaType::Show, 1396);
            let leaving =
                crate::keeping::listed_and_leaving(&r.store.list_snapshot().await.unwrap());
            assert!(!leaving.1.contains_key(&breaking_bad));
            assert!(pack_is_promised(&copy_page_of(&r, PACK_ID).await));

            r.store
                .set_leaving_if_unlisted(vec![breaking_bad.clone()], 5)
                .await
                .unwrap();
            let lists = r.store.list_snapshot().await.unwrap();
            let (on_a_list, leaving) = crate::keeping::listed_and_leaving(&lists);
            let records = r.store.try_all_torrents().await.unwrap();
            assert_eq!(
                crate::upgrade::left_alone_for_the_lists(
                    &on_a_list,
                    &leaving,
                    &records,
                    &breaking_bad
                ),
                Some(crate::upgrade::LeftAlone::Leaving)
            );
            assert!(!pack_is_promised(&copy_page_of(&r, PACK_ID).await));

            let entry = new_entry(
                &r.admin.id,
                MediaType::Show,
                1396,
                EntryOrigin::Ui,
                10,
                false,
            );
            r.store
                .apply_list_changes(vec![ListChange::Add(entry)], 10)
                .await
                .unwrap();
            assert!(pack_is_promised(&copy_page_of(&r, PACK_ID).await));
        }

        /// The hash of a pack DMM fetched for Better Call Saul that holds an episode of Breaking
        /// Bad too, and the id of its page.
        const SAUL: &str = "cccccccccccccccc0123456789abcdef01234567";
        const SAUL_ID: &str = "cccccccccccccccc";
        const SAUL_FILE: &str = "Saul.And.Bad/Better.Call.Saul.S01E01.mkv";
        const BAD_FILE: &str = "Saul.And.Bad/Breaking.Bad.S01E01.mkv";

        /// Ruling AD and rule 27: the upgrade pass skips a title nobody lists that only came along
        /// inside a torrent DMM fetched for another title, so the page promises its failing file
        /// nothing, while the title the torrent was fetched for is promised its replacement.
        #[tokio::test]
        async fn a_title_that_only_came_along_is_promised_no_replacement() {
            use crate::languages::fixtures::{in_english, mkv};
            use crate::torrents::fixtures::fetched;
            let r = rig().await;
            set_languages(&r, true);
            let saul = in_english(show(60059, "Better Call Saul", "2015"));
            let bad = in_english(show(1396, "Breaking Bad", "2008"));
            let files = vec![
                episode_file(SAUL_FILE, GB, 60059, &[(1, 1)]),
                episode_file(BAD_FILE, GB, 1396, &[(1, 1)]),
            ];
            hold(
                &r.store,
                SAUL,
                fetched(&saul, vec![saul.clone(), bad], files),
                None,
            )
            .await;
            for path in [SAUL_FILE, BAD_FILE] {
                let read = mkv(&["rus"], &["eng"]).into();
                r.store
                    .put_reading(SAUL.into(), path.into(), GB, read, 1)
                    .await
                    .unwrap();
            }
            let records = r.store.try_all_torrents().await.unwrap();
            assert!(crate::keeping::only_came_along(
                &records,
                &(MediaType::Show, 1396)
            ));

            let body = copy_page_of(&r, SAUL_ID).await;
            let came_along = file_block(&body, BAD_FILE);
            assert!(came_along.contains(WRONG_SOUND_ONLY), "{came_along}");
            assert!(!came_along.contains("DMM replaces it"), "{came_along}");
            let fetched_for = file_block(&body, SAUL_FILE);
            assert!(fetched_for.contains(WRONG_SOUND), "{fetched_for}");

            let entry = new_entry(
                &r.admin.id,
                MediaType::Show,
                1396,
                EntryOrigin::Ui,
                10,
                false,
            );
            r.store
                .apply_list_changes(vec![ListChange::Add(entry)], 10)
                .await
                .unwrap();
            let body = copy_page_of(&r, SAUL_ID).await;
            assert!(file_block(&body, BAD_FILE).contains(WRONG_SOUND), "{body}");
        }

        /// Ruling AD: while the lists cannot be read, DMM cannot know whether the pass skips the
        /// title, so the page says only what is wrong.
        #[tokio::test]
        async fn lists_that_cannot_be_read_promise_nothing() {
            for table in ["watchlist", "list_left"] {
                let r = rig().await;
                pack_held(&r.store).await;
                set_languages(&r, true);
                r.store.make_json_table_unreadable(table);
                assert!(r.store.list_snapshot().await.is_err(), "{table}");
                assert!(
                    !pack_is_promised(&copy_page_of(&r, PACK_ID).await),
                    "{table}"
                );
            }
        }

        /// Ruling AD: a set DMM could not split is replaced one slot at a time (rules 26 and 31),
        /// so its film file with the wrong sound is promised its replacement.
        #[tokio::test]
        async fn a_set_dmm_could_not_split_is_promised_its_replacement() {
            use crate::languages::fixtures::{in_english, mkv};
            use crate::torrents::fixtures::unplaced;
            const SET: &str = "dddddddddddddddd0123456789abcdef01234567";
            const FILM: &str = "Heat.Set/Heat.1995.mkv";
            let r = rig().await;
            set_languages(&r, true);
            let record = added_directly(
                vec![in_english(film(949, "Heat", "1995"))],
                vec![
                    film_file(FILM, 9 * GB, 949),
                    unplaced("Heat.Set/Untitled.mkv", 9 * GB),
                ],
            );
            assert!(crate::keeping::is_unsplit_set(&record, &[]));
            hold(&r.store, SET, record, None).await;
            let read = mkv(&["rus"], &["eng"]).into();
            r.store
                .put_reading(SET.into(), FILM.into(), GB, read, 1)
                .await
                .unwrap();
            let body = copy_page_of(&r, "dddddddddddddddd").await;
            assert!(file_block(&body, FILM).contains(WRONG_SOUND), "{body}");
        }

        /// Ruling AD: in the day after a language setting changed the replacement only waits, so
        /// the promise stands.
        #[tokio::test]
        async fn the_day_after_a_language_change_keeps_the_promise() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            r.store
                .set_ui_setting("languages_changed_at", crate::now_unix_secs().to_string())
                .await
                .unwrap();
            assert!(r.store.languages_changed_at().await.unwrap().is_some());
            assert!(pack_is_promised(&copy_page_of(&r, PACK_ID).await));
        }

        /// Ruling AD: before first-start setup is finished the replacement only waits, so what the
        /// page would say of the copy keeps the promise. No page is drawn then: each leads to setup.
        #[tokio::test]
        async fn before_setup_the_promise_stands() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            r.store.mark_setup_finished(0).await.unwrap();
            assert_eq!(r.store.setup_finished_at().await, None);
            let (status, _) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            let copy = find(&r.store, PACK_ID).await.unwrap().unwrap();
            let languages = FileLanguages::read_from(&r.store, &r.app.config.get(), &copy)
                .await
                .unwrap();
            let record = copy.record.read_files().to_vec();
            let said = |path: &str| {
                let file = record.iter().find(|f| f.path == path).unwrap();
                languages.lines(&copy.hash, file, true).said
            };
            assert_eq!(said(&pack_file(2)).as_deref(), Some(WRONG_SOUND));
            assert_eq!(said(&pack_file(3)).as_deref(), Some(NO_SUBTITLES));
        }

        /// Rule 11: a reading row that does not decode is no reading: the file says nothing of its
        /// languages and is not checked yet, and the page is drawn without the problem line.
        #[tokio::test]
        async fn a_reading_that_does_not_decode_is_not_checked_yet() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            let key = format!("{PACK}|{}", pack_file(1));
            r.store
                .put_raw_row("file_languages", &key, b"not a reading");
            let body = copy_page_of(&r, PACK_ID).await;
            let block = file_block(&body, &pack_file(1));
            assert!(block.contains(NOT_CHECKED), "{block}");
            assert!(!block.contains("Sound"), "{block}");
            assert!(!body.contains(r#"<p class="problem">"#), "{body}");
        }

        /// Rule 39: a file whose tracks could not be parsed says that DMM could not read its
        /// languages, as a line of its own.
        #[tokio::test]
        async fn a_file_whose_tracks_could_not_be_read_says_so() {
            let r = rig().await;
            pack_held(&r.store).await;
            set_languages(&r, true);
            r.store
                .put_reading(PACK.into(), pack_file(4), GB, Default::default(), 1)
                .await
                .unwrap();
            let body = copy_page_of(&r, PACK_ID).await;
            assert!(
                body.contains(r#"<p class="languages">DMM could not read its languages.</p>"#),
                "{body}"
            );
            assert!(
                !file_block(&body, &pack_file(4)).contains(NOT_CHECKED),
                "{body}"
            );
        }

        /// The hash of a copy of Heat in a container DMM does not read, and the id of its page.
        const AVI: &str = "eeeeeeeeeeeeeeee0123456789abcdef01234567";
        const AVI_ID: &str = "eeeeeeeeeeeeeeee";
        const AVI_FILM: &str = "Heat.1995/Heat.1995.avi";

        /// Rules 11 and 39: DMM reads no AVI, so such a film file says nothing of its languages,
        /// and a copy with no film or episode file DMM reads draws no problem line while the
        /// readings cannot be read; one MKV beside the film changes neither.
        #[tokio::test]
        async fn a_file_dmm_does_not_read_says_nothing() {
            use crate::languages::fixtures::in_english;
            let r = rig().await;
            set_languages(&r, true);
            let record = added_directly(
                vec![in_english(film(949, "Heat", "1995"))],
                vec![
                    film_file(AVI_FILM, 9 * GB, 949),
                    beside("Heat.1995/Heat.Trailer.mkv", GB / 10, MediaKind::Movie, 949),
                ],
            );
            hold(&r.store, AVI, record, None).await;
            let body = copy_page_of(&r, AVI_ID).await;
            let block = file_block(&body, AVI_FILM);
            for said in ["Sound", NOT_CHECKED, "language set"] {
                assert!(!block.contains(said), "{said}: {block}");
            }
            for table in ["file_languages", "kept_files"] {
                r.store.make_json_table_unreadable(table);
                let body = copy_page_of(&r, AVI_ID).await;
                assert!(!body.contains(r#"<p class="problem">"#), "{table}: {body}");
                r.store.make_json_table_readable(table);
            }
        }

        /// Ruling D: a file of two episodes counts as it does for its first slot a decision to keep
        /// it does not hold. Kept for both, it says nothing more; with the keep ended for either
        /// episode, it says its sound is wrong.
        #[tokio::test]
        async fn a_file_of_two_episodes_counts_for_its_first_slot_not_kept() {
            use crate::languages::fixtures::{in_english, mkv};
            use crate::languages::Keep;
            const DOUBLE: &str = "Breaking.Bad.S01.1080p/Breaking.Bad.S01E05E06.1080p.mkv";
            let r = rig().await;
            set_languages(&r, true);
            let record = added_directly(
                vec![in_english(show(1396, "Breaking Bad", "2008"))],
                vec![episode_file(DOUBLE, GB, 1396, &[(1, 5), (1, 6)])],
            );
            hold(&r.store, PACK, record, None).await;
            let read = mkv(&["rus"], &["eng"]).into();
            r.store
                .put_reading(PACK.into(), DOUBLE.into(), GB, read, 1)
                .await
                .unwrap();
            for (ended, said) in [
                (None, None),
                (Some(5), Some(WRONG_SOUND)),
                (Some(6), Some(WRONG_SOUND)),
            ] {
                let keep = Keep {
                    by: r.admin.id.clone(),
                    by_name: "Ada".into(),
                    at: 1,
                    bytes: GB,
                    ended_for: ended
                        .map(|e| vec![episode_slot(1396, 1, e)])
                        .unwrap_or_default(),
                    slots: Vec::new(),
                };
                r.store
                    .keep_files(PACK.into(), vec![(DOUBLE.into(), keep)])
                    .await
                    .unwrap();
                let body = copy_page_of(&r, PACK_ID).await;
                let block = file_block(&body, DOUBLE);
                assert!(block.contains("Sound: Russian."), "{ended:?}: {block}");
                match said {
                    Some(said) => {
                        assert!(block.contains(said), "{ended:?}: {block}");
                        assert!(!block.contains("Kept by"), "{ended:?}: {block}");
                    }
                    // Kept for both, it says who keeps it (rule 40).
                    None => {
                        let kept = format!(
                            "Kept by Ada on {}, though its sound is not in the language set.",
                            short_date(1)
                        );
                        assert!(block.contains(&kept), "{block}");
                        assert!(!block.contains(WRONG_SOUND), "{block}");
                    }
                }
            }
        }

        // ── keeping a file anyway ──────────────────────────────────────────

        /// The hash of another copy of Breaking Bad's S01E02, in English, and the id of its page.
        const OTHER: &str = "cccccccccccccccc0123456789abcdef01234567";
        const OTHER_E02: &str = "Breaking.Bad.S01.720p/Breaking.Bad.S01E02.720p.mkv";

        const KEEP_SAID: &str =
            "DMM no longer judges it by its languages, and no upgrade replaces it.";
        const PLAYS_S01E02: &str =
            "The library plays it for S01E02, in place of the copy it plays now.";
        const GOES_WITH_IT: &str = "It still goes when nobody lists Breaking Bad (2008).";
        const STOP_SAID: &str = "DMM judges it by its languages again, and replaces it when it \
            finds a better release.";
        const NO_LONGER_FAILS: &str =
            "Nothing was changed: the file no longer fails the language check.";

        /// The debrid service's listing of the files `paths` of the release `hash`, as the last
        /// scan stored it.
        async fn list(store: &Store, hash: &str, paths: &[String]) {
            let files = (1..)
                .zip(paths)
                .map(|(id, path)| TorrentFile {
                    id,
                    path: path.clone(),
                    bytes: GB,
                    selected: 1,
                })
                .collect();
            let info = TorrentInfo {
                id: format!("id-{hash}"),
                hash: hash.into(),
                filename: "Breaking.Bad.S01".into(),
                status: "downloaded".into(),
                files,
                ..Default::default()
            };
            store
                .put_infos(vec![(info.id.clone(), info)])
                .await
                .unwrap();
        }

        /// [`pack_held`], listed by the debrid service, beside another copy, listed too, of
        /// S01E02 in English, which the library plays for that episode.
        async fn other_plays_s01e02(store: &Store) {
            use crate::languages::fixtures::{in_english, mkv};
            pack_held(store).await;
            let title = in_english(show(1396, "Breaking Bad", "2008"));
            let other = added_directly(
                vec![title],
                vec![episode_file(OTHER_E02, GB, 1396, &[(1, 2)])],
            );
            hold(store, OTHER, other, None).await;
            store
                .put_reading(
                    OTHER.into(),
                    OTHER_E02.into(),
                    GB,
                    mkv(&["eng"], &["eng"]).into(),
                    1,
                )
                .await
                .unwrap();
            list(store, OTHER, &[OTHER_E02.to_string()]).await;
            store
                .put_selection(episode_slot(1396, 1, 2), entry(OTHER, OTHER_E02))
                .await
                .unwrap();
        }

        fn entry(hash: &str, path: &str) -> crate::store::SelectionEntry {
            crate::store::SelectionEntry {
                hash: hash.into(),
                file_path: path.into(),
            }
        }

        /// The decisions to keep a file of the pack, by path.
        async fn pack_keeps(r: &Rig) -> BTreeMap<String, Option<crate::languages::Keep>> {
            let mut keeps = r.store.try_all_keeps().await.unwrap();
            keeps.remove(PACK).unwrap_or_default().into_iter().collect()
        }

        /// The links of a copy's page that keep a file or stop keeping one, as `(href, words)`.
        fn keep_links(body: &str) -> Vec<(String, String)> {
            keep_links_named(body)
                .into_iter()
                .map(|(href, words, _)| (href, words))
                .collect()
        }

        /// [`keep_links`], each with the name a screen reader gives it, its words when it has no
        /// `aria-label`.
        fn keep_links_named(body: &str) -> Vec<(String, String, String)> {
            let link = regex::Regex::new(
                r#"<a href="([^"]*/(?:un)?keep[^"]*)"(?: aria-label="([^"]*)")?>([^<]*)</a>"#,
            )
            .unwrap();
            link.captures_iter(main_of(body))
                .map(|c| {
                    let words = c[3].to_string();
                    let name = c.get(2).map_or(words.clone(), |m| m.as_str().to_string());
                    (c[1].replace("&amp;", "&"), words, name)
                })
                .collect()
        }

        /// The form a keep's or its end's screen sends for the file at `index` of the pack, the
        /// file of `episode`.
        fn sent(index: usize, episode: u32) -> String {
            format!("file={index}&path={}", pack_file(episode))
        }

        /// A prober that counts the files it is asked to read and reads none.
        struct CountingProber(Arc<AtomicUsize>);

        #[async_trait::async_trait]
        impl crate::acquire::Prober for CountingProber {
            async fn probe(
                &self,
                _: &str,
            ) -> Result<crate::probe::Probed, crate::probe::ProbeError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Default::default())
            }
        }

        /// Give the rig's engine a debrid service that gives an address for every file and a
        /// prober that counts into `probes`, so a test can tell that nothing was read.
        fn counting_probes(r: &mut Rig, probes: Arc<AtomicUsize>) {
            let app = &mut r.app;
            let provider = crate::provider::MockProvider {
                resolved_url: Some("http://cdn.invalid/file".into()),
                ..Default::default()
            };
            app.engine = Arc::new(crate::acquire::AcquisitionEngine::new(
                Arc::new(provider),
                app.scraper.clone(),
                Arc::new(crate::acquire::TmdbTitleValidator {
                    tmdb: app.tmdb_client.clone(),
                }),
                Arc::new(CountingProber(probes)),
                r.store.clone(),
                app.config.clone(),
            ));
            r.ui = UiService::new(r.app.clone()).with_tmdb_wait(Duration::from_secs(5));
        }

        fn now() -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }

        /// Rules 33, 34 and 36: "Keep this file anyway" under a file with the wrong sound leads to
        /// its confirming screen, and "Keep it" stores who kept it and when, under the copy's hash
        /// and the file's path, and gives the file the episode's slot, which another copy held.
        /// The copy's page then says "Kept." and who keeps the file. Sent again, it changes
        /// nothing.
        #[tokio::test]
        async fn keeping_a_file_stores_who_and_when_and_takes_its_slot() {
            let r = rig().await;
            set_languages(&r, true);
            other_plays_s01e02(&r.store).await;
            let body = copy_page_of(&r, PACK_ID).await;
            let keep = format!("/ui/copy/{PACK_ID}/keep?file=1");
            assert!(
                keep_links(&body).contains(&(keep.clone(), "Keep this file anyway".into())),
                "{body}"
            );
            let before = now();
            let resp = r
                .post_as(
                    &r.admin_token,
                    &format!("/ui/copy/{PACK_ID}/keep"),
                    &sent(1, 2),
                )
                .await;
            let after = now();
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let back = location(&resp).to_string();
            assert_eq!(back, format!("/ui/copy/{PACK_ID}?did=kept&file=1"));
            let keeps = pack_keeps(&r).await;
            assert_eq!(keeps.len(), 1, "{keeps:?}");
            let kept = keeps[&pack_file(2)].clone().expect("a row that decodes");
            assert_eq!(kept.by, r.admin.id);
            assert_eq!(kept.by_name, "Ada");
            assert!((before..=after).contains(&kept.at), "{kept:?}");
            assert_eq!(kept.bytes, GB);
            assert!(kept.ended_for.is_empty(), "{kept:?}");
            let slot = r.store.get_selection(episode_slot(1396, 1, 2)).await;
            assert_eq!(slot, Some(entry(PACK, &pack_file(2))));

            let (_, body) = r.page(&back).await;
            assert!(
                body.contains(r#"<p class="notice good" role="status">Kept.</p>"#),
                "{body}"
            );
            let block = file_block(&body, &pack_file(2));
            let said = format!(
                "Kept by Ada on {}, though its sound is not in the language set.",
                short_date(kept.at)
            );
            assert!(block.contains(&said), "{block}");
            assert!(!block.contains(WRONG_SOUND), "{block}");
            assert!(keep_links(&body).contains(&(
                format!("/ui/copy/{PACK_ID}/unkeep?file=1"),
                "Stop keeping it".into()
            )));
            assert!(!keep_links(&body).iter().any(|(href, _)| *href == keep));
            assert_wording(&body);

            // Safe to send twice: the decision stands as it was.
            let resp = r
                .post_as(
                    &r.admin_token,
                    &format!("/ui/copy/{PACK_ID}/keep"),
                    &sent(1, 2),
                )
                .await;
            assert_eq!(location(&resp), back);
            assert_eq!(pack_keeps(&r).await, keeps);
        }

        /// Rule 33: "Keep this copy anyway" is offered while two files of the copy or more fail
        /// the check, and keeps those files alone: not the file that passed, nor the one not read
        /// yet, nor the making-of beside the show.
        #[tokio::test]
        async fn keeping_the_copy_keeps_only_its_failing_files() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let body = copy_page_of(&r, PACK_ID).await;
            let whole = (
                format!("/ui/copy/{PACK_ID}/keep"),
                "Keep this copy anyway".to_string(),
            );
            assert!(keep_links(&body).contains(&whole), "{body}");
            let (status, screen) = r.page(&whole.0).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                screen.contains("<h1>Keep this copy anyway</h1>"),
                "{screen}"
            );
            assert_eq!(filled_buttons(&screen), ["Keep it"]);
            assert_wording(&screen);

            let resp = r.post_as(&r.admin_token, &whole.0, "").await;
            assert_eq!(location(&resp), format!("/ui/copy/{PACK_ID}?did=kept"));
            let kept: Vec<String> = pack_keeps(&r).await.into_keys().collect();
            assert_eq!(kept, [pack_file(2), pack_file(3)]);
            let (_, body) = r.page(&format!("/ui/copy/{PACK_ID}?did=kept")).await;
            assert!(body.contains(">Kept.</p>"), "{body}");
            assert!(!keep_links(&body).contains(&whole), "{body}");

            // With one failing file left, only that file is offered.
            r.store.stop_keeping(PACK.into(), None).await.unwrap();
            let row = (pack_file(2), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            let body = copy_page_of(&r, PACK_ID).await;
            let links = keep_links(&body);
            assert!(!links.contains(&whole), "{body}");
            assert!(
                links.contains(&(
                    format!("/ui/copy/{PACK_ID}/keep?file=2"),
                    "Keep this file anyway".into()
                )),
                "{body}"
            );
        }

        /// Rule 33: a file that passes, one not read yet and one beside the show offer no keep, and
        /// a keep sent for one, or for a copy none of whose files fails, changes nothing and says
        /// so on the copy's page. The confirming screen of such a file offers no button.
        #[tokio::test]
        async fn a_file_that_passes_or_is_due_offers_nothing() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let body = copy_page_of(&r, PACK_ID).await;
            let offered: Vec<String> = keep_links(&body).into_iter().map(|(h, _)| h).collect();
            let keep = |file: usize| format!("/ui/copy/{PACK_ID}/keep?file={file}");
            let paths = [
                pack_file(1),
                String::new(),
                String::new(),
                pack_file(4),
                MAKING_OF.into(),
            ];
            for file in [0, 3, 4] {
                // The file at 3 is still to be read, so it passes nothing yet.
                let (unsent, answer) = if file == 3 {
                    (
                        NOT_CHECKED,
                        "Nothing was changed: DMM has not checked its languages yet.",
                    )
                } else {
                    (
                        "The file no longer fails the language check.",
                        NO_LONGER_FAILS,
                    )
                };
                assert!(!offered.contains(&keep(file)), "{file}: {offered:?}");
                let (_, screen) = r.page(&keep(file)).await;
                assert!(readable(&screen).contains(unsent), "{file}: {screen}");
                assert!(filled_buttons(&screen).is_empty(), "{screen}");
                let resp = r
                    .post_as(
                        &r.admin_token,
                        &format!("/ui/copy/{PACK_ID}/keep"),
                        &format!("file={file}&path={}", paths[file]),
                    )
                    .await;
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{file}");
                let body = body_text(resp).await;
                // The copy's page, with its files.
                assert!(body.contains("<h2>Files</h2>"), "{body}");
                assert!(readable(&body).contains(answer), "{file}: {body}");
                assert!(pack_keeps(&r).await.is_empty(), "{file}");
            }
            // A copy none of whose files fails any more.
            let mkv = crate::languages::fixtures::mkv;
            for e in [2, 3] {
                let tracks = mkv(&["eng"], &["eng"]);
                r.store
                    .put_reading(PACK.into(), pack_file(e), GB, tracks.into(), 1)
                    .await
                    .unwrap();
            }
            let resp = r
                .post_as(&r.admin_token, &format!("/ui/copy/{PACK_ID}/keep"), "")
                .await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            assert!(readable(&body_text(resp).await).contains(NO_LONGER_FAILS));
            assert!(pack_keeps(&r).await.is_empty());
        }

        /// Rule 33: a member is refused both screens and both posts, as every address of the copy,
        /// in words that say what was refused, and who is signed out is sent to sign in, or
        /// answered 401 for a post. Nothing is written.
        #[tokio::test]
        async fn a_member_is_given_neither_screen() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let row = (pack_file(3), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            let keeps = pack_keeps(&r).await;
            for step in ["keep", "unkeep"] {
                for query in ["", "?file=1", "?file=2"] {
                    let path = format!("/ui/copy/{PACK_ID}/{step}{query}");
                    let (status, body) = r.get_as(&r.member_token, &path).await;
                    assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
                    assert!(body.contains("Admins only"), "{body}");
                    assert!(
                        body.contains(
                            "Only an admin can keep a file whatever its languages, or stop keeping it."
                        ),
                        "{body}"
                    );
                    let resp = r.ui.handle(get(&path)).await;
                    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
                }
                for form in ["", "file=1", "file=2"] {
                    let path = format!("/ui/copy/{PACK_ID}/{step}");
                    let resp = r.post_as(&r.member_token, &path, form).await;
                    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path} {form}");
                    let resp = r.ui.handle(post(&path, form)).await;
                    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path} {form}");
                }
            }
            assert_eq!(pack_keeps(&r).await, keeps);
            assert_eq!(r.store.get_selection(episode_slot(1396, 1, 2)).await, None);
        }

        /// Rule 34: the confirming screen says the library plays the file for its episode only
        /// while another copy's file plays it and the keep would take the slot: not when the copy
        /// plays it already, when no slot names the episode, or when the debrid service does not
        /// list the copy. It always says what keeping does and that the copy goes with its title.
        /// While the slot names a copy whose files are lost, that is not the one playing, so the
        /// screen says only what the library plays. A lost copy takes no slot.
        #[tokio::test]
        async fn the_screen_names_the_slot_only_when_another_copy_holds_it() {
            let r = rig().await;
            set_languages(&r, true);
            other_plays_s01e02(&r.store).await;
            let path = format!("/ui/copy/{PACK_ID}/keep?file=1");
            let screen = |body: &str| {
                assert!(body.contains("<h1>Keep this file anyway</h1>"), "{body}");
                assert!(readable(body).contains(&pack_file(2)), "{body}");
                assert_eq!(filled_buttons(body), ["Keep it"]);
                assert!(
                    body.contains(&format!(
                        r#"<form class="inline" method="post" action="/ui/copy/{PACK_ID}/keep" data-busy="Keeping…">"#
                    )),
                    "{body}"
                );
                assert!(
                    body.contains(r#"<input type="hidden" name="file" value="1">"#),
                    "{body}"
                );
                assert!(
                    body.contains(&format!(
                        r#"<input type="hidden" name="path" value="{}">"#,
                        pack_file(2)
                    )),
                    "{body}"
                );
                assert!(
                    body.contains(&format!(
                        r#"<a href="/ui/copy/{PACK_ID}">Back to the copy</a>"#
                    )),
                    "{body}"
                );
                let text = readable(body);
                assert!(text.contains(KEEP_SAID), "{text}");
                assert!(text.contains(GOES_WITH_IT), "{text}");
                assert_wording(body);
                text.contains(PLAYS_S01E02)
            };
            let (status, body) = r.page(&path).await;
            assert_eq!(status, StatusCode::OK);
            assert!(screen(&body), "another copy plays it");
            let lose = |hash: &str| {
                let lost = crate::rd_client::Torrent {
                    id: format!("id-{hash}"),
                    hash: hash.into(),
                    status: "downloaded".into(),
                    lost: true,
                    ..Default::default()
                };
                r.app.engine.unfinished().note_listing(&[lost], 1);
            };
            const PLAYS_IT: &str = "The library plays it for S01E02.";
            lose(OTHER);
            let body = r.page(&path).await.1;
            assert!(!screen(&body), "the copy the slot names is lost");
            assert!(readable(&body).contains(PLAYS_IT), "{body}");
            lose(PACK);
            let body = r.page(&path).await.1;
            assert!(!screen(&body), "the copy to keep is lost");
            assert!(!readable(&body).contains("The library plays it"), "{body}");
            r.app.engine.unfinished().note_listing(&[], 2);
            let slot = episode_slot(1396, 1, 2);
            r.store
                .put_selection(slot.clone(), entry(PACK, &pack_file(2)))
                .await
                .unwrap();
            assert!(!screen(&r.page(&path).await.1), "the copy plays it");
            r.store.remove_selection(slot.clone()).await.unwrap();
            assert!(!screen(&r.page(&path).await.1), "no slot");
            r.store
                .put_selection(slot.clone(), entry(OTHER, OTHER_E02))
                .await
                .unwrap();
            // A copy the debrid service no longer lists is kept by nothing (ruling AI).
            r.store
                .remove_infos(vec![format!("id-{PACK}")])
                .await
                .unwrap();
            let (status, body) = r.page(&path).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(
                readable(&body).contains("The debrid service no longer lists this copy."),
                "{body}"
            );
            assert!(!readable(&body).contains("Nothing was changed"), "{body}");
            assert!(filled_buttons(&body).is_empty(), "{body}");
            let body = copy_page_of(&r, PACK_ID).await;
            assert!(
                !keep_links(&body)
                    .iter()
                    .any(|(href, _)| href.contains("/keep")),
                "{body}"
            );
        }

        /// Rule 37: "Stop keeping it" ends the decision, and the file is judged again from what was
        /// read of it, with no new read: its reading is as it was, and it says it has the wrong
        /// sound again. Sent again, it changes nothing.
        #[tokio::test]
        async fn stopping_judges_it_by_its_stored_languages_with_no_new_read() {
            let mut r = rig().await;
            let probes = Arc::new(AtomicUsize::new(0));
            counting_probes(&mut r, probes.clone());
            set_languages(&r, true);
            other_plays_s01e02(&r.store).await;
            r.post_as(
                &r.admin_token,
                &format!("/ui/copy/{PACK_ID}/keep"),
                &sent(1, 2),
            )
            .await;
            assert_eq!(pack_keeps(&r).await.len(), 1);
            let read = r.store.all_readings().await[PACK].clone();

            let unkeep = format!("/ui/copy/{PACK_ID}/unkeep");
            let (status, screen) = r.page(&format!("{unkeep}?file=1")).await;
            assert_eq!(status, StatusCode::OK);
            assert!(screen.contains("<h1>Stop keeping it</h1>"), "{screen}");
            assert!(readable(&screen).contains(STOP_SAID), "{screen}");
            assert_eq!(filled_buttons(&screen), ["Stop keeping it"]);
            assert!(
                screen.contains(&format!(
                    r#"<form class="inline" method="post" action="{unkeep}" data-busy="Stopping…">"#
                )),
                "{screen}"
            );
            assert_wording(&screen);

            for _ in 1..=2 {
                let resp = r.post_as(&r.admin_token, &unkeep, &sent(1, 2)).await;
                assert_eq!(resp.status(), StatusCode::SEE_OTHER);
                let back = location(&resp).to_string();
                assert_eq!(back, format!("/ui/copy/{PACK_ID}?did=unkept&file=1"));
                assert!(pack_keeps(&r).await.is_empty());
                assert_eq!(r.store.all_readings().await[PACK], read);
                assert_eq!(probes.load(Ordering::SeqCst), 0, "nothing was read");
                let (_, body) = r.page(&back).await;
                assert!(
                    body.contains(r#"<p class="notice good" role="status">No longer kept.</p>"#),
                    "{body}"
                );
                let block = file_block(&body, &pack_file(2));
                assert!(block.contains(WRONG_SOUND), "{block}");
                assert!(!block.contains(NOT_CHECKED), "{block}");
                assert!(!block.contains("Kept by"), "{block}");
                assert!(keep_links(&body).contains(&(
                    format!("/ui/copy/{PACK_ID}/keep?file=1"),
                    "Keep this file anyway".into()
                )));
            }
            // The count is of every read: one made now is counted.
            let file = crate::provider::FileLocator {
                hash: PACK.into(),
                torrent_id: format!("id-{PACK}"),
                file_id: 4,
                file_path: pack_file(4),
                link: None,
            };
            r.app.engine.read_tracks(&file, GB).await;
            assert_eq!(probes.load(Ordering::SeqCst), 1);
        }

        /// Rule 37: marking a file as bad ends the decision to keep that file, and marking the
        /// copy ends every decision to keep a file of it.
        #[tokio::test]
        async fn marking_the_copy_or_the_file_as_bad_ends_it() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let keep = crate::languages::fixtures::keep(&[]);
            let rows = vec![(pack_file(2), keep.clone()), (pack_file(3), keep)];
            r.store.keep_files(PACK.into(), rows).await.unwrap();
            let bad = format!("/ui/copy/{PACK_ID}/bad");
            let resp = r
                .post_as(&r.admin_token, &bad, "file=2&reason=wrong-language")
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let kept: Vec<String> = pack_keeps(&r).await.into_keys().collect();
            assert_eq!(kept, [pack_file(2)]);
            let resp = r.post_as(&r.admin_token, &bad, "reason=poor-sound").await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert!(pack_keeps(&r).await.is_empty());
        }

        /// Rule 36: the decision outlives the copy's record, so a copy removed and added back is
        /// still kept.
        #[tokio::test]
        async fn a_kept_copy_removed_and_added_back_is_still_kept() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            r.post_as(
                &r.admin_token,
                &format!("/ui/copy/{PACK_ID}/keep"),
                &sent(1, 2),
            )
            .await;
            let keeps = pack_keeps(&r).await;
            let at = keeps[&pack_file(2)].as_ref().unwrap().at;
            r.store.forget_torrent(PACK.into()).await.unwrap();
            let (status, _) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(pack_keeps(&r).await, keeps);
            pack_held(&r.store).await;
            let body = copy_page_of(&r, PACK_ID).await;
            let block = file_block(&body, &pack_file(2));
            let said = format!(
                "Kept by Ada on {}, though its sound is not in the language set.",
                short_date(at)
            );
            assert!(block.contains(&said), "{block}");
        }

        /// Finding 6 of the review: a form whose path is not the file at its index, or that names
        /// an index and no path, changes nothing and says so on the copy's page; a link to a file
        /// no longer there leads to a screen that says so, with no button.
        #[tokio::test]
        async fn a_form_for_a_file_no_longer_at_its_index_changes_nothing() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let keep = format!("/ui/copy/{PACK_ID}/keep");
            for form in [
                sent(1, 3),
                "file=1".to_string(),
                format!("file=9&path={}", pack_file(2)),
            ] {
                let resp = r.post_as(&r.admin_token, &keep, &form).await;
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{form}");
                let body = body_text(resp).await;
                assert!(body.contains("<h2>Files</h2>"), "{body}");
                assert!(readable(&body).contains(FILES_CHANGED), "{form}: {body}");
                assert!(pack_keeps(&r).await.is_empty(), "{form}");
            }
            let (status, screen) = r.page(&format!("{keep}?file=9")).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(readable(&screen).contains(FILES_CHANGED_UNSENT), "{screen}");
            assert!(filled_buttons(&screen).is_empty(), "{screen}");

            let row = (pack_file(2), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            let kept = pack_keeps(&r).await;
            let unkeep = format!("/ui/copy/{PACK_ID}/unkeep");
            for form in [
                sent(1, 3),
                "file=1".to_string(),
                format!("file=9&path={}", pack_file(2)),
            ] {
                let resp = r.post_as(&r.admin_token, &unkeep, &form).await;
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{form}");
                let body = body_text(resp).await;
                assert!(
                    readable(&body).contains("Nothing was changed: the copy's files have changed."),
                    "{form}: {body}"
                );
                assert_eq!(pack_keeps(&r).await, kept, "{form}");
            }
            let (status, screen) = r.page(&format!("{unkeep}?file=9")).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(
                readable(&screen).contains("The copy's files have changed."),
                "{screen}"
            );
            assert!(filled_buttons(&screen).is_empty(), "{screen}");
        }

        /// Ruling AI: a keep sent for a copy the debrid service no longer lists changes nothing
        /// and says so on the copy's page, and not that the file passes, since it may not.
        #[tokio::test]
        async fn a_keep_of_a_copy_no_longer_listed_changes_nothing() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            r.store
                .remove_infos(vec![format!("id-{PACK}")])
                .await
                .unwrap();
            let keep = format!("/ui/copy/{PACK_ID}/keep");
            for form in [sent(1, 2), String::new()] {
                let resp = r.post_as(&r.admin_token, &keep, &form).await;
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{form}");
                let body = body_text(resp).await;
                let said = "Nothing was changed: the debrid service no longer lists this copy.";
                assert!(readable(&body).contains(said), "{form}: {body}");
                assert!(!readable(&body).contains(NO_LONGER_FAILS), "{form}: {body}");
                assert_wording(&body);
                assert!(pack_keeps(&r).await.is_empty(), "{form}");
            }
        }

        /// Finding 7 of the review: while the copy's marks or the decisions to keep its files
        /// cannot be read, the screens and the keep answer 503 and say what could not be read, and
        /// nothing is written.
        #[tokio::test]
        async fn marks_or_keeps_that_cannot_be_read_answer_503() {
            let cases = [
                (
                    "turned_away",
                    "Whether this copy is marked as bad could not be read.",
                ),
                ("kept_files", LANGUAGES_UNREAD),
            ];
            for (table, said) in cases {
                let r = rig().await;
                set_languages(&r, true);
                pack_held(&r.store).await;
                r.store.make_json_table_unreadable(table);
                let keep = format!("/ui/copy/{PACK_ID}/keep");
                for path in [format!("{keep}?file=1"), keep.clone()] {
                    let (status, body) = r.page(&path).await;
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{table} {path}");
                    assert!(readable(&body).contains(said), "{table}: {body}");
                    assert!(filled_buttons(&body).is_empty(), "{body}");
                }
                let resp = r.post_as(&r.admin_token, &keep, &sent(1, 2)).await;
                assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{table}");
                assert!(readable(&body_text(resp).await).contains(said), "{table}");
                r.store.make_json_table_readable(table);
                assert!(pack_keeps(&r).await.is_empty(), "{table}");
            }
        }

        /// Finding 1 of the review: a mark that cannot be written ends no keep.
        #[tokio::test]
        async fn a_mark_that_cannot_be_written_ends_no_keep() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let keep = crate::languages::fixtures::keep(&[]);
            let rows = vec![(pack_file(2), keep.clone()), (pack_file(3), keep)];
            r.store.keep_files(PACK.into(), rows).await.unwrap();
            let kept = pack_keeps(&r).await;
            r.store.make_json_table_unreadable("turned_away");
            let bad = format!("/ui/copy/{PACK_ID}/bad");
            for form in ["file=2&reason=wrong-language", "reason=poor-sound"] {
                let resp = r.post_as(&r.admin_token, &bad, form).await;
                assert_ne!(resp.status(), StatusCode::SEE_OTHER, "{form}");
                assert_eq!(pack_keeps(&r).await, kept, "{form}");
            }
        }

        /// Finding N5 of the second review: a mark as bad waits while a keep, a dedup pass or a prune
        /// holds `redundant_removal`, and is written once it lets go.
        #[tokio::test]
        async fn a_mark_waits_for_a_keep_under_way() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let bad = format!("/ui/copy/{PACK_ID}/bad");
            let form = "file=1&reason=wrong-language";
            let held = r.app.redundant_removal.clone().lock_owned().await;
            let wait = Duration::from_millis(300);
            let waiting = tokio::time::timeout(wait, r.post_as(&r.admin_token, &bad, form));
            assert!(waiting.await.is_err(), "the mark waits for the lock");
            assert!(r.store.try_turned_away().await.unwrap().rows.is_empty());
            drop(held);
            let resp = r.post_as(&r.admin_token, &bad, form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert!(!r.store.try_turned_away().await.unwrap().rows.is_empty());
        }

        /// Finding R2 of the third review: a keep refused because a mark as bad was written while
        /// it waited says the file is marked as bad, and keeps nothing.
        #[tokio::test]
        async fn a_keep_refused_for_a_mark_written_meanwhile_says_it_is_marked() {
            use crate::turned_away::fixtures::row;
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let keep = format!("/ui/copy/{PACK_ID}/keep");
            let form = sent(1, 2);
            let held = r.app.redundant_removal.clone().lock_owned().await;
            let keeping = r.post_as(&r.admin_token, &keep, &form);
            tokio::pin!(keeping);
            let wait = Duration::from_millis(300);
            assert!(tokio::time::timeout(wait, &mut keeping).await.is_err());
            let mark = row(PACK, crate::turned_away::Scope::Everything, vec![], 1);
            r.store.turn_away_unless_there(vec![mark]).await.unwrap();
            drop(held);
            let resp = keeping.await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let text = body_text(resp).await;
            assert!(text.contains(MARKED_MEANWHILE), "{text}");
            assert!(!text.contains(NO_LONGER_FAILS), "{text}");
            assert!(r.store.try_all_keeps().await.unwrap().is_empty());
        }

        /// A release turned away with "Never fetch this" was not marked as bad, so a keep of a file
        /// of it says what was done, whether the row was there before or was written while the keep
        /// waited.
        #[tokio::test]
        async fn a_keep_of_a_release_never_fetched_does_not_say_it_is_marked() {
            const NEVER: &str = "DMM never fetches this release again.";
            const NEVER_SENT: &str = "Nothing was changed: DMM never fetches this release again.";
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let keep = format!("/ui/copy/{PACK_ID}/keep");
            let form = sent(1, 2);
            let held = r.app.redundant_removal.clone().lock_owned().await;
            let keeping = r.post_as(&r.admin_token, &keep, &form);
            tokio::pin!(keeping);
            let wait = Duration::from_millis(300);
            assert!(tokio::time::timeout(wait, &mut keeping).await.is_err());
            let row = TurnedAwayRow {
                reason: Reason::TurnedAway,
                ..crate::turned_away::fixtures::row(PACK, Scope::Everything, vec![], 1)
            };
            r.store.turn_away_unless_there(vec![row]).await.unwrap();
            drop(held);
            let meanwhile = body_text(keeping.await).await;
            let before = body_text(r.post_as(&r.admin_token, &keep, &form).await).await;
            for body in [&meanwhile, &before] {
                assert!(readable(body).contains(NEVER_SENT), "{body}");
                assert!(!body.contains("marked as bad"), "{body}");
                assert_wording(body);
            }
            for query in ["?file=1", ""] {
                let (status, screen) = r.page(&format!("{keep}{query}")).await;
                assert_eq!(status, StatusCode::CONFLICT);
                assert!(readable(&screen).contains(NEVER), "{screen}");
                assert!(!screen.contains("marked as bad"), "{screen}");
            }
            assert!(pack_keeps(&r).await.is_empty());
        }

        /// A file without the wanted subtitles that is of a kind marked "Never" is replaced by any
        /// allowed release, whatever its points and its source (`points::improvement`), so its line
        /// asks for no more. Its neighbour of an allowed kind keeps the longer sentence.
        #[tokio::test]
        async fn a_ruled_out_file_without_subtitles_waits_for_any_allowed_release() {
            use crate::points::Codec;
            let r = rig().await;
            set_languages(&r, true);
            let mut config = (*r.app.config.get()).clone();
            config.acquisition.prefs.points.hevc.never = true;
            r.app.config.set(config);
            pack_held(&r.store).await;
            for (e, codec) in [(3, Codec::Hevc), (4, Codec::H264)] {
                let read = crate::probe::Probed {
                    tracks: crate::languages::fixtures::mkv(&["eng"], &[]),
                    video: crate::probe::Video {
                        codec: Some(codec),
                        ..Default::default()
                    },
                };
                r.store
                    .put_reading(PACK.into(), pack_file(e), GB, read, 2)
                    .await
                    .unwrap();
            }
            let body = copy_page_of(&r, PACK_ID).await;
            let said = "It has no subtitles in the language set. DMM replaces it when it finds a \
                release you allow that has them.";
            let ruled_out = file_block(&body, &pack_file(3));
            assert!(ruled_out.contains("You ruled out this kind: HEVC."));
            assert!(ruled_out.contains(said), "{ruled_out}");
            let allowed = file_block(&body, &pack_file(4));
            assert!(allowed.contains(NO_SUBTITLES), "{allowed}");
        }

        /// A keep of a file the copy is already marked as bad for, by an old link or an old form,
        /// says that, since the file still fails the language check.
        #[tokio::test]
        async fn a_keep_of_a_file_marked_before_says_it_is_marked() {
            use crate::turned_away::fixtures::row;
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let mark = row(PACK, crate::turned_away::Scope::Everything, vec![], 1);
            r.store.turn_away_unless_there(vec![mark]).await.unwrap();
            let keep = format!("/ui/copy/{PACK_ID}/keep");
            let (status, screen) = r.page(&format!("{keep}?file=1")).await;
            assert_eq!(status, StatusCode::CONFLICT);
            let said = readable(&screen);
            assert!(said.contains("The file is marked as bad."), "{said}");
            assert!(filled_buttons(&screen).is_empty(), "{screen}");
            let resp = r.post_as(&r.admin_token, &keep, &sent(1, 2)).await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = body_text(resp).await;
            assert!(readable(&body).contains(MARKED_MEANWHILE), "{body}");
            assert!(pack_keeps(&r).await.is_empty());
        }

        /// Ruling AD: where DMM would not replace the file anyway, here with the upgrade engine
        /// off, the screens say only what the keep, or its end, does to the language check.
        #[tokio::test]
        async fn the_screens_promise_no_upgrade_where_none_would_replace_it() {
            let r = rig().await;
            set_languages(&r, false);
            pack_held(&r.store).await;
            let (_, screen) = r.page(&format!("/ui/copy/{PACK_ID}/keep?file=1")).await;
            let text = readable(&screen);
            assert!(
                text.contains("DMM no longer judges it by its languages."),
                "{text}"
            );
            assert!(!text.contains(KEEP_SAID), "{text}");
            let row = (pack_file(2), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            let (_, screen) = r.page(&format!("/ui/copy/{PACK_ID}/unkeep?file=1")).await;
            let text = readable(&screen);
            assert!(
                text.contains("DMM judges it by its languages again."),
                "{text}"
            );
            assert!(!text.contains(STOP_SAID), "{text}");
        }

        /// Rule 34: the keep screen of a set DMM could not split does not say it goes with its
        /// title, because it never goes.
        #[tokio::test]
        async fn a_set_dmm_could_not_split_does_not_say_it_goes() {
            use crate::languages::fixtures::{in_english, mkv};
            use crate::torrents::fixtures::unplaced;
            const SET: &str = "dddddddddddddddd0123456789abcdef01234567";
            const FILM: &str = "Heat.Set/Heat.1995.mkv";
            let r = rig().await;
            set_languages(&r, true);
            let record = added_directly(
                vec![in_english(film(949, "Heat", "1995"))],
                vec![
                    film_file(FILM, 9 * GB, 949),
                    unplaced("Heat.Set/Untitled.mkv", 9 * GB),
                ],
            );
            assert!(crate::keeping::is_unsplit_set(&record, &[]));
            hold(&r.store, SET, record, None).await;
            list(
                &r.store,
                SET,
                &[FILM.into(), "Heat.Set/Untitled.mkv".into()],
            )
            .await;
            let read = mkv(&["rus"], &["eng"]).into();
            r.store
                .put_reading(SET.into(), FILM.into(), GB, read, 1)
                .await
                .unwrap();
            let (status, screen) = r.page("/ui/copy/dddddddddddddddd/keep?file=0").await;
            assert_eq!(status, StatusCode::OK, "{screen}");
            assert_eq!(filled_buttons(&screen), ["Keep it"]);
            assert!(!readable(&screen).contains("It still goes"), "{screen}");
        }

        /// The joins of the keep screen's sentences: one name alone, two with "and" or "or", and
        /// more with commas before the last.
        #[test]
        fn names_are_joined_as_a_sentence_lists_them() {
            let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert_eq!(joined(&names(&[]), "and"), "");
            assert_eq!(joined(&names(&["Heat (1995)"]), "and"), "Heat (1995)");
            assert_eq!(
                joined(&names(&["Heat (1995)", "S01E02"]), "and"),
                "Heat (1995) and S01E02"
            );
            assert_eq!(
                joined(&names(&["A (2001)", "B (2002)", "C (2003)"]), "or"),
                "A (2001), B (2002) or C (2003)"
            );
        }

        /// The notice a keep, or its end, leads back to is drawn only while the store agrees with
        /// it, and a screen for a file kept already, or nobody keeps, says so as a plain notice,
        /// with no button.
        #[tokio::test]
        async fn the_notices_follow_the_store() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let kept_page = format!("/ui/copy/{PACK_ID}?did=kept&file=1");
            let unkept_page = format!("/ui/copy/{PACK_ID}?did=unkept&file=1");
            assert!(!r.page(&kept_page).await.1.contains(">Kept.</p>"));
            let (status, screen) = r.page(&format!("/ui/copy/{PACK_ID}/unkeep?file=1")).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                screen.contains(r#"<p class="notice" role="status">No longer kept.</p>"#),
                "{screen}"
            );
            assert!(filled_buttons(&screen).is_empty(), "{screen}");

            let row = (pack_file(2), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            assert!(!r
                .page(&unkept_page)
                .await
                .1
                .contains(">No longer kept.</p>"));
            let (status, screen) = r.page(&format!("/ui/copy/{PACK_ID}/keep?file=1")).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                screen.contains(r#"<p class="notice" role="status">Kept.</p>"#),
                "{screen}"
            );
            assert!(!screen.contains(r#"class="problem""#), "{screen}");
            assert!(filled_buttons(&screen).is_empty(), "{screen}");
        }

        /// Finding 16 of the review: a keep and its end wait while a move to another account holds
        /// the run gate, and go through once it lets go.
        #[tokio::test]
        async fn a_keep_waits_for_a_move_to_another_account() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let keep = format!("/ui/copy/{PACK_ID}/keep");
            let unkeep = format!("/ui/copy/{PACK_ID}/unkeep");
            let wait = Duration::from_millis(300);
            for (path, kept) in [(&keep, true), (&unkeep, false)] {
                let switch = r.app.run_gate.switch(Duration::from_secs(5)).await.unwrap();
                let form = sent(1, 2);
                let held = tokio::time::timeout(wait, r.post_as(&r.admin_token, path, &form));
                assert!(held.await.is_err(), "{path} waits for the gate");
                assert_eq!(pack_keeps(&r).await.is_empty(), kept, "{path}");
                drop(switch);
                let resp = r.post_as(&r.admin_token, path, &sent(1, 2)).await;
                assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
                assert_eq!(pack_keeps(&r).await.is_empty(), !kept, "{path}");
            }
        }

        /// Finding 17 of the review: each link under a file is named by its episodes, or by its
        /// name, so a screen reader tells one from another.
        #[tokio::test]
        async fn each_link_under_a_file_has_a_name_of_its_own() {
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            let row = (pack_file(3), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            let body = copy_page_of(&r, PACK_ID).await;
            let names: Vec<String> = keep_links_named(&body)
                .into_iter()
                .map(|(_, _, n)| n)
                .collect();
            assert!(
                names.contains(&"Keep this file anyway: S01E02".to_string()),
                "{names:?}"
            );
            assert!(
                names.contains(&"Stop keeping it: S01E03".to_string()),
                "{names:?}"
            );
            for e in 1..=4 {
                let name = format!(r#"aria-label="Mark this episode as bad: S01E0{e}""#);
                assert!(body.contains(&name), "{e}: {body}");
            }
        }

        /// Ruling AG, as refined: a decision to keep a file that cannot be read holds nothing, so the
        /// page draws the file's languages and its line as for a file nobody keeps, and adds that
        /// whether it is kept could not be read. A failing file offers a keep, which writes a
        /// decision in place of the damaged one, and any other the end, which deletes it. A file
        /// kept that would pass now says only who keeps it.
        #[tokio::test]
        async fn a_kept_file_that_cannot_be_read_or_now_passes_says_so() {
            const UNREAD: &str = "Whether this file is kept could not be read.";
            let r = rig().await;
            set_languages(&r, true);
            pack_held(&r.store).await;
            for e in [2, 4] {
                let key = format!("{PACK}|{}", pack_file(e));
                r.store.put_raw_row("kept_files", &key, b"not a decision");
            }
            let row = (pack_file(1), crate::languages::fixtures::keep(&[]));
            r.store.keep_files(PACK.into(), vec![row]).await.unwrap();
            let body = copy_page_of(&r, PACK_ID).await;
            let block = file_block(&body, &pack_file(2));
            let text = readable(&block);
            assert!(text.contains("Sound: Russian."), "{block}");
            assert!(text.contains(&format!("{WRONG_SOUND} {UNREAD}")), "{block}");
            assert!(!block.contains("Kept by"), "{block}");
            let block = file_block(&body, &pack_file(4));
            let text = readable(&block);
            assert!(text.contains(&format!("{NOT_CHECKED} {UNREAD}")), "{block}");
            let links = keep_links(&body);
            assert!(links.contains(&(
                format!("/ui/copy/{PACK_ID}/keep?file=1"),
                "Keep this file anyway".into()
            )));
            assert!(!links
                .iter()
                .any(|(href, _)| href.ends_with("/unkeep?file=1")));
            assert!(links.contains(&(
                format!("/ui/copy/{PACK_ID}/unkeep?file=3"),
                "Stop keeping it".into()
            )));
            assert_wording(&body);
            let block = file_block(&body, &pack_file(1));
            let said = format!("Kept by Ada on {}.", short_date(1));
            assert!(block.contains(&said), "{block}");
            assert!(keep_links(&body).contains(&(
                format!("/ui/copy/{PACK_ID}/unkeep?file=0"),
                "Stop keeping it".into()
            )));
            let resp = r
                .post_as(&r.admin_token, &format!("/ui/copy/{PACK_ID}/unkeep"), "")
                .await;
            assert_eq!(location(&resp), format!("/ui/copy/{PACK_ID}?did=unkept"));
            assert!(pack_keeps(&r).await.is_empty());
        }
    }

    // ── changing a file ────────────────────────────────────────────────────

    /// Rule 35: "Change" asks for the right title with the Search page's search. The form's one
    /// filled button searches; with a query, the films and shows TMDB finds are links that carry
    /// the choice, and no result offers to add a title to a list.
    #[tokio::test]
    async fn change_asks_for_the_title_with_the_search() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let base = format!("/ui/copy/{ID}/change");
        let (status, body) = r.page(&format!("{base}?file=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"data-busy="Searching…""#), "{body}");
        assert!(body.contains(&format!(r#"action="{base}""#)), "{body}");
        assert!(
            body.contains(r#"<input type="hidden" name="file" value="1">"#),
            "{body}"
        );
        assert_eq!(count(&body, "<button"), 1, "{body}");
        assert_eq!(count(&body, r#"class="primary""#), 1, "{body}");
        assert!(readable(&body).contains("Skyfall.2012.720p.mkv"), "{body}");
        assert!(body.contains(&format!(r#"href="/ui/copy/{ID}""#)), "{body}");
        reads_as_a_copy_page_should(&body);

        let (status, body) = r.page(&format!("{base}?file=1&q=spectre")).await;
        assert_eq!(status, StatusCode::OK);
        let spectre = body
            .find(&format!(r#"href="{base}?file=1&amp;to=m.206647""#))
            .expect(&body);
        let breaking_bad = body
            .find(&format!(r#"href="{base}?file=1&amp;to=s.1396""#))
            .expect(&body);
        // Films and shows in turn, as the Search page has them.
        assert!(spectre < breaking_bad, "{body}");
        assert!(readable(&body).contains("Spectre (2015) · Film"), "{body}");
        assert!(
            readable(&body).contains("Breaking Bad (2008) · Show"),
            "{body}"
        );
        assert!(!body.contains("/ui/list/add"), "{body}");
        assert!(!body.contains("Add to my list"), "{body}");
        reads_as_a_copy_page_should(&body);
    }

    /// The search for the right title searches as the person types, as the Search page's does:
    /// its form alone carries the mark, naming the results region, which every load draws, empty
    /// with nothing searched for, beside an empty line that announces. With results the region
    /// says how many titles it offers, and with a sentence in place of them, that sentence.
    #[tokio::test]
    async fn the_search_for_the_right_title_searches_as_the_person_types() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let base = format!("/ui/copy/{ID}/change");
        let said_line = r#"<p class="said" id="results-said" aria-live="polite"></p>"#;
        let (_, body) = r.page(&format!("{base}?file=1")).await;
        assert!(
            body.contains(&format!(
                r#"<form method="get" action="{base}" data-live="results" role="search" class="search" data-busy="Searching…">"#
            )),
            "{body}"
        );
        assert_eq!(count(&body, "data-live"), 1, "{body}");
        assert!(body.contains(r#"<div id="results"></div>"#), "{body}");
        assert!(body.contains(said_line), "{body}");

        let (_, body) = r.page(&format!("{base}?file=1&q=spectre")).await;
        assert!(
            body.contains(r#"<div id="results" data-said="2 results."><ul class="picks">"#),
            "{body}"
        );
        assert!(body.contains(said_line), "{body}");
        reads_as_a_copy_page_should(&body);

        let (_, body) = r.page(&format!("{base}?file=1&q=tt0000002")).await;
        assert!(
            body.contains(&format!(
                r#"<div id="results" data-said="{NO_NUMBER_MATCH}"><p class="dim">{NO_NUMBER_MATCH}</p></div>"#
            )),
            "{body}"
        );
        reads_as_a_copy_page_should(&body);

        r.tmdb_down.store(true, Ordering::SeqCst);
        let ui = UiService::new(r.app.clone()).with_tmdb_wait(Duration::from_millis(300));
        let resp = ui
            .handle(signed(
                get(&format!("{base}?file=1&q=spectre")),
                &r.admin_token,
            ))
            .await;
        let body = body_text(resp).await;
        assert!(
            body.contains(&format!(
                r#"<div id="results" data-said="{UNAVAILABLE}"><p class="problem">{UNAVAILABLE}</p></div>"#
            )),
            "{body}"
        );
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 35: the search finds the film a file is shown as already, and draws it without a link,
    /// since choosing it would change nothing.
    #[tokio::test]
    async fn the_film_a_file_is_shown_as_already_is_found_but_leads_nowhere() {
        let r = rig().await;
        let record = added_directly(
            vec![film(206647, "Spectre", "2015")],
            vec![film_file("Spectre.2015.mkv", 8 * GB, 206647)],
        );
        hold(&r.store, HASH, record, None).await;
        let base = format!("/ui/copy/{ID}/change");
        let (status, body) = r.page(&format!("{base}?file=0&q=spectre")).await;
        assert_eq!(status, StatusCode::OK);
        // The change to it would change nothing, so it is said as what DMM shows the file as now.
        assert!(!body.contains("to=m.206647"), "{body}");
        assert!(
            readable(&body).contains("Spectre (2015) · Film · DMM shows it as this now"),
            "{body}"
        );
        assert!(
            body.contains(&format!(r#"href="{base}?file=0&amp;to=s.1396""#)),
            "{body}"
        );
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 35: a show chosen for one file asks for the season and episode, filled in from the
    /// file's name; a show chosen for a whole title goes straight on to the confirming screen.
    #[tokio::test]
    async fn a_show_for_one_file_asks_for_its_season_and_episode() {
        let r = rig().await;
        let pack = "Breaking.Bad.S01.1080p";
        let named = format!("{pack}/Breaking.Bad.S01E02.1080p.mkv");
        let record = added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![episode_file(&named, GB, 1396, &[(1, 2)])],
        );
        hold(&r.store, HASH, record, None).await;
        let base = format!("/ui/copy/{ID}/change");
        let (status, body) = r.page(&format!("{base}?file=0&to=s.1396")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"name="season" value="1""#), "{body}");
        assert!(body.contains(r#"name="episode" value="2""#), "{body}");
        assert!(body.contains(r#"name="last" value="""#), "{body}");
        assert!(body.contains(r#"data-busy="Checking…""#), "{body}");
        assert_eq!(count(&body, "<button"), 1, "{body}");
        assert!(!body.contains(r#"name="drawn""#), "{body}");
        reads_as_a_copy_page_should(&body);

        // A whole title goes straight on to the confirming screen, with its one button.
        let (status, body) = r.page(&format!("{base}?title=s.1396&to=s.60059")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains(r#"name="season""#), "{body}");
        assert!(
            body.contains(r#"<button class="primary" type="submit">Change it</button>"#),
            "{body}"
        );
        assert_eq!(count(&body, "<button"), 1, "{body}");
        assert!(
            readable(&body).contains(
                "The file shown as S01E02 of Breaking Bad (2008) becomes S01E02 of Better Call Saul (2015)."
            ),
            "{body}"
        );
        // The show it already is changes nothing (ruling 21), and the screen says so with no
        // button.
        let (status, body) = r.page(&format!("{base}?title=s.1396&to=s.1396")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(!body.contains(r#"name="season""#), "{body}");
        assert!(
            body.contains("DMM shows it as that already, so there is nothing to change."),
            "{body}"
        );
        assert_eq!(count(&body, "<button"), 0, "{body}");
    }

    /// Rule 8 of the episode numbering design: a file whose name was read in the show's translation
    /// is filled in with the TMDB episode it is placed on, and one whose name gives no episode TMDB
    /// lists is filled in with nothing, as its name's numbers are not TMDB's.
    #[tokio::test]
    async fn a_translated_file_is_filled_in_with_its_tmdb_episode() {
        use crate::numbering::FileNumbering;
        let r = rig().await;
        let translated = crate::torrents::FileRecord {
            numbering: FileNumbering::Translated,
            ..episode_file("Money.Heist.S05E09.1080p.mkv", GB, 71446, &[(3, 9)])
        };
        let cut = crate::torrents::FileRecord {
            numbering: FileNumbering::NotInTmdb,
            ..crate::torrents::fixtures::beside(
                "Money.Heist.S01E05.1080p.mkv",
                GB,
                MediaKind::Series,
                71446,
            )
        };
        let record = added_directly(
            vec![show(71446, "Money Heist", "2017")],
            vec![translated, cut],
        );
        hold(&r.store, HASH, record, None).await;
        let base = format!("/ui/copy/{ID}/change");
        let (status, body) = r.page(&format!("{base}?file=0&to=s.71446")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"name="season" value="3""#), "{body}");
        assert!(body.contains(r#"name="episode" value="9""#), "{body}");
        let (status, body) = r.page(&format!("{base}?file=1&to=s.71446")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"name="season" value="""#), "{body}");
        assert!(body.contains(r#"name="episode" value="""#), "{body}");
    }

    /// Rule 13 of the episode numbering design: the page of a copy that lost its episodes says so
    /// once, under the show in "What it holds", however many of its files name episodes TMDB does
    /// not list; a copy one of whose files is placed on an episode says nothing of it.
    #[tokio::test]
    async fn a_copy_that_lost_its_episodes_says_so_once() {
        use crate::numbering::FileNumbering;
        const LOST: &str = "None of the episodes in this copy is one TMDB lists, so they are not \
                            in the library. Correct it if you know which they are.";
        let r = rig().await;
        let cut = |path: &str| crate::torrents::FileRecord {
            numbering: FileNumbering::NotInTmdb,
            ..crate::torrents::fixtures::beside(path, GB, MediaKind::Series, 71446)
        };
        let record = added_directly(
            vec![show(71446, "Money Heist", "2017")],
            vec![
                cut("Money.Heist.S01E05.1080p.mkv"),
                cut("Money.Heist.S01E06.1080p.mkv"),
            ],
        );
        assert!(record.lost_its_episodes(71446));
        hold(&r.store, HASH, record, None).await;
        let (status, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(count(&body, LOST), 1, "{body}");
        let held = main_of(&body)
            .split(r#"<section class="box held">"#)
            .nth(1)
            .and_then(|s| s.split("</section>").next())
            .unwrap_or_else(|| panic!("no box of what it holds in {body}"));
        assert!(
            held.contains(&format!("<p class=\"lost\">{LOST}</p>")),
            "{held}"
        );
        reads_as_a_copy_page_should(&body);

        let placing = crate::torrents::FileRecord {
            numbering: FileNumbering::Translated,
            ..episode_file("Money.Heist.S05E09.1080p.mkv", GB, 71446, &[(3, 9)])
        };
        let record = added_directly(
            vec![show(71446, "Money Heist", "2017")],
            vec![cut("Money.Heist.S01E05.1080p.mkv"), placing],
        );
        hold(&r.store, HASH, record, None).await;
        let (_, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(count(&body, "None of the episodes"), 0, "{body}");
    }

    /// Rule 12 of the episode numbering design: the tree leaves out a file whose name gives only
    /// episodes TMDB does not list, so the copy's page, the change's first screen, its confirming
    /// screen and the notice of an undo that puts the file back say it is not shown, and never
    /// that it is shown beside the show.
    #[tokio::test]
    async fn a_file_tmdb_lists_no_episode_of_is_said_not_to_be_shown() {
        use crate::numbering::FileNumbering;
        const NOT_SHOWN: &str = "Not shown: TMDB lists none of the episodes its name gives.";
        let r = rig().await;
        let cut = crate::torrents::FileRecord {
            numbering: FileNumbering::NotInTmdb,
            ..crate::torrents::fixtures::beside(
                "Money.Heist.S01E05.1080p.mkv",
                GB,
                MediaKind::Series,
                71446,
            )
        };
        let placing = crate::torrents::FileRecord {
            numbering: FileNumbering::Translated,
            ..episode_file("Money.Heist.S05E09.1080p.mkv", 2 * GB, 71446, &[(3, 9)])
        };
        let record = added_directly(vec![show(71446, "Money Heist", "2017")], vec![cut, placing]);
        hold(&r.store, HASH, record, None).await;

        let (status, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(count(&body, NOT_SHOWN), 1, "{body}");
        let text = readable(&body);
        assert!(
            text.contains("Shown as: S03E09 of Money Heist (2017)"),
            "{text}"
        );
        assert!(!text.contains("a file beside Money Heist"), "{text}");
        reads_as_a_copy_page_should(&body);

        let (status, body) = r.page(&format!("/ui/copy/{ID}/change?file=0")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        assert!(text.contains(NOT_SHOWN), "{text}");
        assert!(!text.contains("Shown as"), "{text}");

        let (status, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=0&to=none"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        assert!(text.contains(NOT_SHOWN), "{text}");
        assert!(
            text.contains(
                "The file shown as nothing becomes a file beside Money Heist (2017), and DMM will \
                 not read it as a film or an episode again."
            ),
            "{text}"
        );
        assert!(!text.contains("shown beside"), "{text}");

        let (_, body) = r.page(&format!("/ui/copy/{ID}?did=undone&file=0")).await;
        assert!(
            body.contains(
                "Correction removed: Money.Heist.S01E05.1080p.mkv goes back to not being shown, \
                 since TMDB lists none of the episodes its name gives."
            ),
            "{body}"
        );
    }

    /// The tree leaves out an extra named for an episode the copy holds in another file, whether the
    /// scan set it beside the show or could place it on nothing. The copy's page, the change's
    /// screens and the notice of an undo say so. One nobody else has the episode of, one a person
    /// placed and one an admin keeps are shown as before, as the tree shows them.
    #[tokio::test]
    async fn an_extra_the_tree_leaves_out_is_said_not_to_be_shown() {
        use crate::corrections::fixtures::correction;
        use crate::torrents::fixtures::{beside, unplaced};
        const EXTRA: &str = "Breaking.Bad/Extras/Animatics - S01E01.mkv";
        const ALONE: &str = "Breaking.Bad/Extras/Animatics - S01E05.mkv";
        const NOT_SHOWN: &str = "Not shown: this copy holds the episode's own file.";
        const SHOWN: &str = "Shown as: a file beside Breaking Bad (2008)";
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum By {
            Nobody,
            Person,
            Admin,
        }
        let set_beside = |path| beside(path, GB, MediaKind::Series, 1396);
        for (extra, by, is_shown) in [
            (set_beside(EXTRA), By::Nobody, false),
            (unplaced(EXTRA, GB), By::Nobody, false),
            (unplaced(EXTRA, GB), By::Person, true),
            (unplaced(EXTRA, GB), By::Admin, true),
            (unplaced(ALONE, GB), By::Nobody, true),
            (set_beside(ALONE), By::Nobody, true),
        ] {
            let r = rig().await;
            let own = episode_file("Breaking.Bad/S01E01.mkv", 2 * GB, 1396, &[(1, 1)]);
            let (path, was) = (extra.path.clone(), extra.placement.clone());
            let case = format!("{path} on {was:?}, by {by:?}");
            let titles = vec![show(1396, "Breaking Bad", "2008")];
            let record = added_directly(titles, vec![own, extra]);
            let listing = TorrentInfo {
                id: "t1".into(),
                hash: HASH.into(),
                ..correcting::listing_of_files(record.read_files())
            };
            let shown = crate::vfs::ShownTorrent {
                fallback: crate::identification::fallback_metadata(&listing),
                placed: record.placed().unwrap(),
                info: listing.clone(),
            };
            hold(&r.store, HASH, record, Some(listing)).await;
            match by {
                By::Nobody => {
                    let asked = crate::vfs::extras_left_out(&shown.info, &shown.placed, |_| false);
                    assert_eq!(!asked.contains(&path), is_shown, "{case}");
                }
                By::Person => {
                    let row = vec![correction(&path, GB, was.clone(), was)];
                    r.store.put_corrections(HASH.into(), row).await.unwrap();
                }
                By::Admin => {
                    let keep = Keep {
                        by: r.admin.id.clone(),
                        by_name: r.admin.name.clone(),
                        at: 1,
                        bytes: GB,
                        ended_for: vec![],
                        slots: vec![],
                    };
                    let row = vec![(path.clone(), keep)];
                    r.store.keep_files(HASH.into(), row).await.unwrap();
                }
            }
            let (said, unsaid) = if is_shown {
                (SHOWN, "Not shown")
            } else {
                (NOT_SHOWN, SHOWN)
            };
            for page in ["", "/change?file=1"] {
                let (status, body) = r.page(&format!("/ui/copy/{ID}{page}")).await;
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
                let text = readable(&body);
                assert!(text.contains(said), "{case}{page}: {text}");
                assert!(!text.contains(unsaid), "{case}{page}: {text}");
                assert_wording(&body);
            }

            let to_an_episode = "change?file=1&to=s.1396&season=1&episode=7";
            let (status, body) = r.page(&format!("/ui/copy/{ID}/{to_an_episode}")).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            let was = if is_shown {
                "beside Breaking Bad (2008)"
            } else {
                "as nothing"
            };
            let becomes = format!("The file shown {was} becomes S01E07 of Breaking Bad (2008).");
            let text = readable(&body);
            assert!(text.contains(&becomes), "{case}: {text}");

            let (_, body) = r.page(&format!("/ui/copy/{ID}?did=undone&file=1")).await;
            let again = "Correction removed: Animatics - S01E01.mkv goes back to not being shown, \
                         since this copy holds the episode's own file.";
            let text = readable(&body);
            assert_eq!(text.contains(again), !is_shown, "{case}: {text}");
        }
    }

    /// Rule 12 of the episode numbering design: a change of a whole copy to a show can leave a file
    /// whose name gives only episodes TMDB does not list, which the tree leaves out, so the notice
    /// after the change says that file is not shown, and never that it is beside the show.
    #[tokio::test]
    async fn the_notice_of_a_change_says_a_file_tmdb_lists_no_episode_of_is_not_shown() {
        use crate::numbering::FileNumbering;
        let r = rig().await;
        let money_heist = crate::torrents::TitleRef {
            kind: MediaKind::Series,
            tmdb_id: 71446,
        };
        let (cut_path, placing_path) = (
            "Money.Heist.S01E05.1080p.mkv",
            "Money.Heist.S05E09.1080p.mkv",
        );
        let cut = crate::torrents::FileRecord {
            numbering: FileNumbering::NotInTmdb,
            ..crate::torrents::fixtures::beside(cut_path, GB, MediaKind::Series, 71446)
        };
        let placing = crate::torrents::FileRecord {
            numbering: FileNumbering::Translated,
            ..episode_file(placing_path, 2 * GB, 71446, &[(3, 9)])
        };
        let corrected = |path: &str, bytes: u64, to: Placement, numbering: FileNumbering| {
            crate::corrections::Correction {
                numbering,
                ..crate::corrections::fixtures::correction(
                    path,
                    bytes,
                    Placement::Film { tmdb_id: 37724 },
                    to,
                )
            }
        };
        let both = vec![
            corrected(
                cut_path,
                GB,
                Placement::Nothing {
                    beside: Some(money_heist),
                },
                FileNumbering::NotInTmdb,
            ),
            corrected(
                placing_path,
                2 * GB,
                Placement::Episodes {
                    tmdb_id: 71446,
                    episodes: vec![(3, 9)],
                },
                FileNumbering::Translated,
            ),
        ];
        let record = added_directly(
            vec![show(71446, "Money Heist", "2017")],
            vec![cut.clone(), placing],
        );
        hold(&r.store, HASH, record, None).await;
        r.store
            .put_corrections(HASH.into(), both.clone())
            .await
            .unwrap();
        let notice_of = |body: &str| {
            body.split(r#"<p class="notice good" role="status">"#)
                .nth(1)
                .and_then(|rest| rest.split("</p>").next())
                .unwrap_or_else(|| panic!("no notice in {body}"))
                .to_string()
        };

        let (_, body) = r
            .page(&format!(
                "/ui/copy/{ID}?did=changed&title=s.71446&files=0,1"
            ))
            .await;
        assert_eq!(
            notice_of(&body),
            "Changed: the file of Money Heist (2017) is now S03E09 of Money Heist (2017). The \
             other file is not shown, since TMDB lists none of the episodes its name gives."
        );

        let record = added_directly(vec![show(71446, "Money Heist", "2017")], vec![cut]);
        hold(&r.store, HASH, record, None).await;
        r.store
            .put_corrections(HASH.into(), vec![both[0].clone()])
            .await
            .unwrap();
        let (_, body) = r
            .page(&format!("/ui/copy/{ID}?did=changed&title=s.71446&files=0"))
            .await;
        let notice = notice_of(&body);
        assert_eq!(
            notice,
            "Changed: the file of Money Heist (2017) is not shown, since TMDB lists none of the \
             episodes its name gives."
        );
        assert!(!notice.contains("beside"), "{notice}");
    }

    /// Rule 37: before anything changes, one screen says in sentences what the change does: what
    /// the file becomes, which titles come off or go on whose list, whether DMM fetches the old
    /// title again, and whose plays move. Its one filled button confirms, and its form carries the
    /// subject, the target and the plan's fingerprint (rule 38), with a way back that changes
    /// nothing.
    #[tokio::test]
    async fn the_confirming_screen_says_what_the_change_does() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let jo = person(&r.store, "Jo", Role::User).await;
        let kim = person(&r.store, "Kim", Role::User).await;
        // Jo stopped Skyfall ten minutes in, after this copy came to the library.
        let stopped = crate::watch_state::WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: 37724,
            item: crate::watch_state::ItemWatch {
                season: 0,
                episode: 0,
                played: false,
                position_secs: 600,
                last_played_at: Some(1_700_000_100),
            },
        };
        r.store
            .merge_watch(jo.id.clone(), vec![stopped])
            .await
            .unwrap();
        let started = new_entry(
            &jo.id,
            MediaType::Movie,
            37724,
            EntryOrigin::StartedWatching,
            10,
            false,
        );
        let listed = new_entry(&kim.id, MediaType::Movie, 37724, EntryOrigin::Ui, 10, false);
        r.store
            .apply_list_changes(vec![ListChange::Add(started), ListChange::Add(listed)], 10)
            .await
            .unwrap();
        let path = format!("/ui/copy/{ID}/change?file=0&to=m.206647");
        let (status, body) = r.page(&path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        for sentence in [
            "The file shown as the film Skyfall (2012) becomes the film Spectre (2015).",
            "Skyfall (2012) comes off Jo's list.",
            "Spectre (2015) goes on Jo's list.",
            "DMM fetches Skyfall (2012) again, since a list still holds it.",
            "Jo's play of Skyfall (2012) moves to Spectre (2015).",
        ] {
            assert!(text.contains(sentence), "{sentence}: {text}");
        }
        assert_eq!(count(&body, "<button"), 1, "{body}");
        assert!(
            body.contains(r#"<button class="primary" type="submit">Change it</button>"#),
            "{body}"
        );
        assert!(
            body.contains(&format!(r#"action="/ui/copy/{ID}/change""#)),
            "{body}"
        );
        assert!(body.contains(r#"method="post""#), "{body}");
        assert!(body.contains(r#"data-busy="Changing…""#), "{body}");
        for hidden in [
            r#"<input type="hidden" name="file" value="0">"#,
            r#"<input type="hidden" name="to" value="m.206647">"#,
        ] {
            assert!(body.contains(hidden), "{hidden}: {body}");
        }
        let drawn = drawn_of(&body);
        assert_eq!(drawn.len(), 16, "{body}");
        assert!(body.contains(&format!(r#"href="/ui/copy/{ID}""#)), "{body}");
        // The file's name is on the screen, the copy's own; the sentences name none.
        assert!(!text.contains(HASH), "{text}");
        reads_as_a_copy_page_should(&body);
        // Drawing it changed nothing.
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
    }

    /// The admin's confirming screen calls the admin's own list "your list" and their play "Your
    /// play", as every other page does, and names the others in alphabetical order, whatever their
    /// case. A title that comes off several lists comes "off" each.
    #[tokio::test]
    async fn the_confirming_screen_tells_the_admin_of_their_own_list_and_play() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let kim = person(&r.store, "Kim", Role::User).await;
        let bea = person(&r.store, "bea", Role::User).await;
        let mut started = Vec::new();
        for id in [&r.admin.id, &kim.id, &bea.id] {
            let stopped = crate::watch_state::WatchUpdate {
                media_type: MediaType::Movie,
                tmdb_id: 37724,
                item: crate::watch_state::ItemWatch {
                    season: 0,
                    episode: 0,
                    played: false,
                    position_secs: 600,
                    last_played_at: Some(1_700_000_100),
                },
            };
            r.store
                .merge_watch(id.clone(), vec![stopped])
                .await
                .unwrap();
            started.push(ListChange::Add(new_entry(
                id,
                MediaType::Movie,
                37724,
                EntryOrigin::StartedWatching,
                10,
                false,
            )));
        }
        r.store.apply_list_changes(started, 10).await.unwrap();
        let (status, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=0&to=m.206647"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        for sentence in [
            "Skyfall (2012) comes off your list and off bea's and Kim's.",
            "Spectre (2015) goes on your list and on bea's and Kim's.",
            "Your play of Skyfall (2012) moves to Spectre (2015).",
        ] {
            assert!(text.contains(sentence), "{sentence}: {text}");
        }
        assert!(!text.contains("Ada's"), "{text}");
        let bea_at = text.find("bea's play").expect("bea's play");
        let kim_at = text.find("Kim's play").expect("Kim's play");
        assert!(bea_at < kim_at, "{text}");
    }

    /// The fingerprint a confirming screen carries.
    fn drawn_of(body: &str) -> String {
        body.split(r#"name="drawn" value=""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default()
            .to_string()
    }

    /// Rule 5: when TMDB gives no answer, the screen says so in the problem colour, with no button.
    /// No change was tried, so it does not say that nothing was changed.
    #[tokio::test]
    async fn a_confirming_screen_tmdb_does_not_answer_says_so_and_has_no_button() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        r.tmdb_down.store(true, Ordering::SeqCst);
        let ui = UiService::new(r.app.clone()).with_tmdb_wait(Duration::from_millis(300));
        let resp = ui
            .handle(signed(
                get(&format!("/ui/copy/{ID}/change?file=0&to=m.206647")),
                &r.admin_token,
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"<p class="problem" role="alert">TMDB gave no answer. Try again in a minute.</p>"#
            ),
            "{body}"
        );
        assert_eq!(count(&body, "<button"), 0, "{body}");
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 39: the confirmed change answers 303 to the copy's page, which says what was done while
    /// the store agrees.
    #[tokio::test]
    async fn a_confirmed_change_is_made_and_the_page_says_so() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (_, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=1&to=m.206647"))
            .await;
        let drawn = drawn_of(&body);
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("file=1&to=m.206647&drawn={drawn}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let back = location(&resp).to_string();
        assert_eq!(back, format!("/ui/copy/{ID}?did=changed&file=1"));
        let record = r.store.get_torrent(HASH.into()).await.unwrap();
        let Files::Read(files) = &record.files else {
            unreachable!()
        };
        assert_eq!(files[1].placement, Placement::Film { tmdb_id: 206647 });
        let (_, body) = r.page(&back).await;
        let text = readable(&body);
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">Changed: Skyfall.2012.720p.mkv is now the film Spectre (2015).</p>"#
            ),
            "{body}"
        );
        assert!(text.contains("Shown as: the film Spectre (2015)"), "{text}");
        reads_as_a_copy_page_should(&body);
        // A notice the store does not agree with is not drawn.
        let (_, body) = r.page(&format!("/ui/copy/{ID}?did=changed&file=0")).await;
        assert!(!body.contains("notice"), "{body}");
    }

    /// Rule 38: a confirming form drawn from a copy that has changed since is refused with 409, and
    /// the screen as it is now under the sentence.
    #[tokio::test]
    async fn a_change_drawn_from_a_copy_that_changed_since_is_refused() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                "file=0&to=m.206647&drawn=0123456789abcdef",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"<p class="problem" role="alert">The library changed while this page was open, so nothing was changed. Look at it again.</p>"#
            ),
            "{body}"
        );
        // The screen as it is now: its sentences and a fresh fingerprint.
        assert!(
            readable(&body).contains("becomes the film Spectre (2015)."),
            "{body}"
        );
        let drawn = drawn_of(&body);
        assert_eq!(drawn.len(), 16, "{body}");
        assert_ne!(drawn, "0123456789abcdef");
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 33: "Not a film or an episode" for a title goes straight to the confirming screen, which
    /// asks TMDB nothing.
    #[tokio::test]
    async fn a_title_set_to_nothing_is_confirmed_without_tmdb() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        r.tmdb_down.store(true, Ordering::SeqCst);
        let (status, body) = r
            .page(&format!("/ui/copy/{ID}/change?title=m.37724&to=none"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            readable(&body).contains(
                "The 2 files shown as or beside Skyfall (2012) are no longer shown as a film or an episode."
            ),
            "{body}"
        );
        assert!(
            body.contains(r#"<input type="hidden" name="title" value="m.37724">"#),
            "{body}"
        );
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 11: a file beside a title set to "Not a film or an episode", in a copy that keeps a
    /// placed title, stays in the library beside the title the tree shows it with, and the
    /// confirming screen, the notice and the file's line say so.
    #[tokio::test]
    async fn a_file_beside_a_title_set_to_nothing_is_said_to_stay_beside_it() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (status, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=1&to=none"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        assert!(
            text.contains(
                "The file shown beside Skyfall (2012) stays beside it, and DMM will not read it as a film or an episode again."
            ),
            "{text}"
        );
        assert!(!text.contains("no longer shown"), "{text}");
        let drawn = drawn_of(&body);
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("file=1&to=none&drawn={drawn}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let (_, body) = r.page(location(&resp)).await;
        let text = readable(&body);
        assert!(
            text.contains(
                "Changed: DMM will not read Skyfall.2012.720p.mkv as a film or an episode again, and shows it beside Skyfall (2012)."
            ),
            "{text}"
        );
        assert!(
            text.contains("Shown as: a file beside Skyfall (2012)"),
            "{text}"
        );
        assert!(!text.contains("not a film or an episode"), "{text}");
        reads_as_a_copy_page_should(&body);
    }

    /// Rule 11: a file on nothing is shown as being beside the title whose folder the tree puts it
    /// in. The tree goes by the largest file the debrid service keeps placed on a held title, so a
    /// larger file of another title that the service keeps no data for does not count.
    #[tokio::test]
    async fn a_file_on_nothing_is_shown_beside_the_title_whose_folder_the_tree_puts_it_in() {
        use crate::torrents::fixtures::unplaced;
        const EXTRA: &str = "Skyfall.2012.1080p.BluRay/Skyfall.2012.480p.mkv";
        let r = rig().await;
        let record = added_directly(
            vec![skyfall(), film(206647, "Spectre", "2015")],
            vec![
                film_file(MAIN, 8 * GB, 206647),
                film_file(SMALL, 2 * GB, 37724),
                unplaced(EXTRA, GB),
            ],
        );
        let file = |id: u32, path: &str, bytes: u64, selected: u32| TorrentFile {
            id,
            path: path.to_string(),
            bytes,
            selected,
        };
        let listing = TorrentInfo {
            files: vec![
                file(1, MAIN, 8 * GB, 0),
                file(2, SMALL, 2 * GB, 1),
                file(3, EXTRA, GB, 1),
            ],
            ..skyfall_listing()
        };
        hold(&r.store, HASH, record.clone(), Some(listing.clone())).await;
        let shown = crate::vfs::ShownTorrent {
            fallback: crate::identification::fallback_metadata(&listing),
            placed: record.placed().unwrap(),
            info: listing,
        };
        let tree = crate::vfs::DebridVfs::build_placed(
            vec![shown],
            &crate::vfs::SelectionMap::new(),
            crate::vfs::EpisodeNames::Original,
        );
        let folders = crate::vfs::test_support::names_in(&tree, "Movies");
        let with_extra: Vec<&String> = folders
            .iter()
            .filter(|folder| {
                crate::vfs::test_support::names_in(&tree, &format!("Movies/{folder}"))
                    .iter()
                    .any(|name| name == "Skyfall.2012.480p.mkv")
            })
            .collect();
        assert_eq!(with_extra, ["Skyfall [tmdbid-37724]"]);

        let (status, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        assert!(
            text.contains("Shown as: a file beside Skyfall (2012)"),
            "{text}"
        );
        assert!(!text.contains("beside Spectre"), "{text}");
        let (status, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=2&to=m.206647"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = readable(&body);
        assert!(
            text.contains("The file shown beside Skyfall (2012) becomes the film Spectre (2015)."),
            "{text}"
        );
    }

    // ── removing a correction ──────────────────────────────────────────────

    /// Rule 13: the confirming screen of an undo that puts a file back on nothing, or beside the
    /// title it was beside, says it goes back to what DMM read it as. Removing the correction
    /// takes away the pin a "will not read it as a film or an episode again" would promise, and
    /// "becomes a file beside Skyfall (2012)" said of a file shown beside Skyfall says nothing.
    #[tokio::test]
    async fn an_undo_says_the_file_goes_back_to_what_dmm_read_it_as() {
        use crate::torrents::fixtures::unplaced;
        let cases = [
            (
                "a file DMM placed on nothing beside a film, corrected to another film",
                added_directly(
                    vec![skyfall()],
                    vec![film_file(MAIN, 8 * GB, 37724), unplaced(SMALL, 2 * GB)],
                ),
                "m.206647",
                "The file shown as the film Spectre (2015) goes back to what DMM read it as.",
            ),
            (
                "a file beside a film set to nothing",
                skyfall_copy(),
                "none",
                "The file shown beside Skyfall (2012) goes back to what DMM read it as.",
            ),
            (
                "a file of a copy with no title, corrected to a film",
                added_directly(
                    Vec::new(),
                    vec![unplaced(MAIN, 8 * GB), unplaced(SMALL, 2 * GB)],
                ),
                "m.206647",
                "The file shown as the film Spectre (2015) goes back to what DMM read it as.",
            ),
        ];
        let mut wrong = Vec::new();
        for (case, record, to, said) in cases {
            let r = rig().await;
            hold(&r.store, HASH, record, Some(skyfall_listing())).await;
            let (_, body) = r
                .page(&format!("/ui/copy/{ID}/change?file=1&to={to}"))
                .await;
            let resp = r
                .post_as(
                    &r.admin_token,
                    &format!("/ui/copy/{ID}/change"),
                    &format!("file=1&to={to}&drawn={}", drawn_of(&body)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{case}");
            let (status, body) = r.page(&format!("/ui/copy/{ID}/undo?file=1")).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            let text = readable(&body);
            let untrue = ["will not read", "no longer shown", "becomes"];
            if !text.contains(said) || untrue.iter().any(|u| text.contains(u)) {
                let sentence = text
                    .split("   ")
                    .find(|line| line.starts_with("The file shown"))
                    .unwrap_or_default()
                    .to_string();
                wrong.push((case, sentence));
            }
            reads_as_a_copy_page_should(&body);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Rule 13: removing a correction is confirmed as a change is, and the page then says so.
    #[tokio::test]
    async fn a_correction_is_removed_once_confirmed() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (_, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=1&to=m.206647"))
            .await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("file=1&to=m.206647&drawn={}", drawn_of(&body)),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);

        let (status, body) = r.page(&format!("/ui/copy/{ID}/undo?file=1")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            readable(&body).contains(
                "The file shown as the film Spectre (2015) becomes a file beside Skyfall (2012)."
            ),
            "{body}"
        );
        assert!(
            body.contains(
                r#"<button class="primary" type="submit">Remove the correction</button>"#
            ),
            "{body}"
        );
        assert!(body.contains(r#"data-busy="Removing…""#), "{body}");
        assert_eq!(count(&body, "<button"), 1, "{body}");
        reads_as_a_copy_page_should(&body);
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/undo"),
                &format!("file=1&drawn={}", drawn_of(&body)),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let back = location(&resp).to_string();
        assert_eq!(back, format!("/ui/copy/{ID}?did=undone&file=1"));
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
        assert!(r
            .store
            .corrections_of(HASH.into())
            .await
            .unwrap()
            .is_empty());
        let (_, body) = r.page(&back).await;
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">Correction removed: Skyfall.2012.720p.mkv is a file beside Skyfall (2012) again.</p>"#
            ),
            "{body}"
        );
        // A file with no correction has none to remove.
        let (status, body) = r.page(&format!("/ui/copy/{ID}/undo?file=0")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            body.contains("This file has no correction to remove."),
            "{body}"
        );
        // Nothing was tried, so the screen does not say nothing was changed.
        assert!(!body.contains("nothing was changed"), "{body}");
        assert_eq!(count(&body, "<button"), 0, "{body}");
    }

    /// Decision 3: removing one file's correction made with a whole title's removes those of every
    /// file of that act, and the notice then covers each of them.
    #[tokio::test]
    async fn removing_a_whole_titles_correction_says_every_file_is_as_dmm_read_it() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (_, body) = r
            .page(&format!("/ui/copy/{ID}/change?title=m.37724&to=m.206647"))
            .await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("title=m.37724&to=m.206647&drawn={}", drawn_of(&body)),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let (_, body) = r.page(&format!("/ui/copy/{ID}/undo?file=1")).await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/undo"),
                &format!("file=1&drawn={}", drawn_of(&body)),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let back = location(&resp).to_string();
        assert_eq!(back, format!("/ui/copy/{ID}?did=undone&files=0,1"));
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
        let (_, body) = r.page(&back).await;
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">Correction removed: the 2 files it covered are as DMM read them again.</p>"#
            ),
            "{body}"
        );
        reads_as_a_copy_page_should(&body);
    }

    // ── what the page lists ────────────────────────────────────────────────

    /// Rulings 20 and 22: a file the debrid service keeps no data for is listed with its size, says
    /// so, and gets no control; the heading's count and size are of the files the debrid service
    /// keeps.
    #[tokio::test]
    async fn a_file_the_debrid_service_keeps_no_data_for_is_listed_with_no_control() {
        let r = rig().await;
        let mut listing = skyfall_listing();
        listing.files.push(TorrentFile {
            id: 5,
            path: "Skyfall.2012.1080p.BluRay/Extras/Skyfall.Featurette.mkv".into(),
            bytes: GB,
            selected: 0,
        });
        hold(&r.store, HASH, skyfall_copy(), Some(listing)).await;
        let (status, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(status, StatusCode::OK);
        let text = readable(&body);
        assert!(body.contains("Skyfall.Featurette.mkv"), "{body}");
        assert!(text.contains("4 files, 10.1 GB."), "{text}");
        assert!(
            body.contains(r#"Skyfall.Featurette.mkv</span> <span class="size">1 GB</span>"#),
            "{body}"
        );
        assert_eq!(
            text.matches("DMM does not show this file.").count(),
            2,
            "{text}"
        );
        assert_eq!(
            text.matches("The debrid service keeps no data for this file.")
                .count(),
            1,
            "{text}"
        );
        // The two video files the record holds and the title have their controls; the file with
        // no data has none.
        assert_eq!(count(&body, ">Change</a>"), 3, "{body}");
        assert!(!body.contains("file=2"), "{body}");
        reads_as_a_copy_page_should(&body);
    }

    /// Ruling 4: with no listing stored, the corrections are paired with every file of the record
    /// at once, so of two files of one name and size in two folders, the one correction that
    /// names neither folder is drawn on one file.
    #[tokio::test]
    async fn one_correction_of_two_files_of_one_name_and_size_is_drawn_on_one() {
        let r = rig().await;
        let record = added_directly(
            Vec::new(),
            vec![
                crate::torrents::fixtures::unplaced("Holiday/One/Clip.mkv", GB),
                crate::torrents::fixtures::unplaced("Holiday/Two/Clip.mkv", GB),
            ],
        );
        hold(&r.store, HASH, record, None).await;
        r.store
            .put_corrections(
                HASH.into(),
                vec![correction(
                    "Clip.mkv",
                    GB,
                    Placement::Film { tmdb_id: 37724 },
                    Placement::Nothing { beside: None },
                )],
            )
            .await
            .unwrap();
        let (_, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(count(&body, "Corrected by"), 1, "{body}");
        assert_eq!(count(&body, "Remove this correction"), 1, "{body}");
    }

    // ── refusals ───────────────────────────────────────────────────────────

    /// A refused change or removal whose copy then cannot be read again answers 503, "Copy
    /// unavailable", and logs it at warn with no hash.
    #[tokio::test]
    async fn a_refused_post_whose_copy_cannot_be_read_again_answers_503() {
        for (step, form) in [
            ("change", "file=0&to=m.206647&drawn=0123456789abcdef"),
            ("undo", "file=1&drawn=0123456789abcdef"),
        ] {
            let r = rig().await;
            skyfall_held(&r.store).await;
            // A correction of the 720p file, for the removal to be drawn from.
            let (_, body) = r
                .page(&format!("/ui/copy/{ID}/change?file=1&to=m.206647"))
                .await;
            let resp = r
                .post_as(
                    &r.admin_token,
                    &format!("/ui/copy/{ID}/change"),
                    &format!("file=1&to=m.206647&drawn={}", drawn_of(&body)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            // The page's own read of the copy and the plan's succeed; the read after the
            // refusal fails.
            r.store.fail_torrent_reads_after(2);
            let path = format!("/ui/copy/{ID}/{step}");
            let (resp, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                r.post_as(&r.admin_token, &path, form),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{step}");
            let body = body_text(resp).await;
            assert!(body.contains("<h1>Copy unavailable</h1>"), "{step}: {body}");
            // The line only the read after the refusal writes, not the first read's.
            assert!(
                logs.contains("could not read the records again after a refusal"),
                "{step}: {logs}"
            );
            assert!(!logs.contains(HASH), "{step}: {logs}");
            assert!(!logs.contains(ID), "{step}: {logs}");
        }
    }

    /// A change refused because a read failed says so in the problem colour, in a sentence that
    /// fits a change that was tried, with 503.
    #[tokio::test]
    async fn a_change_refused_for_a_failed_read_says_nothing_was_changed() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        r.store
            .put_raw_row("corrections", HASH, b"not a correction");
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                "file=0&to=m.206647&drawn=0123456789abcdef",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"<p class="problem" role="alert">Something DMM needs to read for this copy could not be read, so nothing was changed.</p>"#
            ),
            "{body}"
        );
        assert_eq!(count(&body, "<button"), 0, "{body}");
    }

    /// Rule 38: a fingerprint drawn for one file, sent with another, is refused with 409 and
    /// nothing is written.
    #[tokio::test]
    async fn a_fingerprint_drawn_for_another_file_is_refused() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (_, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=1&to=m.206647"))
            .await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("file=0&to=m.206647&drawn={}", drawn_of(&body)),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
        assert!(r
            .store
            .corrections_of(HASH.into())
            .await
            .unwrap()
            .is_empty());
    }

    /// Rule 38: a copy that changed between the confirming screen and the press is not changed
    /// again, and the screen is drawn as it is now.
    #[tokio::test]
    async fn a_copy_changed_between_the_screen_and_the_press_is_refused() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let (_, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=1&to=m.206647"))
            .await;
        let stale = drawn_of(&body);
        // Meanwhile another change of the other file is made.
        let (_, other) = r
            .page(&format!("/ui/copy/{ID}/change?file=0&to=m.206647"))
            .await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("file=0&to=m.206647&drawn={}", drawn_of(&other)),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let now = r.store.get_torrent(HASH.into()).await.unwrap();
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                &format!("file=1&to=m.206647&drawn={stale}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(
            body.contains("The library changed while this page was open"),
            "{body}"
        );
        assert_ne!(drawn_of(&body), stale, "{body}");
        assert_eq!(r.store.get_torrent(HASH.into()).await.unwrap(), now);
    }

    /// Rule 38: the removal of a correction drawn before the copy changed is refused, and the
    /// correction stays.
    #[tokio::test]
    async fn a_stale_removal_of_a_correction_is_refused() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let mut stale = String::new();
        for file in [1, 0] {
            let (_, body) = r
                .page(&format!("/ui/copy/{ID}/change?file={file}&to=m.206647"))
                .await;
            let resp = r
                .post_as(
                    &r.admin_token,
                    &format!("/ui/copy/{ID}/change"),
                    &format!("file={file}&to=m.206647&drawn={}", drawn_of(&body)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{file}");
            if file == 1 {
                // The removal's screen, drawn before the second change.
                let (_, undo) = r.page(&format!("/ui/copy/{ID}/undo?file=1")).await;
                stale = drawn_of(&undo);
                assert_eq!(stale.len(), 16, "{undo}");
            }
        }
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/undo"),
                &format!("file=1&drawn={stale}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(r.store.corrections_of(HASH.into()).await.unwrap().len(), 2);
    }

    /// A season or episode sent that is not numbers answers 422 with the season and episode
    /// screen, and nothing is written.
    #[tokio::test]
    async fn a_malformed_season_sent_answers_422() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                "file=0&to=s.1396&season=one&episode=2&drawn=0123456789abcdef",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_text(resp).await;
        assert!(
            body.contains("Give the season and the episode as numbers"),
            "{body}"
        );
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
    }

    /// Rule 10: an episode TMDB does not list answers 422 with the sentence that says so, on the
    /// screen and after the press, with no button. Only after the press does it say nothing was
    /// changed.
    #[tokio::test]
    async fn an_episode_tmdb_does_not_list_answers_422() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let loaded = "TMDB lists no such season or episode of that show.";
        let sentence = "TMDB lists no such season or episode of that show, so nothing was changed.";
        let (status, body) = r
            .page(&format!(
                "/ui/copy/{ID}/change?file=0&to=s.1396&season=1&episode=9"
            ))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains(loaded), "{body}");
        assert!(!body.contains("nothing was changed"), "{body}");
        assert_eq!(count(&body, "<button"), 0, "{body}");
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/change"),
                "file=0&to=s.1396&season=1&episode=9&last=9&drawn=0123456789abcdef",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_text(resp).await;
        assert!(body.contains(sentence), "{body}");
        assert_eq!(count(&body, "<button"), 0, "{body}");
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
    }

    /// Rule 5: a change refused because TMDB gave no answer is drawn without asking TMDB again,
    /// so the press waits no longer than one bound.
    #[tokio::test]
    async fn a_change_tmdb_does_not_answer_asks_it_once() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        r.tmdb_down.store(true, Ordering::SeqCst);
        let ui = UiService::new(r.app.clone()).with_tmdb_wait(Duration::from_millis(300));
        let resp = ui
            .handle(signed(
                post(
                    &format!("/ui/copy/{ID}/change"),
                    "file=0&to=m.206647&drawn=0123456789abcdef",
                ),
                &r.admin_token,
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"<p class="problem" role="alert">TMDB gave no answer, so nothing was changed. Try again in a minute.</p>"#
            ),
            "{body}"
        );
        assert_eq!(count(&body, "<button"), 0, "{body}");
        assert_eq!(r.tmdb_asked.load(Ordering::SeqCst), 1);
    }

    /// Who is signed out is sent to sign in from each address, and a form they send answers 401,
    /// with nothing of the copy.
    #[tokio::test]
    async fn a_signed_out_visitor_is_sent_to_sign_in_from_every_address() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        for path in [
            format!("/ui/copy/{ID}"),
            format!("/ui/copy/{ID}/change?file=0"),
            format!("/ui/copy/{ID}/change?file=0&to=m.206647"),
            format!("/ui/copy/{ID}/undo?file=0"),
        ] {
            let resp = r.ui.handle(get(&path)).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
            assert!(location(&resp).starts_with("/ui/signin?next="), "{path}");
        }
        for path in [
            format!("/ui/copy/{ID}/change"),
            format!("/ui/copy/{ID}/undo"),
        ] {
            let resp =
                r.ui.handle(post(&path, "file=0&to=none&drawn=0000000000000000"))
                    .await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert!(!body_text(resp).await.contains(FOLDER), "{path}");
        }
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
    }

    /// A file name, a title and a query with markup in them are drawn as text, in a sentence, a
    /// line and a field alike.
    #[tokio::test]
    async fn markup_in_a_file_name_a_title_or_a_query_is_drawn_as_text() {
        let r = rig().await;
        let record = added_directly(
            vec![skyfall()],
            vec![film_file("<b>Clip</b> & \"Cut\".mkv", 8 * GB, 37724)],
        );
        hold(&r.store, HASH, record, None).await;
        let (_, body) = r.page(&format!("/ui/copy/{ID}")).await;
        assert!(!body.contains("<b>Clip</b>"), "{body}");
        assert!(
            body.contains("&lt;b&gt;Clip&lt;/b&gt; &amp; &quot;Cut&quot;.mkv"),
            "{body}"
        );
        let (status, body) = r
            .page(&format!("/ui/copy/{ID}/change?file=0&to=m.999"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("<i>Jerry</i>"), "{body}");
        assert!(!body.contains("<b>Clip</b>"), "{body}");
        assert!(
            body.contains("becomes the film Tom &amp; &lt;i&gt;Jerry&lt;/i&gt; (2021)."),
            "{body}"
        );
        let (_, body) = r
            .page(&format!(
                "/ui/copy/{ID}/change?file=0&q=%22%3E%3Cscript%3Ex%3C%2Fscript%3E"
            ))
            .await;
        assert!(!body.contains("<script>x</script>"), "{body}");
        assert!(
            body.contains(r#"value="&quot;&gt;&lt;script&gt;x&lt;/script&gt;""#),
            "{body}"
        );
    }

    /// The notice after a change of a whole title says what was done to every file it moved.
    #[tokio::test]
    async fn the_notice_of_a_whole_titles_change_names_every_file_it_moved() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        // Spectre's record, as the search for it writes one.
        r.store
            .put_title(
                MediaType::Movie,
                206647,
                crate::titles::TitleRecord {
                    title: "Spectre".into(),
                    year: Some("2015".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // Skyfall becomes Spectre, then Spectre becomes another film: each notice names the
        // title the admin changed, not what DMM showed the files as before any correction.
        let mut wrong = Vec::new();
        for (from, to, said) in [
            (
                "m.37724",
                "m.206647",
                "Changed: the 2 files of Skyfall (2012) are now the film Spectre (2015) and files beside it.",
            ),
            (
                "m.206647",
                "m.999",
                "Changed: the 2 files of Spectre (2015) are now the film Tom &amp; &lt;i&gt;Jerry&lt;/i&gt; (2021) and files beside it.",
            ),
        ] {
            let (_, body) = r
                .page(&format!("/ui/copy/{ID}/change?title={from}&to={to}"))
                .await;
            let resp = r
                .post_as(
                    &r.admin_token,
                    &format!("/ui/copy/{ID}/change"),
                    &format!("title={from}&to={to}&drawn={}", drawn_of(&body)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{from}");
            let back = location(&resp).to_string();
            let (_, body) = r.page(&back).await;
            let notice = body
                .split(r#"<p class="notice good" role="status">"#)
                .nth(1)
                .and_then(|rest| rest.split("</p>").next())
                .unwrap_or_default()
                .to_string();
            if notice != said || !back.contains(&format!("title={from}")) {
                wrong.push((back, notice));
            }
            reads_as_a_copy_page_should(&body);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // A notice the store does not agree with is not drawn.
        let (_, body) = r
            .page(&format!(
                "/ui/copy/{ID}?did=changed&title=m.37724&files=0,7"
            ))
            .await;
        assert!(!body.contains("notice"), "{body}");
    }

    // ── the sentences ──────────────────────────────────────────────────────

    /// The sentences of a plan name no file and no release: a member's screen draws them too.
    #[tokio::test]
    async fn the_sentences_name_no_file() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        let subject = crate::correcting::Subject::File {
            hash: HASH.into(),
            path: SMALL.into(),
        };
        let plan = crate::correcting::plan(
            &r.app,
            &r.admin,
            &subject,
            Some(&crate::correcting::Target::Film(206647)),
            crate::now_unix_secs(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let (users, listings) = (HashMap::new(), HashMap::new());
        let said = sentences_for(&plan, &users, &listings, None, &|_| None, None);
        assert!(!said.is_empty());
        for sentence in &said {
            assert!(!sentence.contains("Skyfall.2012"), "{sentence}");
            assert!(!sentence.contains(".mkv"), "{sentence}");
        }
        assert_eq!(
            said[0],
            "The file shown beside Skyfall (2012) becomes the film Spectre (2015)."
        );
    }

    // ── mark as bad ────────────────────────────────────────────────────────

    const PACK: &str = "facade0123456789facade0123456789facade01";
    const PACK_ID: &str = "facade0123456789";
    const PACK_FOLDER: &str = "Breaking.Bad.S02.1080p.BluRay";

    /// A season pack of Breaking Bad's second season, added at the debrid service: a file for each
    /// of S02E01 and S02E02, an extra shown beside the show, one file of S02E03 and S02E04, and one
    /// of S02E05.
    fn pack_copy() -> TorrentRecord {
        let path = |name: &str| format!("{PACK_FOLDER}/Breaking.Bad.{name}.mkv");
        added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![
                episode_file(&path("S02E01"), 2 * GB, 1396, &[(2, 1)]),
                episode_file(&path("S02E02"), 2 * GB, 1396, &[(2, 2)]),
                beside(
                    &path("S02.Extras"),
                    GB / 2,
                    crate::scraper::MediaKind::Series,
                    1396,
                ),
                episode_file(&path("S02E03E04"), 3 * GB, 1396, &[(2, 3), (2, 4)]),
                episode_file(&path("S02E05"), 2 * GB, 1396, &[(2, 5)]),
            ],
        )
    }

    /// The pack in the library, serving each of its five episodes.
    async fn pack_held(store: &Store) {
        hold(store, PACK, pack_copy(), None).await;
        for e in 1..=5 {
            store
                .put_selection(
                    crate::store::episode_slot(1396, 2, e),
                    crate::store::SelectionEntry {
                        hash: PACK.into(),
                        file_path: format!("{PACK_FOLDER}/Breaking.Bad.S02E0{e}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
    }

    /// Skyfall's copy in the library, serving the film.
    async fn skyfall_served(store: &Store) {
        skyfall_held(store).await;
        store
            .put_selection(
                crate::store::movie_slot(37724),
                crate::store::SelectionEntry {
                    hash: HASH.into(),
                    file_path: MAIN.into(),
                },
            )
            .await
            .unwrap();
    }

    /// The links of the page to the form that marks something as bad, as `(href, words)`.
    fn mark_links(body: &str) -> Vec<(String, String)> {
        let link =
            regex::Regex::new(r#"<a href="([^"]*/bad[^"]*)"(?: aria-label="[^"]*")?>([^<]*)</a>"#)
                .unwrap();
        link.captures_iter(main_of(body))
            .map(|c| (c[1].replace("&amp;", "&"), c[2].to_string()))
            .collect()
    }

    /// The turned-away rows of the release `hash`.
    async fn rows_of(store: &Store, hash: &str) -> Vec<crate::turned_away::TurnedAwayRow> {
        let mut rows = store.try_turned_away().await.unwrap().of(hash).to_vec();
        rows.sort_by_key(|r| format!("{:?}", r.scope));
        rows
    }

    /// Rule 22: the copy page has "Mark as bad" for the copy, and "Mark this episode as bad" on
    /// each file placed on an episode; a film's file and a file beside a show have none of their
    /// own.
    #[tokio::test]
    async fn the_copy_page_offers_mark_as_bad_for_the_copy_and_each_episode_file() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        pack_held(&r.store).await;
        let (_, film) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(
            mark_links(&film),
            vec![(format!("/ui/copy/{ID}/bad"), "Mark as bad".to_string())]
        );
        reads_as_a_copy_page_should(&film);
        let (_, pack) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        let base = format!("/ui/copy/{PACK_ID}/bad");
        let mut wanted = vec![(base.clone(), "Mark as bad".to_string())];
        for file in [0, 1, 3, 4] {
            wanted.push((
                format!("{base}?file={file}"),
                "Mark this episode as bad".to_string(),
            ));
        }
        assert_eq!(mark_links(&pack), wanted);
        assert_wording(&pack);
    }

    /// A form whose records cannot be read says what the mark does and nothing of what DMM does
    /// next, since a guess could say a replacement is fetched when none is.
    #[tokio::test]
    async fn a_form_whose_records_cannot_be_read_says_nothing_of_what_is_fetched() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        // The page's own read of the copy succeeds, and every later read of the records fails.
        r.store.fail_torrent_reads_after(1);
        let (status, body) = r.page(&format!("/ui/copy/{ID}/bad")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains("DMM never fetches this release again."),
            "{body}"
        );
        for said in [FETCHES_A_REPLACEMENT, NOBODY_LISTS_IT, NOT_UNTIL_SETUP] {
            assert!(!body.contains(said), "{said}: {body}");
        }
    }

    /// Rule 22: the form asks why, with the five reasons as radio buttons, one filled button that
    /// waits as "Marking…", and the way back to the copy. A file that is not an episode's, or no
    /// file of the copy, is not found.
    #[tokio::test]
    async fn the_form_asks_why_with_five_reasons_and_one_filled_button() {
        let r = rig().await;
        skyfall_held(&r.store).await;
        pack_held(&r.store).await;
        let radios = regex::Regex::new(
            r#"<input type="radio" name="reason" value="([a-z-]+)" required>\s*([^<]+)</label>"#,
        )
        .unwrap();
        for (path, heading, file) in [
            (format!("/ui/copy/{ID}/bad"), "Mark as bad", None),
            (format!("/ui/copy/{PACK_ID}/bad"), "Mark as bad", None),
            (
                format!("/ui/copy/{PACK_ID}/bad?file=3"),
                "Mark this episode as bad",
                Some("3"),
            ),
        ] {
            let (status, body) = r.page(&path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(body.contains(&format!("<h1>{heading}</h1>")), "{body}");
            let reasons: Vec<(String, String)> = radios
                .captures_iter(&body)
                .map(|c| (c[1].to_string(), c[2].trim().to_string()))
                .collect();
            assert_eq!(
                reasons,
                [
                    ("wrong-language", "Wrong language"),
                    ("poor-picture", "Poor picture"),
                    ("poor-sound", "Poor sound"),
                    ("wrong-version", "Wrong version or cut"),
                    ("something-else", "Something else"),
                ]
                .map(|(v, w)| (v.to_string(), w.to_string()))
                .to_vec(),
                "{body}"
            );
            assert_eq!(
                crate::ui::test_support::filled_buttons(&body),
                ["Mark as bad"],
                "{body}"
            );
            let copy = path.split("/bad").next().unwrap();
            assert!(
                body.contains(&format!(
                    r#"<form class="fields" method="post" action="{copy}/bad" data-busy="Marking…">"#
                )),
                "{body}"
            );
            assert!(
                body.contains(&format!(r#"<a href="{copy}">Back to the copy</a>"#)),
                "{body}"
            );
            assert_eq!(
                body.contains(r#"<input type="hidden" name="file" value="3">"#),
                file.is_some(),
                "{body}"
            );
            reads_as_a_copy_page_should(&body);
        }
        let (_, body) = r.page(&format!("/ui/copy/{PACK_ID}/bad?file=3")).await;
        let text = readable(&body);
        assert!(text.contains("Breaking.Bad.S02E03E04.mkv"), "{text}");
        assert!(
            text.contains("DMM never fetches this release again for S02E03 to S02E04."),
            "{text}"
        );
        let (_, body) = r.page(&format!("/ui/copy/{ID}/bad")).await;
        assert!(
            readable(&body).contains("DMM never fetches this release again."),
            "{body}"
        );
        for path in [
            format!("/ui/copy/{PACK_ID}/bad?file=2"),
            format!("/ui/copy/{PACK_ID}/bad?file=9"),
            format!("/ui/copy/{PACK_ID}/bad?file=x"),
            format!("/ui/copy/{ID}/bad?file=0"),
        ] {
            let (status, _) = r.page(&path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    /// Rules 23 and 25: marking the whole copy writes one row of everything with the titles its
    /// record holds, and leads back to the copy, whose page says what DMM does next. The copy keeps
    /// every slot it fills, and its record is as it was.
    #[tokio::test]
    async fn marking_the_whole_copy_turns_it_away_for_everything_and_keeps_its_slots() {
        let r = rig().await;
        skyfall_served(&r.store).await;
        let selection = r.store.all_selection().await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{ID}/bad"),
                "reason=poor-sound",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let back = location(&resp).to_string();
        assert_eq!(back, format!("/ui/copy/{ID}?did=bad"));
        let rows = rows_of(&r.store, HASH).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row.hash, HASH);
        assert_eq!(row.scope, crate::turned_away::Scope::Everything);
        assert_eq!(
            row.titles,
            vec![TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: 37724
            }]
        );
        assert_eq!(row.reason, crate::turned_away::Reason::PoorSound);
        assert_eq!(row.by, r.admin.id);
        assert_eq!(row.by_name, "Ada");
        assert_eq!(row.name.as_deref(), Some(FOLDER));
        assert_eq!(r.store.all_selection().await, selection);
        assert_eq!(
            r.store.get_torrent(HASH.into()).await.unwrap(),
            skyfall_copy()
        );
        let (_, body) = r.page(&back).await;
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">Marked as bad. DMM fetches a replacement and keeps this copy until one passes its checks.</p>"#
            ),
            "{body}"
        );
        let text = readable(&body);
        assert!(
            text.contains(&format!(
                "Marked as bad by Ada on {}: Poor sound.",
                short_date(row.at)
            )),
            "{text}"
        );
        // Marked for everything, it offers no mark of its own any more.
        assert!(mark_links(&body).is_empty(), "{body}");
        reads_as_a_copy_page_should(&body);
        // A notice the store does not agree with is not drawn.
        let (_, body) = r.page(&format!("/ui/copy/{ID}?did=bad&file=0")).await;
        assert!(!body.contains("notice"), "{body}");
    }

    /// Rules 23, 25 and 29: marking one file of a pack turns the release away for its episodes
    /// only, one row each, and the notice leads to the first of them on the show's page; marking
    /// the whole pack turns it away for every episode. The pack keeps every slot it fills.
    #[tokio::test]
    async fn marking_one_episode_file_of_a_pack_turns_it_away_for_those_episodes_only() {
        use crate::turned_away::Scope;
        let r = rig().await;
        pack_held(&r.store).await;
        let selection = r.store.all_selection().await;
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{PACK_ID}/bad"),
                "file=3&reason=wrong-language",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let back = location(&resp).to_string();
        assert_eq!(back, format!("/ui/copy/{PACK_ID}?did=bad&file=3"));
        let rows = rows_of(&r.store, PACK).await;
        let scopes: Vec<Scope> = rows.iter().map(|row| row.scope).collect();
        let episode = |e| Scope::Episode {
            show: 1396,
            season: 2,
            episode: e,
        };
        assert_eq!(scopes, vec![episode(3), episode(4)]);
        assert!(rows
            .iter()
            .all(|row| row.reason == crate::turned_away::Reason::WrongLanguage));
        let turned = r.store.try_turned_away().await.unwrap();
        assert!(turned.refuses(PACK, MediaKind::Series, 1396, &[(2, 3)]));
        assert!(!turned.refuses(PACK, MediaKind::Series, 1396, &[(2, 1)]));
        assert!(!turned.refuses(PACK, MediaKind::Series, 1396, &[(2, 5)]));
        assert_eq!(r.store.all_selection().await, selection);
        let (_, body) = r.page(&back).await;
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">S02E03 to S02E04 marked as bad. DMM fetches a replacement and keeps this copy until one passes its checks.</p>"#
            ),
            "{body}"
        );
        assert!(
            body.contains(
                r#"<a href="/ui/title/s/1396?season=2&amp;episode=3#releases">Pick another release for S02E03</a>"#
            ),
            "{body}"
        );
        let text = readable(&body);
        let on = short_date(rows[0].at);
        for e in [3, 4] {
            let line = format!("S02E0{e} marked as bad by Ada on {on}: Wrong language.");
            assert!(text.contains(&line), "{line}: {text}");
        }
        // The file marked offers no mark of its own; the others and the whole copy still do.
        let links: Vec<String> = mark_links(&body)
            .into_iter()
            .map(|(href, _)| href)
            .collect();
        let base = format!("/ui/copy/{PACK_ID}/bad");
        assert_eq!(
            links,
            vec![
                base.clone(),
                format!("{base}?file=0"),
                format!("{base}?file=1"),
                format!("{base}?file=4"),
            ]
        );
        reads_as_a_copy_page_should(&body);

        // The whole pack, marked, is turned away for every episode it holds.
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{PACK_ID}/bad"),
                "reason=poor-picture",
            )
            .await;
        assert_eq!(location(&resp), format!("/ui/copy/{PACK_ID}?did=bad"));
        let rows = rows_of(&r.store, PACK).await;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().any(|row| row.scope == Scope::Everything));
        let turned = r.store.try_turned_away().await.unwrap();
        for e in 1..=5 {
            assert!(turned.refuses(PACK, MediaKind::Series, 1396, &[(2, e)]));
        }
        assert_eq!(r.store.all_selection().await, selection);
    }

    /// The episode monitor never fetches a special, so a mark of a special's file says nothing is
    /// fetched for it, on the form and in the notice, and still leads to the show's page.
    #[tokio::test]
    async fn a_mark_of_a_special_says_nothing_is_fetched_for_it() {
        let r = rig().await;
        let special = "5bec1a15bec1a15bec1a15bec1a15bec1a15bec1";
        let special_id = &special[..16];
        hold(
            &r.store,
            special,
            added_directly(
                vec![show(1396, "Breaking Bad", "2008")],
                vec![episode_file(
                    "Breaking.Bad.S00E01.Pilot.Extended.mkv",
                    2 * GB,
                    1396,
                    &[(0, 1)],
                )],
            ),
            None,
        )
        .await;
        let path = format!("/ui/copy/{special_id}/bad");
        let (status, body) = r.page(&format!("{path}?file=0")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains(NO_SPECIALS), "{body}");
        assert!(!body.contains(FETCHES_A_REPLACEMENT), "{body}");
        let resp = r
            .post_as(&r.admin_token, &path, "file=0&reason=poor-sound")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let (_, body) = r.page(location(&resp)).await;
        assert!(
            body.contains(&format!(
                r#"<p class="notice good" role="status">S00E01 marked as bad. {NO_SPECIALS}</p>"#
            )),
            "{body}"
        );
        assert!(
            body.contains(r#"<a href="/ui/title/s/1396?season=0&amp;episode=1#releases">"#),
            "{body}"
        );
    }

    /// The episode monitor never fetches an episode every lister has watched, unless one of them
    /// keeps the show forever: a mark of such an episode says so, and once a lister keeps the
    /// show forever it promises the replacement again.
    #[tokio::test]
    async fn a_mark_of_an_episode_every_lister_watched_says_nothing_is_fetched_for_it() {
        let r = rig().await;
        pack_held(&r.store).await;
        let jo = person(&r.store, "Jo", Role::User).await;
        for user in [&r.admin.id, &jo.id] {
            let entry = new_entry(user, MediaType::Show, 1396, EntryOrigin::Ui, 10, false);
            r.store
                .apply_list_changes(vec![ListChange::Add(entry)], 10)
                .await
                .unwrap();
        }
        let watched = |episode| crate::watch_state::WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: 1396,
            item: crate::watch_state::ItemWatch {
                season: 2,
                episode,
                played: true,
                position_secs: 0,
                last_played_at: Some(1_700_000_100),
            },
        };
        // Both listers watched S02E05; only Ada watched S02E02.
        r.store
            .merge_watch(r.admin.id.clone(), vec![watched(5), watched(2)])
            .await
            .unwrap();
        r.store
            .merge_watch(jo.id.clone(), vec![watched(5)])
            .await
            .unwrap();
        let path = format!("/ui/copy/{PACK_ID}/bad");
        let (_, body) = r.page(&format!("{path}?file=4")).await;
        assert!(body.contains(ALL_WATCHED), "{body}");
        assert!(!body.contains(FETCHES_A_REPLACEMENT), "{body}");
        let (_, body) = r.page(&format!("{path}?file=1")).await;
        assert!(body.contains(FETCHES_A_REPLACEMENT), "{body}");
        assert!(!body.contains(ALL_WATCHED), "{body}");

        let resp = r
            .post_as(&r.admin_token, &path, "file=4&reason=poor-sound")
            .await;
        let (_, body) = r.page(location(&resp)).await;
        assert!(
            body.contains(&format!(
                r#"<p class="notice good" role="status">S02E05 marked as bad. {ALL_WATCHED}</p>"#
            )),
            "{body}"
        );

        // Plays that cannot be read give no sentence of what is fetched.
        r.store.fail_watch_reads(usize::MAX);
        let (_, body) = r.page(&format!("{path}?file=4")).await;
        r.store.fail_watch_reads(0);
        assert!(!body.contains(ALL_WATCHED), "{body}");
        assert!(!body.contains(FETCHES_A_REPLACEMENT), "{body}");

        // Jo keeps the show forever: an episode the library owned is fetched again.
        let kept = ListChange::SetKeep {
            user_id: jo.id.clone(),
            media_type: MediaType::Show,
            tmdb_id: 1396,
            keep: true,
        };
        r.store.apply_list_changes(vec![kept], 30).await.unwrap();
        let (_, body) = r.page(&format!("/ui/copy/{PACK_ID}?did=bad&file=4")).await;
        assert!(
            body.contains(&format!(
                r#"<p class="notice good" role="status">S02E05 marked as bad. {FETCHES_A_REPLACEMENT}</p>"#
            )),
            "{body}"
        );
    }

    /// A mark sent again, from a stale form or a second tab, of what is already marked leaves the
    /// first mark as it is: its reason, its admin and its date.
    #[tokio::test]
    async fn a_mark_sent_again_leaves_the_first_one_as_it_is() {
        use crate::turned_away::{Reason, Scope, TurnedAwayRow};
        let r = rig().await;
        pack_held(&r.store).await;
        // Alex marked S02E05 and then the whole pack, long ago.
        let row = |scope, reason| TurnedAwayRow {
            hash: PACK.into(),
            name: Some("Breaking.Bad.S02.1080p.BluRay.x264".into()),
            scope,
            titles: Vec::new(),
            reason,
            by: "alex-id".into(),
            by_name: "Alex".into(),
            at: 1_000,
        };
        let episode = Scope::Episode {
            show: 1396,
            season: 2,
            episode: 5,
        };
        r.store
            .turn_away(vec![
                row(episode, Reason::PoorSound),
                row(Scope::Everything, Reason::PoorPicture),
            ])
            .await
            .unwrap();
        let first = rows_of(&r.store, PACK).await;
        let path = format!("/ui/copy/{PACK_ID}/bad");
        for form in ["file=4&reason=wrong-language", "reason=something-else"] {
            let resp = r.post_as(&r.admin_token, &path, form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{form}");
        }
        assert_eq!(rows_of(&r.store, PACK).await, first);
    }

    /// Rule 22: a mark sent with no reason, or one the form does not offer, is drawn again with the
    /// refusal, and nothing is written.
    #[tokio::test]
    async fn a_mark_with_no_reason_is_asked_again_and_writes_nothing() {
        let r = rig().await;
        pack_held(&r.store).await;
        for form in ["file=3", "file=3&reason=turned-away", "reason="] {
            let resp = r
                .post_as(&r.admin_token, &format!("/ui/copy/{PACK_ID}/bad"), form)
                .await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{form}");
            let body = body_text(resp).await;
            assert!(
                body.contains(r#"<p class="problem" role="alert">Choose why it is bad.</p>"#),
                "{form}: {body}"
            );
            assert_eq!(
                crate::ui::test_support::filled_buttons(&body),
                ["Mark as bad"]
            );
        }
        let resp = r
            .post_as(
                &r.admin_token,
                &format!("/ui/copy/{PACK_ID}/bad"),
                "file=2&reason=poor-sound",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(rows_of(&r.store, PACK).await.is_empty());
    }

    /// A mark whose write fails says so with 503, "Not marked", and leads back to the copy; once
    /// the store writes again, the copy is as it was, unmarked and offering its mark.
    #[tokio::test]
    async fn a_mark_that_cannot_be_saved_says_so_and_marks_nothing() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let r = rig_with(before_setup_on(store, None).await).await;
        pack_held(&r.store).await;
        let path = format!("/ui/copy/{PACK_ID}/bad");
        switch.arm_after(0, 1);
        let resp = r
            .post_as(&r.admin_token, &path, "file=3&reason=poor-sound")
            .await;
        switch.disarm();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains("Not marked"), "{body}");
        assert!(
            body.contains(&format!(
                r#"<a href="/ui/copy/{PACK_ID}">Back to the copy.</a>"#
            )),
            "{body}"
        );
        assert!(rows_of(&r.store, PACK).await.is_empty());
        let (_, page) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        assert!(
            page.contains(&format!(r#"<a href="{path}">Mark as bad</a>"#)),
            "{page}"
        );
    }

    /// Rule 33: a member is refused each address of a mark, GET and POST, with 403, and who is
    /// signed out is sent to sign in, or answered 401 for a form; nothing is written.
    #[tokio::test]
    async fn a_member_or_a_visitor_signed_out_cannot_mark_a_copy_as_bad() {
        let r = rig().await;
        pack_held(&r.store).await;
        for path in [
            format!("/ui/copy/{PACK_ID}/bad"),
            format!("/ui/copy/{PACK_ID}/bad?file=3"),
        ] {
            let (status, body) = r.get_as(&r.member_token, &path).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            assert!(!body.contains("Mark as bad"), "{body}");
            assert!(
                body.contains("Only an admin can change a copy or mark it as bad."),
                "{body}"
            );
            let resp = r.ui.handle(get(&path)).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
            assert!(location(&resp).starts_with("/ui/signin?next="), "{path}");
        }
        let path = format!("/ui/copy/{PACK_ID}/bad");
        for form in ["reason=poor-sound", "file=3&reason=poor-sound"] {
            let resp = r.post_as(&r.member_token, &path, form).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{form}");
            let body = body_text(resp).await;
            assert!(
                body.contains("Only an admin can change a copy or mark it as bad."),
                "{body}"
            );
            let resp = r.ui.handle(post(&path, form)).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{form}");
        }
        assert!(r.store.try_turned_away().await.unwrap().rows.is_empty());
    }

    /// Rule 32: a mark of a copy of a title that is leaving, or that only came along inside a set,
    /// turns the release away and says that nothing is fetched; and a show's page gets no link to
    /// pick another release.
    #[tokio::test]
    async fn a_mark_of_a_title_nobody_lists_says_nothing_is_fetched() {
        use crate::torrents::fixtures::fetched;
        use crate::vfs::MediaType;
        let r = rig().await;
        pack_held(&r.store).await;
        // Breaking Bad and Spectre left the admin's list, and are leaving.
        for (media_type, id) in [(MediaType::Show, 1396), (MediaType::Movie, 206647)] {
            let entry = new_entry(
                &r.admin.id,
                media_type.clone(),
                id,
                EntryOrigin::Ui,
                10,
                false,
            );
            r.store
                .apply_list_changes(vec![ListChange::Add(entry)], 10)
                .await
                .unwrap();
            r.store
                .apply_list_changes(
                    vec![ListChange::Remove {
                        user_id: r.admin.id.clone(),
                        media_type: media_type.clone(),
                        tmdb_id: id,
                        reason: crate::watchlist::LeftReason::Removed,
                    }],
                    20,
                )
                .await
                .unwrap();
            assert!(r
                .store
                .try_leaving_since(media_type, id)
                .await
                .unwrap()
                .is_some());
        }
        // Skyfall is held only inside a set DMM fetched for Spectre.
        let spectre = film(206647, "Spectre", "2015");
        let set = fetched(
            &spectre,
            vec![spectre.clone(), skyfall()],
            vec![
                film_file("Spectre.mkv", 8 * GB, 206647),
                film_file("Skyfall.mkv", 8 * GB, 37724),
            ],
        );
        let set_hash = "5e7005e7005e7005e7005e7005e7005e7005e700";
        hold(&r.store, set_hash, set, None).await;
        for (path, form, back, notice) in [
            (
                format!("/ui/copy/{PACK_ID}/bad"),
                "file=0&reason=poor-sound",
                format!("/ui/copy/{PACK_ID}?did=bad&file=0"),
                "S02E01 marked as bad. Nothing is fetched, since nobody lists it.",
            ),
            (
                "/ui/copy/5e7005e7005e7005/bad".to_string(),
                "reason=wrong-version",
                "/ui/copy/5e7005e7005e7005?did=bad".to_string(),
                "Marked as bad. Nothing is fetched, since nobody lists it.",
            ),
        ] {
            let (_, form_page) = r.page(&path).await;
            assert!(
                readable(&form_page).contains("Nothing is fetched, since nobody lists it."),
                "{form_page}"
            );
            let resp = r.post_as(&r.admin_token, &path, form).await;
            assert_eq!(location(&resp), back);
            let (_, body) = r.page(&back).await;
            assert!(
                body.contains(&format!(
                    r#"<p class="notice good" role="status">{notice}</p>"#
                )),
                "{body}"
            );
            assert!(!body.contains("Pick another release"), "{body}");
        }
        // A copy of several titles is a set.
        let (_, body) = r.page("/ui/copy/5e7005e7005e7005/bad").await;
        assert!(
            readable(&body).contains("DMM never fetches this set again, for any of its titles."),
            "{body}"
        );
        assert_eq!(rows_of(&r.store, set_hash).await.len(), 1);
    }

    /// Rule 34: before setup is finished a mark turns the release away and says that nothing is
    /// fetched until then. The pages lead to setup until then, so the request is handed to the
    /// copy's handler as one after setup would be.
    #[tokio::test]
    async fn before_setup_a_mark_says_nothing_is_fetched_until_setup_is_finished() {
        let f = before_setup(None).await;
        let ada = person(&f.store, "Ada", Role::Admin).await;
        hold(&f.store, PACK, pack_copy(), None).await;
        let ctx = || crate::ui::Ctx {
            app: f.app.clone(),
            config: f.app.config.get(),
            user: ada.clone(),
            now: crate::now_unix_secs(),
            origin: None,
            posters: Arc::new(crate::ui::pages::library::PosterCache::new(1024)),
            checks: Arc::new(crate::ui::pages::title::AvailabilityChecks::new(
                Duration::from_millis(10),
            )),
            moves: Arc::new(crate::ui::pages::settings::PendingMoves::new()),
            tmdb_wait: Duration::from_millis(10),
            list_wait: Duration::from_millis(10),
        };
        let path = format!("/ui/copy/{PACK_ID}/bad");
        let resp = handle(ctx(), post(&path, "file=1&reason=poor-sound")).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let back = location(&resp).to_string();
        assert_eq!(back, format!("/ui/copy/{PACK_ID}?did=bad&file=1"));
        assert_eq!(rows_of(&f.store, PACK).await.len(), 1);
        let body = body_text(handle(ctx(), get(&back)).await).await;
        assert!(
            body.contains(
                r#"<p class="notice good" role="status">S02E02 marked as bad. Nothing is fetched until setup is finished.</p>"#
            ),
            "{body}"
        );
        let body = body_text(handle(ctx(), get(&path)).await).await;
        assert!(
            readable(&body).contains("Nothing is fetched until setup is finished."),
            "{body}"
        );
    }

    /// Decision 13, rule 26: "Nothing else was found." is said of a mark once a search of a slot the
    /// copy still fills, and that the mark turns it away from, missed at or after the mark; not for
    /// a miss before it, nor for a miss of a slot the mark leaves alone.
    #[tokio::test]
    async fn nothing_else_was_found_is_said_once_a_search_missed_after_the_mark() {
        use crate::turned_away::fixtures::{episode, row};
        use crate::turned_away::Scope;
        let r = rig().await;
        skyfall_served(&r.store).await;
        pack_held(&r.store).await;
        const AT: u64 = 1_800_000_000;
        r.store
            .turn_away(vec![
                row(HASH, Scope::Everything, vec![], AT),
                row(PACK, episode(1396, 2, 3), vec![], AT),
            ])
            .await
            .unwrap();
        let said = |body: &str| readable(body).matches("Nothing else was found.").count();
        // Misses before the marks, and of an episode the pack is not turned away for.
        r.store
            .record_fetch_miss(crate::store::movie_slot(37724), AT - 1)
            .await
            .unwrap();
        r.store
            .record_fetch_miss(crate::store::episode_slot(1396, 2, 3), AT - 1)
            .await
            .unwrap();
        r.store
            .record_fetch_miss(crate::store::episode_slot(1396, 2, 1), AT + 5)
            .await
            .unwrap();
        let (_, film) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(said(&film), 0, "{film}");
        let (_, pack) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        assert_eq!(said(&pack), 0, "{pack}");
        // Misses at and after the marks.
        r.store
            .record_fetch_miss(crate::store::movie_slot(37724), AT)
            .await
            .unwrap();
        r.store
            .record_fetch_miss(crate::store::episode_slot(1396, 2, 3), AT + 5)
            .await
            .unwrap();
        let (_, film) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(said(&film), 1, "{film}");
        assert!(
            readable(&film).contains(&format!(
                "Marked as bad by Admin on {}: Poor sound. Nothing else was found.",
                short_date(AT)
            )),
            "{film}"
        );
        let (_, pack) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        assert_eq!(said(&pack), 1, "{pack}");
        assert!(
            readable(&pack).contains(&format!(
                "S02E03 marked as bad by Admin on {}: Poor sound. Nothing else was found.",
                short_date(AT)
            )),
            "{pack}"
        );
        // A slot the copy no longer fills says nothing of the miss: its replacement filled it.
        r.store
            .put_selection(
                crate::store::movie_slot(37724),
                crate::store::SelectionEntry {
                    hash: "0000000000000000000000000000000000000001".into(),
                    file_path: "Other.mkv".into(),
                },
            )
            .await
            .unwrap();
        let (_, film) = r.page(&format!("/ui/copy/{ID}")).await;
        assert_eq!(said(&film), 0, "{film}");
        reads_as_a_copy_page_should(&film);
    }

    /// A release turned away with "Never fetch this" was not marked as bad, and its copy's page
    /// words it as the title page does, for the whole copy and for an episode, and offers no mark
    /// where it applies.
    #[tokio::test]
    async fn a_release_never_fetched_reads_as_the_title_page_words_it() {
        use crate::turned_away::fixtures::{episode, row};
        use crate::turned_away::{Reason, Scope};
        let r = rig().await;
        skyfall_served(&r.store).await;
        pack_held(&r.store).await;
        const AT: u64 = 1_800_000_000;
        let never = |hash, scope| TurnedAwayRow {
            reason: Reason::TurnedAway,
            ..row(hash, scope, vec![], AT)
        };
        r.store
            .turn_away(vec![
                never(HASH, Scope::Everything),
                never(PACK, episode(1396, 2, 3)),
            ])
            .await
            .unwrap();
        let (_, film) = r.page(&format!("/ui/copy/{ID}")).await;
        let film = readable(&film);
        assert!(
            film.contains(&format!(
                "Never fetched since {}, by Admin.",
                short_date(AT)
            )),
            "{film}"
        );
        assert!(!film.contains("Marked as bad"), "{film}");
        assert!(!film.contains("Turned away"), "{film}");
        let (_, pack) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        assert!(
            readable(&pack).contains(&format!(
                "S02E03 never fetched since {}, by Admin.",
                short_date(AT)
            )),
            "{pack}"
        );
        assert!(!readable(&pack).contains("marked as bad by"), "{pack}");
        reads_as_a_copy_page_should(&pack);
    }

    /// A release whose row does not decode is turned away for everything, and the page says so
    /// and offers no mark; when the rows cannot be read at all it says that and offers none.
    #[tokio::test]
    async fn a_mark_that_cannot_be_read_offers_no_mark() {
        let r = rig().await;
        pack_held(&r.store).await;
        r.store.put_raw_row("turned_away", PACK, b"not a row");
        let (_, body) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        assert!(mark_links(&body).is_empty(), "{body}");
        assert!(
            readable(&body)
                .contains("DMM never fetches this release again: why could not be read."),
            "{body}"
        );
        r.store.make_json_table_unreadable("turned_away");
        let (status, body) = r.page(&format!("/ui/copy/{PACK_ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(mark_links(&body).is_empty(), "{body}");
        assert!(
            body.contains(
                r#"<p class="problem">Whether this copy is marked as bad could not be read.</p>"#
            ),
            "{body}"
        );
    }
}
