//! The page of a copy, for admins only (rules 31 to 39 of the re-match design,
//! `docs/superpowers/specs/2026-12-13-re-match-design.md`): what the debrid service holds for one
//! release, what DMM shows each of its files as, and the screens through which an admin says what
//! a file or a title of it really is, or removes such a correction.
//!
//! `/ui/copy/{id}` names the copy by the first 16 characters of its hash and by no title
//! (decision 15). `…/change` draws, by the fields it is given, the search for the right title,
//! the season and episode of a show chosen for one file, or the screen that says what the change
//! does and confirms it, which posts to the same address; `…/undo` confirms and makes the removal
//! of a correction. Each confirming form carries the fingerprint of the plan it was drawn from
//! (`correcting::Plan::fingerprint`), and a change answers 303 to the copy's page with a notice.

use super::{form_error, home_link, message, not_found};
use crate::correcting::{self, Plan, Refused, Subject, Target};
use crate::corrections::{by_listed_path, Correction};
use crate::rd_client::TorrentInfo;
use crate::scraper::MediaKind;
use crate::store::Store;
use crate::tasks::media_type_of;
use crate::titles::TitleRecord;
use crate::torrents::{FileRecord, Files, HeldTitle, Origin, Placement, TitleRef, TorrentRecord};
use crate::ui::html::{layout, Nav, Notice};
use crate::ui::http::{
    page, read_form, redirect, title_of_value, title_value, Form, MAX_FORM_BYTES,
};
use crate::ui::model::{in_a_sentence, possessives, short_date, UNKNOWN_TITLE};
use crate::ui::title_search::{
    find_by_imdb, imdb_number, query_of, read_searches, searches_of, store_stubs, year_of, Hit,
    HINT, NO_MATCH, NO_MATCH_WITH_YEAR, NO_NUMBER_MATCH, SEARCHING, UNAVAILABLE,
};
use crate::ui::Ctx;
use crate::users::{Role, UserRecord};
use crate::vfs::{is_video_file, parse_se_all, MediaType};
use crate::watchlist::ListChange;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::{BTreeMap, HashMap};
use tracing::warn;

const COPY: &str = "/ui/copy/";

/// What the button of a search for the right title says while it waits is [`SEARCHING`]; the
/// season and episode form's says this while the confirming screen reads the show from TMDB.
const CHECKING: &str = "Checking…";
/// What the confirming buttons say while the change, or the removal, is made.
const CHANGING: &str = "Changing…";
const REMOVING: &str = "Removing…";

/// The way back from every screen of a change, which changes nothing.
const BACK: &str = "Back to the copy";

/// Whether `path` is a copy's page or one of its addresses: `/ui/copy/` and one more segment,
/// alone or followed by `/change` or `/undo`. Whether a copy has that id is for [`handle`].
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
}

/// The id and the screen `path` names.
fn route(path: &str) -> Option<(&str, Step)> {
    let rest = path.strip_prefix(COPY)?;
    let (id, step) = match rest.split_once('/') {
        None => (rest, Step::Page),
        Some((id, "change")) => (id, Step::Change),
        Some((id, "undo")) => (id, Step::Undo),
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
}

/// The copy whose hash starts with `id`: `None` when no copy's does, or more than one's.
async fn find(store: &Store, id: &str) -> Result<Option<Held>, crate::error::AppError> {
    if !is_copy_id(id) {
        return Ok(None);
    }
    let mut found = store
        .try_all_torrents()
        .await?
        .into_iter()
        .filter(|(hash, _)| hash.to_ascii_lowercase().starts_with(id));
    let (Some((hash, record)), None) = (found.next(), found.next()) else {
        return Ok(None);
    };
    let hash = hash.to_ascii_lowercase();
    let mut infos: Vec<(String, TorrentInfo)> = store.load_all_infos().await.into_iter().collect();
    infos.sort_by(|a, b| a.0.cmp(&b.0));
    let listing = infos
        .into_iter()
        .map(|(_, info)| info)
        .find(|info| info.hash.eq_ignore_ascii_case(&hash));
    Ok(Some(Held {
        hash,
        record,
        listing,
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
        return message(
            StatusCode::FORBIDDEN,
            Some(&ctx.user),
            "Admins only",
            html! { "Only an admin can change what a copy is. " (home_link()) },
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
        _ => not_found(Some(&ctx.user)),
    }
}

// ── what a page says of a file ───────────────────────────────────────────────

/// The names of the titles a screen speaks of: each title as the records and corrections it
/// draws from hold it, with its year.
#[derive(Default)]
struct Names(Vec<HeldTitle>);

impl Names {
    fn add<'a>(&mut self, titles: impl IntoIterator<Item = &'a HeldTitle>) {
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
    fn of(&self, title: TitleRef, name_of: &dyn Fn(&(MediaType, u64)) -> Option<String>) -> String {
        self.0
            .iter()
            .find(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
            .map(named)
            .or_else(|| name_of(&(media_type_of(title.kind), title.tmdb_id)))
            .unwrap_or_else(|| UNKNOWN_TITLE.to_string())
    }
}

/// A stored title record's name with its year, when known; none for a record with no name.
fn record_name(record: &TitleRecord) -> Option<String> {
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
fn code((season, episode): (u32, u32)) -> String {
    format!("S{season:02}E{episode:02}")
}

/// Episodes as a phrase: "S01E02", "S01E02 to S01E04" for a run of one season, else each code.
fn codes(episodes: &[(u32, u32)]) -> String {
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
fn what(placement: &Placement, name: &dyn Fn(TitleRef) -> String) -> String {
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
fn size_text(bytes: u64) -> String {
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

/// What `plan` does, in sentences (rule 37): what the files become, which titles come off or go
/// on whose list, whether DMM fetches the old titles again, and whose plays move. They name no
/// file and no release, so a member's screen can draw them too. A title is named as the plan's
/// records hold it, else as `name_of` names it; a user by their name in `users`.
pub(crate) fn sentences(
    plan: &Plan,
    users: &HashMap<String, UserRecord>,
    name_of: &dyn Fn(&(MediaType, u64)) -> Option<String>,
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

    // The files each copy moves, together.
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for copy in &plan.copies {
        if let (Files::Read(was), Files::Read(is)) = (&copy.before.files, &copy.after.files) {
            for (a, b) in was.iter().zip(is) {
                if a.placement != b.placement {
                    before.push(&a.placement);
                    after.push(&b.placement);
                }
            }
        }
    }
    if !before.is_empty() {
        let set_aside = after
            .iter()
            .all(|p| matches!(p, Placement::Nothing { beside: None }));
        let subject = match before.len() {
            1 => format!("The file shown {}", shown(&before, &name)),
            n => format!("The {n} files shown {}", shown(&before, &name)),
        };
        said.push(match (before.len(), set_aside) {
            (1, true) => format!("{subject} is no longer shown as a film or an episode."),
            (_, true) => format!("{subject} are no longer shown as a film or an episode."),
            (1, false) => format!("{subject} becomes {}.", becoming(&after, &name)),
            (_, false) => format!("{subject} become {}.", becoming(&after, &name)),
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
            } => (false, user_id, media_type, *tmdb_id),
            ListChange::SetKeep { .. } => continue,
        };
        lists
            .entry((on, key_name(media_type, id)))
            .or_default()
            .push(user(user_id));
    }
    for ((on, title), whose) in lists {
        let lists = if whose.len() == 1 { "list" } else { "lists" };
        let goes = if on { "goes on" } else { "comes off" };
        said.push(format!("{title} {goes} {} {lists}.", possessives(&whose)));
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

    // The plays that move, by user and by the two titles.
    let mut plays: BTreeMap<(String, String, String), (usize, bool)> = BTreeMap::new();
    for moved in &plan.plays {
        let same = moved.from.0 == moved.to.0 && moved.from.1 == moved.to.1;
        let entry = plays
            .entry((
                user(&moved.user_id),
                key_name(&moved.from.0, moved.from.1),
                key_name(&moved.to.0, moved.to.1),
            ))
            .or_insert((0, same));
        entry.0 += 1;
    }
    if plays.is_empty() {
        said.push("No plays move.".to_string());
    }
    for ((who, from, to), (count, same)) in plays {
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
            1 => format!("{who}'s play of {from} moves to {to}."),
            n => format!("{who}'s plays of {n} episodes of {from} move to {to}."),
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
            short(&copy.hash)
        );
        Refused::Unreadable
    })
}

/// The first eight characters of a hash, which a log names a release by.
fn short(hash: &str) -> &str {
    hash.get(..8).unwrap_or(hash)
}

/// The sentence a refusal is drawn with. `Unreadable` is said of a copy whose corrections cannot
/// be read and of a store read that fails alike (ruling 9).
fn refusal(refused: Refused) -> &'static str {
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
            "The copy changed while this page was open, so nothing was changed. Look at it again."
        }
        Refused::Unreadable => {
            "Something DMM needs to read for this copy could not be read, so nothing was changed."
        }
        Refused::Unsaved => "The change could not be saved, so nothing was changed. Try again.",
    }
}

/// The sentence a refusal is drawn with where no change was sent: a page or a screen loaded.
/// Nothing was tried, so none says that nothing was changed.
fn refusal_unsent(refused: Refused) -> &'static str {
    match refused {
        Refused::NoSuchCopy => "DMM cannot change that part of this copy.",
        Refused::NoSuchEpisode => "TMDB lists no such season or episode of that show.",
        Refused::TmdbUnavailable => "TMDB gave no answer. Try again in a minute.",
        Refused::NothingToChange => "DMM shows it as that already, so there is nothing to change.",
        Refused::Unreadable => {
            "Something DMM needs to read for this copy could not be read, so it cannot be changed now. Try again in a minute."
        }
        Refused::Unsaved => "DMM could not prepare this change. Try again.",
        other => refusal(other),
    }
}

/// The status a screen drawn with a refusal answers with.
fn refusal_status(refused: Refused) -> StatusCode {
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
    name: &dyn Fn(TitleRef) -> String,
) -> Option<Notice> {
    if let Some(files) = form.get("files") {
        let (media_type, tmdb_id) = title_of_value(form.get("title")?)?;
        let title = TitleRef {
            kind: MediaKind::from(&media_type),
            tmdb_id,
        };
        return title_notice(form.get("did")?, title, files, rows, name);
    }
    let index: usize = form.get("file")?.parse().ok()?;
    let row = rows
        .iter()
        .find(|r| r.file.is_some_and(|(i, _)| i == index))?;
    let (_, file) = row.file?;
    let what = what(&file.placement, name);
    match form.get("did")? {
        "changed" if row.correction.is_some() => Some(Notice::worked(format!(
            "Changed: {} is now {what}.",
            file_name(&file.path)
        ))),
        "undone" if row.correction.is_none() => Some(Notice::worked(format!(
            "Correction removed: {} is {what} again.",
            file_name(&file.path)
        ))),
        _ => None,
    }
}

/// The notice after a change of a whole title, from the address's `title`, the title the admin
/// changed, and `files`, the indexes of the files the change moved: what they are now, drawn only
/// while each still has a correction.
fn title_notice(
    did: &str,
    title: TitleRef,
    files: &str,
    rows: &[Row<'_>],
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
    let mut now = Vec::new();
    for index in indexes {
        let row = rows
            .iter()
            .find(|r| r.file.is_some_and(|(i, _)| i == index))?;
        row.correction?;
        now.push(&row.file?.1.placement);
    }
    let subject = match now.len() {
        0 => return None,
        1 => format!("the file of {}", name(title)),
        n => format!("the {n} files of {}", name(title)),
    };
    let set_aside = now
        .iter()
        .all(|p| matches!(p, Placement::Nothing { beside: None }));
    Some(Notice::worked(match (now.len(), set_aside) {
        (1, true) => format!("Changed: {subject} is no longer shown as a film or an episode."),
        (_, true) => format!("Changed: {subject} are no longer shown as a film or an episode."),
        (1, false) => format!("Changed: {subject} is now {}.", becoming(&now, name)),
        (_, false) => format!("Changed: {subject} are now {}.", becoming(&now, name)),
    }))
}

/// The copy's page (rules 32 and 33): its name at the debrid service, how it arrived, how many
/// files it has and their size, then each title it holds and each file, with its size and what
/// DMM shows it as. While no change can be made, the page says why and offers none.
async fn copy_page(ctx: &Ctx, copy: &Held, form: &Form) -> Response<Body> {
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
    let notice = change_notice(form, &rows, &name);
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
    page(
        StatusCode::OK,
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
                    p.facts { (arrival(&copy.record, &names)) " " (count) }
                    @if let Err(refused) = state {
                        p.problem { (refusal_unsent(refused)) }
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
                        ul {
                            @for row in &rows {
                                li {
                                    p.file {
                                        span.name { (row.path) }
                                        " "
                                        span.size { (size_text(row.bytes)) }
                                    }
                                    @if let Some((index, file)) = row.file {
                                        p.shown { "Shown as: " (what(&file.placement, &name)) }
                                        @if let Some(c) = row.correction {
                                            p.corrected {
                                                "Corrected by " (c.by_name) " on " (short_date(c.at)) ". "
                                                "Before: " (what(&c.was, &name)) "."
                                            }
                                        }
                                        @if can_change && is_video_file(&file.path) {
                                            div.actions {
                                                a href=(format!("{base}?file={index}")) { "Change" }
                                                // A file shown as nothing already has nothing to
                                                // become.
                                                @if file.placement != (Placement::Nothing { beside: None }) {
                                                    a href=(format!("{base}?file={index}&to=none")) { "Not a film or an episode" }
                                                }
                                                @if row.correction.is_some() {
                                                    a href=(format!("{undo}?file={index}")) { "Remove this correction" }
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
enum To {
    Film(u64),
    Show(u64),
    Nothing,
}

impl To {
    fn parse(value: &str) -> Option<To> {
        if value == "none" {
            return Some(To::Nothing);
        }
        Some(match title_of_value(value)? {
            (MediaType::Movie, id) => To::Film(id),
            (MediaType::Show, id) => To::Show(id),
        })
    }

    fn value(self) -> String {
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
fn episodes_of(form: &Form) -> Option<Result<(u32, u32, u32), ()>> {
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
                    p.shown { "Shown as: " (what(&file.placement, &name)) }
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

/// What the screens of one change are drawn for: the request, the copy, the heading and the lines
/// that say what is changed.
struct Drawing<'a> {
    ctx: &'a Ctx,
    copy: &'a Held,
    heading: String,
    subject: Markup,
    /// Whether the screen answers a change sent, whose refusals say nothing was changed.
    sent: bool,
}

impl Drawing<'_> {
    /// The sentence of `refused` on this screen.
    fn say(&self, refused: Refused) -> &'static str {
        if self.sent {
            refusal(refused)
        } else {
            refusal_unsent(refused)
        }
    }

    /// A screen of the change, with `body` under its heading and its subject.
    fn screen(&self, status: StatusCode, body: Markup) -> Response<Body> {
        page(
            status,
            layout(
                &self.heading,
                Some(&self.ctx.user),
                Nav::None,
                html! {
                    article.copy-page {
                        h1 { (self.heading) }
                        (self.subject)
                        (body)
                    }
                },
            ),
        )
    }

    /// The screen with a refusal in the problem colour and the way back, and no button.
    fn refused(&self, refused: Refused, sentence: &str) -> Response<Body> {
        self.screen(
            refusal_status(refused),
            html! {
                p.problem role="alert" { (sentence) }
                p.alone { a href=(copy_path(&self.copy.hash)) { (BACK) } }
            },
        )
    }

    /// The address the change's forms are sent to: `…/change` or `…/undo`.
    fn address(&self, step: &str) -> String {
        format!("{}/{step}", copy_path(&self.copy.hash))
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
    let plain = Drawing {
        ctx,
        copy,
        heading: heading.unwrap_or("Change what this file is").to_string(),
        subject: html! {},
        sent,
    };
    if let Err(refused) = changeable(&ctx.app.store, copy).await {
        return Err(Box::new(plain.refused(refused, plain.say(refused))));
    }
    match subject_lines(copy, asked, &names) {
        Ok((own, subject)) => Ok(Drawing {
            heading: heading.map_or(own, str::to_string),
            subject,
            ..plain
        }),
        Err(refused) => Err(Box::new(plain.refused(refused, plain.say(refused)))),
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
    let here = d.address("change");
    let query = query_of(form.get("q"));
    let (field, value) = subject_fields(asked);
    let found = if query.is_empty() {
        None
    } else {
        Some(search(d.ctx, &query).await)
    };
    // The title a choice would change nothing to: the film the file is shown as, or the title
    // asked about itself. A show the file is an episode of is still a choice, of another episode.
    let now = match asked {
        Asked::Title(title) => Some(title),
        Asked::File(_) => match asked_file(d.copy, asked).map(|f| &f.placement) {
            Some(Placement::Film { tmdb_id }) => Some(film(*tmdb_id)),
            _ => None,
        },
    };
    let results = match &found {
        None => html! {},
        Some(Err(())) => html! { p.problem { (UNAVAILABLE) } },
        Some(Ok((hits, _))) if hits.is_empty() => {
            html! { p.dim { (search_nothing(d.ctx, &query)) } }
        }
        Some(Ok((hits, further))) => html! {
            ul.picks {
                @for hit in hits {
                    @let (to, title) = match hit.key.0 {
                        MediaType::Movie => (To::Film(hit.key.1), film(hit.key.1)),
                        MediaType::Show => (To::Show(hit.key.1), series(hit.key.1)),
                    };
                    @let words = html! {
                        (hit.result.title.trim())
                        @if let Some(year) = year_of(hit.result.release_date.as_deref()) {
                            " (" (year) ")"
                        }
                        @if hit.key.0 == MediaType::Movie { " · Film" } @else { " · Show" }
                    };
                    li {
                        @if now == Some(title) {
                            (words) " · DMM shows it as this now"
                        } @else {
                            a href=(format!("{here}?{field}={value}&to={}", to.value())) data-busy=(CHECKING) {
                                (words)
                            }
                        }
                    }
                }
            }
            @if *further {
                p.dim { "Only TMDB's first results are shown. A year after the title narrows the search." }
            }
        },
    };
    d.screen(
        StatusCode::OK,
        html! {
            form method="get" action=(here) role="search" class="search" data-busy=(SEARCHING) {
                input type="hidden" name=(field) value=(value);
                label for="q" { "Search for the film or show it really is" }
                input #q type="search" name="q" value=(query) maxlength="100" aria-describedby="q-hint" autofocus;
                button.primary type="submit" { "Search" }
                p class="hint" id="q-hint" { (HINT) }
            }
            (results)
            p.alone { a href=(copy_path(&d.copy.hash)) { (BACK) } }
        },
    )
}

/// What a search for `query` that found nothing says.
fn search_nothing(ctx: &Ctx, query: &str) -> &'static str {
    if imdb_number(query).is_some() {
        NO_NUMBER_MATCH
    } else if searches_of(query, ctx.now).len() > 1 {
        NO_MATCH_WITH_YEAR
    } else {
        NO_MATCH
    }
}

/// TMDB's films and shows for `query`, as the Search page finds them on its first page, and
/// whether TMDB has more; `Err` when TMDB gave no answer within the page's bound. The titles found
/// get a stored record when they have none, so the next screens can name them.
async fn search(ctx: &Ctx, query: &str) -> Result<(Vec<Hit>, bool), ()> {
    let tmdb = &ctx.app.tmdb_client;
    let (hits, further) = if let Some(number) = imdb_number(query) {
        let hits = find_by_imdb(tmdb, number, ctx.tmdb_wait, "A copy's search").await?;
        (hits, false)
    } else {
        let searches = searches_of(query, ctx.now);
        let Some(found) = read_searches(tmdb, &searches, 1, ctx.tmdb_wait).await else {
            return Err(());
        };
        (found.hits, found.further)
    };
    store_stubs(&ctx.app.store, &hits).await;
    Ok((hits, further))
}

/// The season and episode of the show `to` chosen for one file (rule 35), filled in from the
/// file's name, with what was not a season and episode said in the problem colour when `given`.
async fn episode_screen(d: &Drawing<'_>, asked: Asked, to: To, given: bool) -> Response<Body> {
    let To::Show(show) = to else {
        return not_found(Some(&d.ctx.user));
    };
    let here = d.address("change");
    let (field, value) = subject_fields(asked);
    let show_name = d
        .ctx
        .app
        .store
        .get_title(MediaType::Show, show)
        .await
        .and_then(|r| record_name(&r))
        .unwrap_or_else(|| "the show".to_string());
    let codes = asked_file(d.copy, asked)
        .map(|f| parse_se_all(file_name(&f.path)))
        .unwrap_or_default();
    let (season, episode, last) = match codes.as_slice() {
        [] => (String::new(), String::new(), String::new()),
        [first, rest @ ..] => {
            let last = rest
                .last()
                .filter(|l| l.0 == first.0 && l.1 > first.1)
                .map_or_else(String::new, |l| l.1.to_string());
            (first.0.to_string(), first.1.to_string(), last)
        }
    };
    d.screen(
        if given {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::OK
        },
        html! {
            p { "Which episode of " (show_name) " is this file?" }
            @if given {
                p.problem role="alert" { "Give the season and the episode as numbers, the last episode no earlier than the first." }
            }
            form.fields method="get" action=(here) data-busy=(CHECKING) {
                input type="hidden" name=(field) value=(value);
                input type="hidden" name="to" value=(to.value());
                label for="season" { "Season" }
                input #season type="text" inputmode="numeric" name="season" value=(season);
                label for="episode" { "Episode" }
                input #episode type="text" inputmode="numeric" name="episode" value=(episode);
                label for="last" { "Last episode, when the file holds more than one" }
                input #last type="text" inputmode="numeric" name="last" value=(last);
                button.primary type="submit" { "Next" }
            }
            p.alone { a href=(copy_path(&d.copy.hash)) { (BACK) } }
        },
    )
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
    let (field, value) = subject_fields(asked);
    let mut fields = vec![(field, value), ("to", to.value())];
    if let Target::Episodes {
        season,
        first,
        last,
        ..
    } = target
    {
        fields.push(("season", season.to_string()));
        fields.push(("episode", first.to_string()));
        fields.push(("last", last.to_string()));
    }
    let confirm = Confirm {
        step: "change",
        fields,
        button: "Change it",
        busy: CHANGING,
        nothing: [
            refusal_unsent(Refused::NothingToChange),
            refusal(Refused::NothingToChange),
        ],
    };
    confirming(d, planned, problem, confirm).await
}

/// What a confirming form sends and says: the address it is sent to (`change` or `undo`), its
/// fields, its button's words at rest and while it waits, and what the screen says when the plan
/// would change nothing: loaded, and after a change sent.
struct Confirm {
    step: &'static str,
    fields: Vec<(&'static str, String)>,
    button: &'static str,
    busy: &'static str,
    nothing: [&'static str; 2],
}

/// A confirming screen of `planned`, a change or the removal of a correction.
async fn confirming(
    d: &Drawing<'_>,
    planned: Result<Plan, Refused>,
    problem: Option<Refused>,
    confirm: Confirm,
) -> Response<Body> {
    let plan = match planned {
        Ok(plan) => plan,
        Err(Refused::NothingToChange) => {
            let [unsent, sent] = confirm.nothing;
            return d.refused(Refused::NothingToChange, if d.sent { sent } else { unsent });
        }
        Err(refused) => return d.refused(refused, d.say(refused)),
    };
    let drawn = plan.fingerprint();
    if drawn.is_empty() {
        return d.refused(Refused::Unsaved, d.say(Refused::Unsaved));
    }
    let users: HashMap<String, UserRecord> = match d.ctx.app.store.try_all_users().await {
        Ok(users) => users.into_iter().map(|u| (u.id.clone(), u)).collect(),
        Err(e) => {
            warn!("A copy's confirming screen could not read the users: {e}");
            return d.refused(Refused::Unreadable, d.say(Refused::Unreadable));
        }
    };
    let said = sentences(&plan, &users, &|_| None);
    let status = problem.map_or(StatusCode::OK, refusal_status);
    d.screen(
        status,
        html! {
            @if let Some(problem) = problem {
                p.problem role="alert" { (refusal(problem)) }
            }
            ul.effects {
                @for sentence in &said {
                    li { (sentence) }
                }
            }
            div.actions {
                form.inline method="post" action=(d.address(confirm.step)) data-busy=(confirm.busy) {
                    @for (name, value) in &confirm.fields {
                        input type="hidden" name=(name) value=(value);
                    }
                    input type="hidden" name="drawn" value=(drawn);
                    button.primary type="submit" { (confirm.button) }
                }
                a href=(copy_path(&d.copy.hash)) { (BACK) }
            }
        },
    )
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
    confirming(&d, planned, problem, confirm).await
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
        Ok(_) => redirect(&format!(
            "{}?did=undone&file={index}",
            copy_path(&copy.hash)
        )),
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
    /// the shows Better Call Saul and Breaking Bad, the latter with its seasons 0 to 2, a search that finds Spectre and Breaking Bad whatever was typed, and a 404
    /// for anything else.
    fn tmdb_answer(path: &str) -> Reply {
        let body = match path {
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
        let f = before_setup(None).await;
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
        assert!(
            text.contains("Shown as: not a film or an episode"),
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
                "Something DMM needs to read for this copy could not be read, so it cannot be changed now. Try again in a minute.",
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
                r#"<p class="problem" role="alert">The copy changed while this page was open, so nothing was changed. Look at it again.</p>"#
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

    // ── removing a correction ──────────────────────────────────────────────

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
            body.contains("The copy changed while this page was open"),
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
        let said = sentences(&plan, &HashMap::new(), &|_| None);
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
}
