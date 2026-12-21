//! Making and removing a correction (the re-match design,
//! `docs/superpowers/specs/2026-12-13-re-match-design.md`, whose rule numbers these are): what a
//! person's correction changes on a copy, planned from the copy's record, the release's
//! corrections and its listing, and written in one store transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use serde::Serialize;
use tracing::{info, warn};

use crate::app_state::AppState;
use crate::corrections::{by_listed_path, Correction, Scope};
use crate::error::AppError;
use crate::jellyfin_sync::{record_server, titles_of_item, MappedItem};
use crate::keeping::{own_titles, TitleKey};
use crate::numbering::{FileNumbering, Numberings};
use crate::placing::titles_placed_on;
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::schema_v10::{film_placements, show_placements};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::{CorrectionWrite, ListSnapshot, OwnedStatus, PlayMove, SelectionEntry, Store};
use crate::tasks::media_type_of;
use crate::tmdb_client::{error_is_permanent, TmdbClient};
use crate::torrents::{
    pair_with_listing, FetchedFor, FileRecord, Files, HeldTitle, Origin, Placement, TitleRef,
    TorrentRecord,
};
use crate::users::{Role, UserRecord};
use crate::vfs::{is_video_file, MediaType, VfsNode};
use crate::watch_state::{ItemWatch, TitleWatch, MOVIE_ITEM};
use crate::watchlist::{
    designated_among, movie_finished, new_entry, EntryOrigin, LeftReason, ListChange,
    DIRECT_ADD_USER,
};

/// How long all of a correction's Jellyfin calls together may take (rule 27): the reading of each
/// user's items and the clearing of the old items' marks.
const JELLYFIN_WAIT: Duration = Duration::from_secs(10);

/// What a person asks to correct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Subject {
    /// One file of a copy: the release's hash and the file's path as the record holds it.
    File { hash: String, path: String },
    /// Every file of a copy shown as the title or beside it (rule 9).
    Title { hash: String, title: TitleRef },
    /// A title on the user's own list that they started, or one episode of it (rules 29 and 30);
    /// `episode` is `None` for a film or a whole show.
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
pub(crate) enum Target {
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
pub(crate) enum Refused {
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
    /// The release's corrections, the selection, the records, the lists, the watch state, the
    /// users or the settings cannot be read.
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
pub(crate) struct Plan {
    pub copies: Vec<CopyChange>,
    /// The list changes that follow (rules 23 and 24), one per user and title, in that order.
    pub lists: Vec<ListChange>,
    /// The plays that move (rule 25).
    pub plays: Vec<PlayMove>,
    /// The titles a list still holds and no copy holds once the correction is made, which DMM
    /// fetches again (rule 22).
    pub refetch: Vec<TitleRef>,
    /// The titles the files were shown as.
    pub from: Vec<HeldTitle>,
    /// The title they are corrected to; `None` for nothing.
    pub to: Option<HeldTitle>,
    /// When the plan was made.
    pub at: u64,
    /// The indexes in `lists` of the entries the plan makes, whose `added_at` is the plan's time.
    #[serde(skip)]
    entries_made: Vec<usize>,
}

impl Plan {
    /// The fingerprint of everything the plan would change, the time it was made left out
    /// (rule 38): a hash of the plan as JSON, as 16 hex digits, made with the hasher the Settings
    /// page's forms use. A plan made again later for the same change has the same fingerprint;
    /// one drawn from another record, another corrections row or another answer from TMDB has
    /// another. A plan that cannot be fingerprinted gives the empty string, which no confirming
    /// screen's fingerprint is, and [`apply`] refuses it.
    pub(crate) fn fingerprint(&self) -> String {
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
    /// correction it makes (one not in the row it was drawn from), that of each play move, and the
    /// `added_at` of each entry it makes. Every other time, a record's, a stored correction's or
    /// that of an entry put back as it was, stays.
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
        for &i in &self.entries_made {
            if let Some(ListChange::Add(entry)) = plan.lists.get_mut(i) {
                entry.added_at = 0;
            }
        }
        plan
    }
}

/// The plan of what `by`'s correction of `subject` to `target` (`None` for an undo) changes, made
/// at `now`. Nothing is written. Only an admin names a copy's files, a title of a copy or a
/// correction to remove (rule 28). Any user, an admin too, may correct a title on their own list
/// that they started (`Subject::Mine`, rules 29 and 30): [`mine`] refuses it first, then names the
/// copies and files the library serves them as an admin would, and those are planned as an
/// admin's are. For each copy, its record and the release's corrections (a read that fails or a
/// row that does not decode is `Unreadable`), the release's cached listing (else the record's
/// files) and the selection slots are read, and the target is read from TMDB once within
/// `tmdb_wait` (rule 5). A refusal
/// of any one copy refuses the whole plan. Then every record, the lists, the watch state, the
/// users and the settings record are read ([`read_library`], `Unreadable` when one cannot be), and
/// [`follow`] plans what follows for the plays and the lists.
pub(crate) async fn plan(
    app: &AppState,
    by: &UserRecord,
    subject: &Subject,
    target: Option<&Target>,
    now: u64,
    tmdb_wait: Duration,
) -> Result<Plan, Refused> {
    // What is corrected, copy by copy, as an admin would name it: a user's own correction is
    // turned into the copies and files the library serves them (rule 30), and nothing else.
    let subjects = match subject {
        Subject::Mine { title, episode } => mine(app, by, *title, *episode).await?,
        _ if by.role != Role::Admin => return Err(Refused::NotAllowed),
        Subject::File { .. } | Subject::Title { .. } | Subject::Undo { .. } => {
            vec![subject.clone()]
        }
    };
    let mut copies_drawn = Vec::with_capacity(subjects.len());
    for subject in &subjects {
        let hash = match subject {
            Subject::File { hash, .. }
            | Subject::Title { hash, .. }
            | Subject::Undo { hash, .. } => hash.to_ascii_lowercase(),
            Subject::Mine { .. } => return Err(Refused::NotAllowed),
        };
        let record = app
            .store
            .try_get_torrent(hash.clone())
            .await
            .map_err(|_| Refused::Unreadable)?
            .ok_or(Refused::NoSuchCopy)?;
        may_be_corrected(&record, subject)?;
        let corrections = app
            .store
            .corrections_of(hash.clone())
            .await
            .map_err(|_| Refused::Unreadable)?;
        copies_drawn.push((subject, hash, record, corrections));
    }
    let to = match (subject, target) {
        (Subject::Undo { .. }, _) => None,
        (_, None) => return Err(Refused::NothingToChange),
        (_, Some(target)) => Some(resolve(&app.tmdb_client, target, tmdb_wait).await?),
    };
    let selection = app
        .store
        .try_all_selection()
        .await
        .map_err(|_| Refused::Unreadable)?;
    let numberings = app.store.numberings();
    let mut planned = Vec::with_capacity(copies_drawn.len());
    for (subject, hash, record, corrections) in &copies_drawn {
        let change = match (subject, &to) {
            (Subject::Undo { path, .. }, _) => Change::Undo { path },
            (Subject::File { path, .. }, Some(to)) => Change::File {
                path,
                to: to.clone(),
            },
            (Subject::Title { title, .. }, Some(to)) => Change::Title {
                title: *title,
                to: to.clone(),
            },
            _ => return Err(Refused::NothingToChange),
        };
        let listing = listing_for(&app.store, hash, files_to_correct(record)?).await;
        let drawn = Drawn {
            hash,
            record,
            corrections,
            listing: &listing,
            selection: &selection,
            numberings: &numberings,
        };
        planned.push(plan_copy(&drawn, change, by, now)?);
    }
    let library = read_library(&app.store).await?;
    // The titles the files were shown as, each once though several copies held it.
    let mut from: Vec<HeldTitle> = Vec::new();
    for title in planned.iter().flat_map(|p| &p.from) {
        if !from
            .iter()
            .any(|t| t.kind == title.kind && t.tmdb_id == title.tmdb_id)
        {
            from.push(title.clone());
        }
    }
    let to = planned.first().and_then(|p| p.to.clone());
    let copies: Vec<CopyChange> = planned.into_iter().map(|p| p.copy).collect();
    let follows = follow(&copies, &library, now);
    Ok(Plan {
        copies,
        lists: follows.lists,
        plays: follows.plays,
        refetch: follows.refetch,
        from,
        to,
        at: now,
        entries_made: follows.entries_made,
    })
}

/// The items of `title` that `user` may correct (rule 29): none when the title is not on their
/// list or they have no stored play of it, else each film or episode they have a play of, as
/// `(season, episode)`, in order: for a film `MOVIE_ITEM` alone, and nothing when they have no
/// play of it. The pages draw their links and their screen of started episodes from it. The list
/// is read first, so a title that is not on it answers nothing whatever the watch state holds. A
/// list or a watch state that cannot be read is an error, never an empty answer.
pub(crate) async fn may_correct(
    store: &Store,
    user: &UserRecord,
    title: TitleRef,
) -> Result<Vec<(u32, u32)>, AppError> {
    let media_type = media_type_of(title.kind);
    let lists = store.list_snapshot().await?;
    let listed = lists
        .entries
        .iter()
        .any(|e| e.user_id == user.id && e.media_type == media_type && e.tmdb_id == title.tmdb_id);
    if !listed {
        return Ok(Vec::new());
    }
    let watch = store
        .try_get_watch(user.id.clone(), media_type, title.tmdb_id)
        .await?;
    let mut items: Vec<(u32, u32)> = watch
        .map(|w| w.items.iter().map(|i| (i.season, i.episode)).collect())
        .unwrap_or_default();
    if title.kind == MediaKind::Movie {
        items.retain(|item| *item == MOVIE_ITEM);
    }
    items.sort_unstable();
    items.dedup();
    Ok(items)
}

/// The items of `title` a user's own correction asks for, given `items`, those [`may_correct`]
/// answered: the film, the one `episode`, or for a whole show every item. `NotAllowed` when the
/// user may correct none of it: no item, a film asked for with an episode, or an episode that is
/// not among the items.
pub(crate) fn asked_of(
    items: Vec<(u32, u32)>,
    title: TitleRef,
    episode: Option<(u32, u32)>,
) -> Result<Vec<(u32, u32)>, Refused> {
    match (title.kind, episode) {
        (_, _) if items.is_empty() => Err(Refused::NotAllowed),
        (MediaKind::Movie, None) => Ok(vec![MOVIE_ITEM]),
        (MediaKind::Movie, Some(_)) => Err(Refused::NotAllowed),
        (MediaKind::Series, Some(item)) if items.contains(&item) => Ok(vec![item]),
        (MediaKind::Series, Some(_)) => Err(Refused::NotAllowed),
        (MediaKind::Series, None) => Ok(items),
    }
}

/// Whether `by` may still make their own correction of `subject` ([`may_correct`], [`asked_of`]):
/// `NotAllowed` when the title has left their list or the play is gone, `Unreadable` when the
/// list or the watch state cannot be read. Any other subject passes.
async fn still_allowed(store: &Store, by: &UserRecord, subject: &Subject) -> Result<(), Refused> {
    let Subject::Mine { title, episode } = subject else {
        return Ok(());
    };
    let items = may_correct(store, by, *title).await.map_err(unreadable)?;
    asked_of(items, *title, *episode).map(|_| ())
}

/// What `by`'s own correction of `title` names, as the admin's subjects of the same copies and
/// files (rules 29 and 30): `NotAllowed` unless the title is on their list and they have a play
/// of the item asked ([`may_correct`]): for a film the film, for one episode that episode, and
/// for a whole show each episode they have a play of. For a film, every file of the copy the
/// library serves it from that is shown as the film or beside it; for one episode, the file the
/// library serves it from; for a whole show, every file shown as the show or beside it of each
/// copy that serves one of the episodes ([`Served`]), each of them where the library serves an
/// episode from two. A copy of what they have no play of is never named. The film or the one
/// episode the library serves from no file, or from more than one file of one copy or of two, is
/// `NoSuchCopy` (rulings 18 and 19), or `Unreadable` when served from none while a release that
/// holds it has a corrections row that does not decode (ruling 9, [`served_by_none`]); a copy the
/// tree shows whose files are unread counts as serving what its record holds. Of a whole show, an
/// episode it serves from no copy is left out, and the show is refused so only when it serves none
/// of them. `Unreadable` when the records cannot be read.
async fn mine(
    app: &AppState,
    by: &UserRecord,
    title: TitleRef,
    episode: Option<(u32, u32)>,
) -> Result<Vec<Subject>, Refused> {
    let items = may_correct(&app.store, by, title)
        .await
        .map_err(unreadable)?;
    let asked = asked_of(items, title, episode)?;
    let records: HashMap<String, TorrentRecord> = app
        .store
        .try_all_torrents()
        .await
        .map_err(unreadable)?
        .into_iter()
        .map(|(hash, record)| (hash.to_ascii_lowercase(), record))
        .collect();
    let shown = shown_files(&app.vfs.read().await.root, title);
    let served = Served::from_tree(&shown, &records, title);
    let one_item = title.kind == MediaKind::Movie || episode.is_some();
    let mut subjects: Vec<Subject> = Vec::new();
    for item in asked {
        let copies = served.of(item);
        if one_item && copies.is_empty() {
            return Err(served_by_none(&app.store, &records, title).await);
        }
        if one_item && copies.len() != 1 {
            return Err(Refused::NoSuchCopy);
        }
        for copy in copies {
            let subject = match episode {
                Some(_) => Subject::File {
                    hash: copy.hash.to_string(),
                    path: match copy.path {
                        Some(path) => path.to_string(),
                        None => {
                            return Err(files_to_correct(copy.record)
                                .err()
                                .unwrap_or(Refused::NotReadYet))
                        }
                    },
                },
                None => Subject::Title {
                    hash: copy.hash.to_string(),
                    title,
                },
            };
            if !subjects.contains(&subject) {
                subjects.push(subject);
            }
        }
    }
    if subjects.is_empty() {
        return Err(served_by_none(&app.store, &records, title).await);
    }
    Ok(subjects)
}

/// Whether a user's own correction (`Subject::Mine`) names a copy the library serves, as [`plan`]
/// finds it before it asks TMDB anything: what [`mine`] refuses, so a member's first screen can say
/// it before the search. Any other subject passes.
pub(crate) async fn names_a_copy(
    app: &AppState,
    by: &UserRecord,
    subject: &Subject,
) -> Result<(), Refused> {
    match subject {
        Subject::Mine { title, episode } => mine(app, by, *title, *episode).await.map(|_| ()),
        _ => Ok(()),
    }
}

/// Why the library serves `title` from no copy: `Unreadable` when a release of `records` that
/// holds it has a corrections row that does not decode, which the tree does not serve and no one
/// can correct (ruling 9), or when the corrections cannot be read; else `NoSuchCopy`.
async fn served_by_none(
    store: &Store,
    records: &HashMap<String, TorrentRecord>,
    title: TitleRef,
) -> Refused {
    match store.try_all_corrections().await {
        Ok(all) => {
            let unreadable = records.iter().any(|(hash, record)| {
                record.holds(title.kind, title.tmdb_id) && all.unreadable.contains(hash)
            });
            if unreadable {
                Refused::Unreadable
            } else {
                Refused::NoSuchCopy
            }
        }
        Err(e) => unreadable(e),
    }
}

/// A copy the library serves an item from, as [`Served::from_tree`] finds it.
struct ServedCopy<'a> {
    hash: &'a str,
    record: &'a TorrentRecord,
    /// The path of the file it serves the item from; none while its files are unread.
    path: Option<&'a str>,
}

/// The copies the served tree serves each item of a title from (rule 30, rulings 18 and 19).
struct Served<'a> {
    /// Each item's files of read records that the tree shows placed on it, in the tree's order,
    /// one entry a file.
    by_item: HashMap<(u32, u32), Vec<ServedCopy<'a>>>,
    /// The copies the tree shows whose records' files are unread, one entry a copy.
    unread: Vec<ServedCopy<'a>>,
    title: TitleRef,
}

impl<'a> Served<'a> {
    /// What the files `shown` of `title` are served from, in one pass: for each shown file whose
    /// record holds the title, the record's file paired with it as a listing's are
    /// (`torrents::pair_with_listing`, ruling 4), counted for each item it is placed on. A release
    /// not in the account, or whose corrections row does not decode, serves nothing, as in the tree.
    fn from_tree(
        shown: &'a [ShownFile],
        records: &'a HashMap<String, TorrentRecord>,
        title: TitleRef,
    ) -> Self {
        let mut served = Served {
            by_item: HashMap::new(),
            unread: Vec::new(),
            title,
        };
        for (hash, path, bytes) in shown {
            let Some(record) = records
                .get(hash)
                .filter(|r| r.holds(title.kind, title.tmdb_id))
            else {
                continue;
            };
            let files = match &record.files {
                Files::Read(files) => files,
                Files::Unread { .. } => {
                    if !served.unread.iter().any(|c| c.hash == hash) {
                        served.unread.push(ServedCopy {
                            hash,
                            record,
                            path: None,
                        });
                    }
                    continue;
                }
            };
            let listed = TorrentInfo {
                files: vec![TorrentFile {
                    id: 0,
                    path: path.clone(),
                    bytes: *bytes,
                    selected: 1,
                }],
                ..Default::default()
            };
            let recorded: Vec<(&str, u64)> =
                files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
            let Some(file) = files
                .iter()
                .zip(pair_with_listing(&listed, &recorded))
                .find_map(|(f, listed_at)| (listed_at == Some(0)).then_some(f))
            else {
                continue;
            };
            for (media_type, tmdb_id, item) in items_of(&file.placement) {
                if media_type != media_type_of(title.kind) || tmdb_id != title.tmdb_id {
                    continue;
                }
                let copies = served.by_item.entry(item).or_default();
                if !copies
                    .iter()
                    .any(|c| c.hash == hash && c.path == Some(file.path.as_str()))
                {
                    copies.push(ServedCopy {
                        hash,
                        record,
                        path: Some(&file.path),
                    });
                }
            }
        }
        served
    }

    /// What `item` is served from: each file of a read copy the tree shows placed on it, then each
    /// shown copy whose files are unread that holds it ([`holds_item`]), which the plan refuses as
    /// unread. A copy can come more than once, once for each of its files. Empty when the tree
    /// serves the item from no copy.
    fn of(&self, item: (u32, u32)) -> Vec<&ServedCopy<'a>> {
        let wanted = (media_type_of(self.title.kind), self.title.tmdb_id, item);
        let unread = self.unread.iter().filter(|c| holds_item(c.record, &wanted));
        self.by_item
            .get(&item)
            .into_iter()
            .flatten()
            .chain(unread)
            .collect()
    }
}

/// A media file the served tree holds: its torrent's hash in lower case, its path in the listing
/// and its size.
type ShownFile = (String, String, u64);

/// Every media file the served tree holds in `title`'s own folder ([`is_title_folder`]), in the
/// tree's order: the tree as the last scan built it, which serves each film from one copy and each
/// episode from the copies its selection gate and its naming leave (`vfs.rs`). Only that folder is
/// read (ruling 19), so a tree older than the last correction offers no file since moved onto the
/// title from another folder.
fn shown_files(root: &VfsNode, title: TitleRef) -> Vec<ShownFile> {
    fn walk(node: &VfsNode, out: &mut Vec<ShownFile>) {
        match node {
            VfsNode::Directory { children } => children.values().for_each(|c| walk(c, out)),
            VfsNode::MediaFile { file_size, locator } => out.push((
                locator.hash.to_ascii_lowercase(),
                locator.file_path.clone(),
                *file_size,
            )),
            VfsNode::VirtualFile { .. } => {}
        }
    }
    let section = match title.kind {
        MediaKind::Movie => "Movies",
        MediaKind::Series => "Shows",
    };
    let mut out = Vec::new();
    if let VfsNode::Directory { children } = root {
        if let Some(VfsNode::Directory { children }) = children.get(section) {
            for (name, folder) in children {
                if is_title_folder(name, title.tmdb_id) {
                    walk(folder, &mut out);
                }
            }
        }
    }
    out
}

/// Whether `name`, a folder of the served tree, is the one it gives the title `tmdb_id`: its name
/// ends in `[tmdbid-<id>]`, with a ` (n)` suffix where another folder took that name first
/// (`vfs.rs`).
fn is_title_folder(name: &str, tmdb_id: u64) -> bool {
    let unsuffixed = name
        .strip_suffix(')')
        .and_then(|n| n.rsplit_once(" ("))
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(name, |(base, _)| base);
    unsuffixed.ends_with(&format!("[tmdbid-{tmdb_id}]"))
}

/// Make the correction `by` asked for: plan it again at `now`, and write it in one transaction
/// ([`crate::store::Store::apply_correction`]) when the plan's fingerprint is `drawn`, the one the
/// confirming screen was drawn with. `Changed` when it is not, or when the store finds a record or
/// a corrections row changed since the plan was made; `Unsaved` when the plan cannot be
/// fingerprinted, or the store fails; nothing is written then, the lists and the plays included.
///
/// It holds `AppState::jellyfin_gate` for reading from its plan, which reads the server the
/// settings record names, to its last Jellyfin call, so no move to another server comes between.
/// The write waits for the user changes' lock ([`crate::users::user_changes_guard`]), which a
/// reading of Jellyfin holds from its reading of the store to its write, so a reading under way
/// cannot store the old item's play again after it moved (rule 26). Under the lock a user's own
/// correction is `NotAllowed` once its title has left their list or the play is gone
/// ([`still_allowed`]), since the list page takes the same lock; then the plays and the list
/// changes are drawn again, and a plan they no longer match is `Changed` ([`follows_still`]).
///
/// A correction made is logged at info with the user's name, the two titles and the first eight
/// characters of the hash (rule 40). Then the old items' played marks are cleared on Jellyfin
/// ([`clear_old_marks`], rule 27), within ten seconds for all of those calls together and holding
/// no lock but the gate. When a list still holds a title no copy holds now, the reconcile and
/// episode jobs are woken (rule 22), and last the scan is woken, so the tree and Jellyfin follow
/// at once (rule 8).
pub(crate) async fn apply(
    app: &AppState,
    by: &UserRecord,
    subject: &Subject,
    target: Option<&Target>,
    drawn: &str,
    now: u64,
    tmdb_wait: Duration,
) -> Result<Plan, Refused> {
    let waits = Waits {
        tmdb: tmdb_wait,
        jellyfin: JELLYFIN_WAIT,
        #[cfg(test)]
        plan_drawn: None,
    };
    apply_within(app, by, subject, target, drawn, now, waits).await
}

/// How long a correction waits for TMDB, and for all of its Jellyfin calls together.
#[derive(Debug, Clone)]
struct Waits {
    tmdb: Duration,
    jellyfin: Duration,
    /// Told once the plan is drawn and its fingerprint checked, before the write waits for the
    /// user changes' lock, so a test can change the library between the two.
    #[cfg(test)]
    plan_drawn: Option<std::sync::Arc<tokio::sync::Notify>>,
}

/// [`apply`], waiting as `waits` says.
async fn apply_within(
    app: &AppState,
    by: &UserRecord,
    subject: &Subject,
    target: Option<&Target>,
    drawn: &str,
    now: u64,
    waits: Waits,
) -> Result<Plan, Refused> {
    let _server = app.jellyfin_gate.run().await;
    let plan = plan(app, by, subject, target, now, waits.tmdb).await?;
    let releases = || {
        let short: Vec<&str> = plan.copies.iter().map(|c| short_hash(&c.hash)).collect();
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
        numbering: None,
    };
    #[cfg(test)]
    if let Some(drawn) = &waits.plan_drawn {
        drawn.notify_one();
    }
    let written = {
        let _users = crate::users::user_changes_guard().await;
        still_allowed(&app.store, by, subject).await?;
        follows_still(app, &plan, now).await?;
        app.store.apply_correction(write).await
    };
    match written {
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
        let release = short_hash(&copy.hash);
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
    clear_old_marks(app, &plan.plays, waits.jellyfin).await;
    if !plan.refetch.is_empty() {
        app.reconcile_nudge.send_modify(|n| *n = n.wrapping_add(1));
    }
    app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
    Ok(plan)
}

/// Whether what follows `plan`'s copies for the plays and the lists, drawn again from the library
/// as it is now, is still what `plan` holds; `Changed` when it is not. [`apply`] calls it under
/// the user changes' lock, so a play stored or a list changed since the plan was drawn is never
/// overwritten by a plan drawn before it. The plan itself is drawn outside the lock, since it
/// waits for TMDB and a reading of Jellyfin would wait behind it.
async fn follows_still(app: &AppState, plan: &Plan, now: u64) -> Result<(), Refused> {
    let library = read_library(&app.store).await?;
    let follows = follow(&plan.copies, &library, now);
    let same = follows.plays == plan.plays
        && follows.lists == plan.lists
        && follows.entries_made == plan.entries_made
        && follows.refetch == plan.refetch;
    if same {
        Ok(())
    } else {
        Err(Refused::Changed)
    }
}

/// Rule 27: clear, on Jellyfin, the played mark and position each user had of an item whose play
/// moved, once, while Jellyfin still has the old item. Only the moves of a user linked to Jellyfin
/// count, and only with a Jellyfin client. Each such user's items are read once, and each item Jellyfin reports played or
/// started whose every film or episode (`jellyfin_sync::titles_of_item`) is one whose play moved
/// is cleared (`JellyfinClient::clear_played`). All of it gets `wait`; a call that fails, or a
/// Jellyfin that does not answer in time, is logged at warn and leaves the mark on the server,
/// where rule 26 keeps it from counting. No log carries the server's address or key.
async fn clear_old_marks(app: &AppState, plays: &[PlayMove], wait: Duration) {
    let mut moved_from: BTreeMap<&str, HashSet<&MappedItem>> = BTreeMap::new();
    for m in plays.iter().filter(|m| m.linked) {
        moved_from.entry(&m.user_id).or_default().insert(&m.from);
    }
    if moved_from.is_empty() {
        return;
    }
    let Some(jellyfin) = app.jellyfin_client.get() else {
        return;
    };
    let clear = async {
        for (user_id, moved) in &moved_from {
            let account = match app.store.try_get_user(user_id.to_string()).await {
                Ok(user) => user.and_then(|u| u.jellyfin_user_id),
                Err(e) => {
                    warn!("correction: user {user_id} could not be read, so the played marks of the old title stay on Jellyfin: {e}");
                    continue;
                }
            };
            let Some(account) = account else {
                continue;
            };
            let items = match jellyfin.user_items(&account).await {
                Ok(items) => items,
                Err(e) => {
                    warn!("correction: Jellyfin's items for user {user_id} could not be read, so the played marks of the old title stay there: {e}");
                    continue;
                }
            };
            for item in items.iter().filter(|i| i.played || i.position_secs > 0) {
                let mapped = titles_of_item(item, jellyfin.mount_path());
                if mapped.is_empty() || !mapped.iter().all(|m| moved.contains(m)) {
                    continue;
                }
                if let Err(e) = jellyfin.clear_played(&account, &item.id).await {
                    warn!("correction: the played mark Jellyfin holds of the old title for user {user_id} was not cleared: {e}");
                }
            }
        }
    };
    if tokio::time::timeout(wait, clear).await.is_err() {
        warn!(
            "correction: Jellyfin did not answer within {} s, so played marks of the old title may stay there",
            wait.as_secs()
        );
    }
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

/// The rest of the library as a plan reads it, to work out what follows a correction.
struct Library {
    /// Every record, by hash.
    records: Vec<(String, TorrentRecord)>,
    lists: ListSnapshot,
    /// Every user's watch state of every title.
    watch: Vec<(String, MediaType, u64, TitleWatch)>,
    users: Vec<UserRecord>,
    /// The id of the user titles added directly go to (`watchlist::designated_among`).
    designated: Option<String>,
    /// The Jellyfin server the settings record names.
    server: Option<String>,
    /// Whether first-start setup is finished; until it is, no list changes.
    setup_finished: bool,
}

fn unreadable(_: AppError) -> Refused {
    Refused::Unreadable
}

/// The rest of the library from `store`, each part read whole or the plan refused: a part taken
/// for empty would move plays and drop entries against nothing.
async fn read_library(store: &Store) -> Result<Library, Refused> {
    let users = store.try_all_users().await.map_err(unreadable)?;
    let setting = store
        .try_ui_setting(DIRECT_ADD_USER)
        .await
        .map_err(unreadable)?;
    let designated = designated_among(&users, setting.as_deref()).map(|u| u.id.clone());
    Ok(Library {
        records: store.try_all_torrents().await.map_err(unreadable)?,
        lists: store.list_snapshot().await.map_err(unreadable)?,
        watch: store.try_all_watch().await.map_err(unreadable)?,
        server: record_server(store).await.map_err(unreadable)?,
        setup_finished: store
            .try_setup_finished_at()
            .await
            .map_err(unreadable)?
            .is_some(),
        users,
        designated,
    })
}

/// What follows a correction for the plays and the lists.
#[derive(Debug, Default)]
struct Follows {
    lists: Vec<ListChange>,
    entries_made: Vec<usize>,
    plays: Vec<PlayMove>,
    refetch: Vec<TitleRef>,
}

/// What follows the correction of `copies` for the plays and the lists, given the rest of the
/// library as `library` holds it, at `now`: the plays that move ([`plays_moved`], rule 25), the
/// list changes ([`list_changes`], rules 23 and 24, none until first-start setup is finished) and
/// the titles to fetch again ([`to_fetch_again`], rule 22). Each is judged on the records as the
/// correction leaves them.
fn follow(copies: &[CopyChange], library: &Library, now: u64) -> Follows {
    let after = records_after(copies, &library.records);
    let moved = plays_moved(copies, library, &after, now);
    let (lists, entries_made) = if library.setup_finished {
        let rows = rows_after(library, &moved, now);
        list_changes(copies, library, &after, &moved, &rows, now)
    } else {
        (Vec::new(), Vec::new())
    };
    let refetch = to_fetch_again(copies, library, &after, &lists);
    Follows {
        lists,
        entries_made,
        plays: moved.into_iter().map(|m| m.play).collect(),
        refetch,
    }
}

/// Every record as the correction of `copies` leaves it.
fn records_after(
    copies: &[CopyChange],
    records: &[(String, TorrentRecord)],
) -> Vec<(String, TorrentRecord)> {
    let corrected = |hash: &str| copies.iter().any(|c| c.hash.eq_ignore_ascii_case(hash));
    records
        .iter()
        .filter(|(hash, _)| !corrected(hash))
        .cloned()
        .chain(copies.iter().map(|c| (c.hash.clone(), c.after.clone())))
        .collect()
}

/// A play that moves: the move, the item as stored before it, and the copy whose file it follows.
struct Moved<'a> {
    play: PlayMove,
    item: ItemWatch,
    copy: &'a CopyChange,
}

/// The film or episodes a placement is a copy of, each as a title and its `(season, episode)`.
fn items_of(placement: &Placement) -> Vec<MappedItem> {
    match placement {
        Placement::Film { tmdb_id } => vec![(MediaType::Movie, *tmdb_id, MOVIE_ITEM)],
        Placement::Episodes { tmdb_id, episodes } => episodes
            .iter()
            .map(|e| (MediaType::Show, *tmdb_id, *e))
            .collect(),
        Placement::Nothing { .. } => Vec::new(),
    }
}

/// Where the items `from`, a file's before the correction, go among `to`, the file's after it. An
/// item in both stays where it is. Each other item goes to the item of the same season and episode,
/// as an episode of a show corrected as a whole does (rule 25), and the rest pair off in order, as
/// a film corrected to an episode does. An item left with none to go to does not move.
fn paired(from: &[MappedItem], to: &[MappedItem]) -> Vec<(MappedItem, MappedItem)> {
    let mut open: Vec<MappedItem> = to.iter().filter(|t| !from.contains(t)).cloned().collect();
    let mut pairs = Vec::new();
    let mut unmatched = Vec::new();
    for f in from.iter().filter(|f| !to.contains(f)) {
        match open.iter().position(|t| t.2 == f.2) {
            Some(i) => pairs.push((f.clone(), open.remove(i))),
            None => unmatched.push(f.clone()),
        }
    }
    pairs.extend(unmatched.into_iter().zip(open));
    pairs
}

/// The items whose plays may follow the files of `copy` (rule 25), file by file in the record's
/// order ([`paired`]), each item once.
fn item_moves(copy: &CopyChange) -> Vec<(MappedItem, MappedItem)> {
    let (Files::Read(before), Files::Read(after)) = (&copy.before.files, &copy.after.files) else {
        return Vec::new();
    };
    let mut moves: Vec<(MappedItem, MappedItem)> = Vec::new();
    for (was, is) in before.iter().zip(after) {
        if was.path != is.path || was.placement == is.placement {
            continue;
        }
        for (from, to) in paired(&items_of(&was.placement), &items_of(&is.placement)) {
            if !moves.iter().any(|(f, _)| *f == from) {
                moves.push((from, to));
            }
        }
    }
    moves
}

/// Whether `record` is a copy of the film or episode `item`: the film's copy, a film among its
/// titles while its files are unread, or the episode as `TorrentRecord::episodes_of` gives it (a
/// file placed on it, or, while the files are unread, an episode of the record's only title).
fn holds_item(record: &TorrentRecord, (media_type, tmdb_id, episode): &MappedItem) -> bool {
    match media_type {
        MediaType::Movie => {
            record.film_copy(*tmdb_id).is_some()
                || (matches!(record.files, Files::Unread { .. })
                    && record.holds(MediaKind::Movie, *tmdb_id))
        }
        MediaType::Show => record.episodes_of(*tmdb_id).contains(episode),
    }
}

/// Whether `record` holds the title (ruling 15): a file placed on the film or on an episode of
/// the show. While its files are unread, nothing is placed yet, so it holds a film it names among
/// its titles, and a show whose episodes it lists when the show is its only title. A file shown
/// beside the title does not count.
fn holds_title(record: &TorrentRecord, (media_type, tmdb_id): &TitleKey) -> bool {
    match media_type {
        MediaType::Movie => holds_item(record, &(MediaType::Movie, *tmdb_id, MOVIE_ITEM)),
        MediaType::Show => !record.episodes_of(*tmdb_id).is_empty(),
    }
}

/// Whether a record in `records` that counts holds `title` as its own: it holds the title
/// ([`holds_title`]), and it was added directly or DMM fetched it for the title
/// (`keeping::own_titles`, ruling 16). Such a record keeps the title waiting for the designated
/// user's list by itself.
fn held_as_its_own(records: &[(String, TorrentRecord)], title: &TitleKey) -> bool {
    records
        .iter()
        .any(|(_, r)| r.counts() && holds_title(r, title) && own_titles(r).contains(title))
}

/// The plays that move (rule 25). A user's play of a film or episode a moved file was a copy of
/// moves with the file to what it is now when all three hold: no record that counts holds that
/// film or episode once the correction is made, whatever its status (decision 12), so the file was
/// its only copy; the play is dated, and not older than the release's stay in the library
/// (`TorrentRecord::in_library_since`); and the user has no later play of the item it goes to.
/// Of two plays of one user that would go to one item, the later goes, the first of them when
/// they are of the same time, and the other stays. Each move is at `now`, and is to be written to
/// Jellyfin when its user is linked to it (rule 27, decision 10), naming the server the settings
/// record names when it names one.
fn plays_moved<'a>(
    copies: &'a [CopyChange],
    library: &Library,
    after: &[(String, TorrentRecord)],
    now: u64,
) -> Vec<Moved<'a>> {
    let watch: HashMap<(&str, &MediaType, u64), &TitleWatch> = library
        .watch
        .iter()
        .map(|(user, media_type, id, w)| ((user.as_str(), media_type, *id), w))
        .collect();
    let stored = |user: &str, (media_type, id, (season, episode)): &MappedItem| {
        watch
            .get(&(user, media_type, *id))
            .and_then(|w| w.item(*season, *episode))
    };
    let still_held =
        |item: &MappedItem| after.iter().any(|(_, r)| r.counts() && holds_item(r, item));
    let candidates: Vec<(&CopyChange, MappedItem, MappedItem)> = copies
        .iter()
        .flat_map(|copy| item_moves(copy).into_iter().map(move |(f, t)| (copy, f, t)))
        .filter(|(_, from, _)| !still_held(from))
        .collect();
    let users: BTreeSet<&str> = library.watch.iter().map(|(u, ..)| u.as_str()).collect();
    let mut moved = Vec::new();
    for user in users {
        let linked = library
            .users
            .iter()
            .any(|u| u.id == user && u.jellyfin_user_id.is_some());
        let server = library.server.clone().filter(|_| linked);
        let mut landing: Vec<Moved<'a>> = Vec::new();
        for (copy, from, to) in &candidates {
            let Some(item) = stored(user, from) else {
                continue;
            };
            let Some(played_at) = item.last_played_at else {
                continue;
            };
            if played_at < copy.before.in_library_since() {
                continue;
            }
            let later_there = stored(user, to)
                .and_then(|b| b.last_played_at)
                .is_some_and(|b| b > played_at);
            if later_there {
                continue;
            }
            let play = Moved {
                play: PlayMove {
                    user_id: user.to_string(),
                    from: from.clone(),
                    to: to.clone(),
                    at: now,
                    server: server.clone(),
                    linked,
                },
                item: item.clone(),
                copy,
            };
            match landing.iter_mut().find(|m| m.play.to == *to) {
                Some(there) if there.item.last_played_at >= Some(played_at) => {}
                Some(there) => *there = play,
                None => landing.push(play),
            }
        }
        moved.extend(landing);
    }
    moved
}

/// Each user's watch state of each title `moved` takes a play from or brings one to, as the moves
/// leave it at `now` (as `Store::move_plays` moves them), keyed by user, media type and title.
fn rows_after(
    library: &Library,
    moved: &[Moved<'_>],
    now: u64,
) -> HashMap<(String, MediaType, u64), TitleWatch> {
    let key =
        |user: &str, (media_type, id, _): &MappedItem| (user.to_string(), media_type.clone(), *id);
    let mut rows: HashMap<(String, MediaType, u64), TitleWatch> = HashMap::new();
    for m in moved {
        for item in [&m.play.from, &m.play.to] {
            let (media_type, id) = title_of(item);
            rows.entry(key(&m.play.user_id, item)).or_insert_with(|| {
                library
                    .watch
                    .iter()
                    .find(|(u, t, i, _)| *u == m.play.user_id && *t == media_type && *i == id)
                    .map(|(.., w)| w.clone())
                    .unwrap_or_default()
            });
        }
    }
    let mut taken = Vec::new();
    for m in moved {
        let (_, _, (season, episode)) = m.play.from;
        if let Some(w) = rows.get_mut(&key(&m.play.user_id, &m.play.from)) {
            if let Some(item) = w.take_out(season, episode, now) {
                taken.push((m, item));
            }
        }
    }
    for (m, item) in taken {
        let (_, _, (season, episode)) = m.play.to;
        if let Some(w) = rows.get_mut(&key(&m.play.user_id, &m.play.to)) {
            w.put_moved(
                ItemWatch {
                    season,
                    episode,
                    ..item
                },
                false,
            );
        }
    }
    rows
}

/// The title of an item.
fn title_of((media_type, id, _): &MappedItem) -> TitleKey {
    (media_type.clone(), *id)
}

/// The titles the files the correction of `copies` moves were shown as or beside before it.
fn shown_before(copies: &[CopyChange]) -> BTreeSet<TitleKey> {
    let mut titles = BTreeSet::new();
    for copy in copies {
        let (Files::Read(before), Files::Read(after)) = (&copy.before.files, &copy.after.files)
        else {
            continue;
        };
        for (was, is) in before.iter().zip(after) {
            if was.path == is.path && was.placement != is.placement {
                if let Some(t) = placed_title(&was.placement) {
                    titles.insert((media_type_of(t.kind), t.tmdb_id));
                }
            }
        }
    }
    titles
}

/// The list changes that follow the correction of `copies` and the plays `moved`, with each
/// user's watch state as the moves leave it (`rows`), at `now`. Returns them in the order of their
/// user and title, one per user and title, with the indexes of the entries made at `now`.
///
/// For each title A the moved files were shown as or beside (rule 23), an entry that exists only
/// because of this copy is dropped with no record of its leaving (`ListChange::Drop`): one added
/// directly once no record holds A as its own ([`held_as_its_own`], ruling 16), and one made
/// because its user started A once every play that user had of A moved. An entry a person made
/// stays. A user whose entry for A came off because they finished it, and whose play that
/// finished it moved (a play watched to the end, dated no later than the entry left), gets A back
/// as its entry was, and the record of its leaving goes, as with any add; an entry added directly
/// comes back only while a record holds A as its own. A record from before entries were kept
/// with it puts back an entry made in the UI, except for the designated user when the copy had
/// been added directly (decision 11).
///
/// Then for each title B a user's plays moved to (rule 24, decision 13), a user who does not list
/// B gets it on their list as started, unless B is a film the moved play finished, or B left their
/// list no earlier than the latest play that moved there. B on no list then waits for the
/// designated user's list, as `keeping::waiting_for_the_designated_user` finds it.
fn list_changes(
    copies: &[CopyChange],
    library: &Library,
    after: &[(String, TorrentRecord)],
    moved: &[Moved<'_>],
    rows: &HashMap<(String, MediaType, u64), TitleWatch>,
    now: u64,
) -> (Vec<ListChange>, Vec<usize>) {
    let lists = &library.lists;
    let of = |user: &str, title: &TitleKey| (user.to_string(), title.0.clone(), title.1);
    let is_of =
        |media_type: &MediaType, id: u64, title: &TitleKey| *media_type == title.0 && id == title.1;
    let lists_it = |user: &str, title: &TitleKey| {
        lists
            .entries
            .iter()
            .any(|e| e.user_id == user && is_of(&e.media_type, e.tmdb_id, title))
    };
    let moved_from = |user: &str, title: &TitleKey| -> Vec<&Moved<'_>> {
        moved
            .iter()
            .filter(|m| m.play.user_id == user && title_of(&m.play.from) == *title)
            .collect()
    };
    // Each change with whether it makes an entry at `now`, by user and title.
    let mut changes: BTreeMap<(String, MediaType, u64), (ListChange, bool)> = BTreeMap::new();

    for title in shown_before(copies) {
        let held_as_own = held_as_its_own(after, &title);
        for e in lists
            .entries
            .iter()
            .filter(|e| is_of(&e.media_type, e.tmdb_id, &title))
        {
            // An entry its user keeps for ever is theirs, as one a person made is.
            let only_this_copy = !e.keep_forever
                && match e.origin {
                    EntryOrigin::DirectAdd => !held_as_own,
                    EntryOrigin::StartedWatching => {
                        !moved_from(&e.user_id, &title).is_empty()
                            && rows
                                .get(&of(&e.user_id, &title))
                                .is_some_and(|w| w.items.is_empty())
                    }
                    EntryOrigin::Ui | EntryOrigin::Setup => false,
                };
            if only_this_copy {
                let drop = ListChange::Drop {
                    user_id: e.user_id.clone(),
                    media_type: title.0.clone(),
                    tmdb_id: title.1,
                    added_at: e.added_at,
                    counts_from: e.counts_from,
                };
                changes.insert(of(&e.user_id, &title), (drop, false));
            }
        }
        for left in lists.left.iter().filter(|l| {
            l.reason == LeftReason::Finished
                && is_of(&l.media_type, l.tmdb_id, &title)
                && !lists_it(&l.user_id, &title)
        }) {
            let finishing = moved_from(&left.user_id, &title).into_iter().find(|m| {
                m.item.played
                    && m.item.position_secs == 0
                    && m.item.last_played_at.is_some_and(|at| at <= left.left_at)
            });
            let Some(finishing) = finishing else {
                continue;
            };
            let arrived_directly = arrival_before_corrections(
                &finishing.copy.before,
                &finishing.copy.corrections_before,
            )
            .0 == Origin::AddedDirectly;
            let back = match &left.entry {
                Some(entry) if entry.origin == EntryOrigin::DirectAdd && !held_as_own => continue,
                Some(entry) => (ListChange::Add(entry.clone()), false),
                None if arrived_directly
                    && library.designated.as_deref() == Some(left.user_id.as_str()) =>
                {
                    continue
                }
                None => {
                    let entry = new_entry(
                        &left.user_id,
                        title.0.clone(),
                        title.1,
                        EntryOrigin::Ui,
                        now,
                        false,
                    );
                    (ListChange::Add(entry), true)
                }
            };
            changes.insert(of(&left.user_id, &title), back);
        }
    }

    for m in moved {
        let (user, title) = (m.play.user_id.as_str(), title_of(&m.play.to));
        let key = of(user, &title);
        if changes.contains_key(&key) || lists_it(user, &title) {
            continue;
        }
        let finished = title.0 == MediaType::Movie && movie_finished(rows.get(&key), None);
        let latest = moved
            .iter()
            .filter(|n| n.play.user_id == user && title_of(&n.play.to) == title)
            .filter_map(|n| n.item.last_played_at)
            .max();
        let left_since = lists.left.iter().any(|l| {
            l.user_id == user
                && is_of(&l.media_type, l.tmdb_id, &title)
                && latest.is_none_or(|at| l.left_at >= at)
        });
        if finished || left_since {
            continue;
        }
        let entry = new_entry(
            user,
            title.0.clone(),
            title.1,
            EntryOrigin::StartedWatching,
            now,
            false,
        );
        changes.insert(key, (ListChange::Add(entry), true));
    }

    let mut made = Vec::new();
    let changes = changes
        .into_values()
        .enumerate()
        .map(|(i, (change, made_now))| {
            if made_now {
                made.push(i);
            }
            change
        })
        .collect();
    (changes, made)
}

/// The titles to fetch again once the correction of `copies` and the list changes `lists` are made
/// (rule 22): each title the moved files were shown as or beside that a list still holds and no
/// record that counts holds ([`holds_title`], ruling 15). A listed show is also fetched again when
/// an episode of it a corrected copy supplied is left with no record that counts holding it,
/// though other records hold other episodes (ruling 17).
fn to_fetch_again(
    copies: &[CopyChange],
    library: &Library,
    after: &[(String, TorrentRecord)],
    lists: &[ListChange],
) -> Vec<TitleRef> {
    let dropped = |user: &str, title: &TitleKey| {
        lists.iter().any(|c| {
            matches!(c, ListChange::Drop { user_id, media_type, tmdb_id, .. }
                if user_id == user && *media_type == title.0 && *tmdb_id == title.1)
        })
    };
    let listed = |title: &TitleKey| {
        let kept = library.lists.entries.iter().any(|e| {
            e.media_type == title.0 && e.tmdb_id == title.1 && !dropped(&e.user_id, title)
        });
        let added = lists.iter().any(
            |c| matches!(c, ListChange::Add(e) if e.media_type == title.0 && e.tmdb_id == title.1),
        );
        kept || added
    };
    let counting = || after.iter().filter(|(_, r)| r.counts()).map(|(_, r)| r);
    let lost = |title: &TitleKey| {
        if !counting().any(|r| holds_title(r, title)) {
            return true;
        }
        let (media_type, id) = title;
        *media_type == MediaType::Show
            && copies
                .iter()
                .flat_map(|c| c.before.episodes_of(*id))
                .any(|e| !counting().any(|r| holds_item(r, &(MediaType::Show, *id, e))))
    };
    shown_before(copies)
        .into_iter()
        .filter(|title| listed(title) && lost(title))
        .map(|(media_type, tmdb_id)| TitleRef {
            kind: match media_type {
                MediaType::Movie => MediaKind::Movie,
                MediaType::Show => MediaKind::Series,
            },
            tmdb_id,
        })
        .collect()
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
    /// The shows' translations in force, which a show's files are read in.
    numberings: &'a Numberings,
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
/// read its files yet (rule 18). A copy's page offers no change while it refuses.
pub(crate) fn files_to_correct(record: &TorrentRecord) -> Result<&[FileRecord], Refused> {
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
    listing_among(store.load_all_infos().await.values(), hash, files)
}

/// [`listing_for`] among the cached listings `infos`, so a caller that draws many records reads
/// the cache once.
pub(crate) fn listing_among<'a>(
    infos: impl IntoIterator<Item = &'a TorrentInfo>,
    hash: &str,
    files: &[FileRecord],
) -> TorrentInfo {
    infos
        .into_iter()
        .find(|info| {
            info.hash.eq_ignore_ascii_case(hash)
                && files.iter().all(|f| {
                    info.files
                        .iter()
                        .any(|l| l.path == f.path && l.bytes == f.bytes)
                })
        })
        .cloned()
        .unwrap_or_else(|| listing_of_files(files))
}

/// A record's files as a listing of them, each selected, so they pair with corrections as a
/// listing's files do (ruling 4).
pub(crate) fn listing_of_files(files: &[FileRecord]) -> TorrentInfo {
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
/// from the corrections and the record, and its origin follows [`arrival_after`] (rule 17), except
/// that an undo that leaves the release no correction takes the arrival the row recorded (rule 13).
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
    // The placements the names of the files at `moving` give as files of the show `show`, in
    // order: read in one numbering with the record's other video files on or beside the show that
    // no correction names, under the show's translation and for the episode the copy was fetched
    // for ([`show_placements`]). With no translation each file is read on its own.
    let read_as_the_show = |show: u64, moving: &[usize]| {
        let in_the_show = |file: &FileRecord| {
            placed_title(&file.placement)
                == Some(TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: show,
                })
        };
        let read: Vec<usize> = (0..files.len())
            .filter(|j| {
                moving.contains(j)
                    || (in_the_show(&files[*j])
                        && correction_of(&files[*j]).is_none()
                        && is_video_file(&files[*j].path))
            })
            .collect();
        let videos = read
            .iter()
            .map(|&j| listed(drawn.listing, &files[j]))
            .collect::<Result<Vec<_>, _>>()?;
        let searched = record.fetched_for.and_then(|f| f.episode_of(show));
        let numbering = drawn.numberings.of(show);
        Ok::<_, Refused>(
            read.into_iter()
                .zip(show_placements(
                    drawn.listing,
                    &videos,
                    show,
                    numbering,
                    searched,
                ))
                .filter(|(j, _)| moving.contains(j))
                .map(|(_, placed)| placed)
                .collect::<Vec<_>>(),
        )
    };

    // Each file that moves, by its index, with its new placement and how its name was read for it.
    let mut moves: Vec<(usize, Placement, FileNumbering)> = Vec::new();
    let mut undone: Vec<&Correction> = Vec::new();
    let as_named = |placement: Placement| (placement, FileNumbering::AsNamed);
    let (from, to, scope) = match change {
        Change::File { path, to } => {
            let i = correctable_file(files, path)?;
            let (placement, numbering) = match &to {
                Resolved::Film(t) => as_named(Placement::Film { tmdb_id: t.tmdb_id }),
                Resolved::Episodes(t, episodes) => as_named(Placement::Episodes {
                    tmdb_id: t.tmdb_id,
                    episodes: episodes.clone(),
                }),
                Resolved::Show(t) => read_as_the_show(t.tmdb_id, &[i])?
                    .pop()
                    .unwrap_or_else(|| as_named(Placement::Nothing { beside: None })),
                Resolved::Nothing => as_named(Placement::Nothing { beside: None }),
            };
            moves.push((i, placement, numbering));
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
                Resolved::Film(t) => film_placements(&videos, t.tmdb_id)
                    .into_iter()
                    .map(as_named)
                    .collect(),
                Resolved::Show(t) => read_as_the_show(t.tmdb_id, &moved)?,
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
                    .map(as_named)
                    .collect(),
                Resolved::Nothing => {
                    vec![as_named(Placement::Nothing { beside: None }); moved.len()]
                }
            };
            moves = moved
                .into_iter()
                .zip(placements)
                .map(|(j, (placement, numbering))| (j, placement, numbering))
                .collect();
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
                    moves.push((j, c.was.clone(), FileNumbering::AsNamed));
                    if let Some(title) = held_title(record, &file.placement) {
                        if !from.contains(&title) {
                            from.push(title);
                        }
                    }
                }
            }
            // A file put back on or beside a show is read again as the show's file, with the
            // others put back on it: it may have been read in a translation when it was placed,
            // which its placement alone does not say, and the show's numbering may have changed
            // since, to another translation or to none.
            let mut shows: Vec<u64> = Vec::new();
            for (_, was, _) in &moves {
                if let Some(TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id,
                }) = placed_title(was)
                {
                    if !shows.contains(&tmdb_id) {
                        shows.push(tmdb_id);
                    }
                }
            }
            for show in shows {
                let back: Vec<usize> = moves
                    .iter()
                    .filter(|(_, was, _)| {
                        placed_title(was)
                            == Some(TitleRef {
                                kind: MediaKind::Series,
                                tmdb_id: show,
                            })
                    })
                    .map(|(j, _, _)| *j)
                    .collect();
                let read = read_as_the_show(show, &back)?;
                for (j, placed) in back.into_iter().zip(read) {
                    if let Some(m) = moves.iter_mut().find(|(k, _, _)| *k == j) {
                        (m.1, m.2) = placed;
                    }
                }
            }
            (from, said.was_title.clone(), said.scope)
        }
    };
    // A change that shows every file as it is shown now changes nothing, though its row would say
    // it (ruling 21); an undo always takes a row away.
    if undone.is_empty()
        && moves
            .iter()
            .all(|(j, p, n)| files[*j].placement == *p && files[*j].numbering == *n)
    {
        return Err(Refused::NothingToChange);
    }

    let corrected = |j: usize,
                     placement: &Placement,
                     numbering: FileNumbering,
                     earlier: Option<&Correction>| {
        let file = &files[j];
        Correction {
            path: file.path.clone(),
            bytes: file.bytes,
            to: placement.clone(),
            numbering,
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
            let moved = moves.iter().position(|(j, _, _)| {
                correction_of(&files[*j]).is_some_and(|earlier| std::ptr::eq(earlier, c))
            });
            match moved {
                Some(k) => {
                    let (j, placement, numbering) = &moves[k];
                    corrections.push(corrected(*j, placement, *numbering, Some(c)));
                    written[k] = true;
                }
                None => corrections.push(c.clone()),
            }
        }
        for ((j, placement, numbering), written) in moves.iter().zip(written) {
            if !written {
                corrections.push(corrected(*j, placement, *numbering, None));
            }
        }
    } else {
        corrections = row.iter().filter(|c| !is_undone(c)).cloned().collect();
        put_back = moves
            .iter()
            .filter_map(|(j, _, _)| correction_of(&files[*j])?.was_title.clone())
            .collect();
    }

    let mut placed = files.to_vec();
    for (j, placement, numbering) in &moves {
        placed[*j].placement = placement.clone();
        placed[*j].numbering = *numbering;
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
    // An undo that leaves the release no correction puts the copy back as DMM read it before its
    // first correction, how it arrived included (rule 13); otherwise the arrival follows what the
    // copy holds now (rule 17).
    (after.origin, after.fetched_for) = if !undone.is_empty() && corrections.is_empty() {
        arrived
    } else {
        arrival_after(record, arrived, &after)
    };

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

/// Whether the selection slot `slot`, which names `record`'s release with `entry`, still serves
/// what it is for (ruling 12). A film's slot (`m|tmdb`) does while any file of the release is
/// placed on the film, whatever file it names, since the tree serves a film by the release its
/// slot names; a file shown beside the film does not count. An episode's slot
/// (`e|tmdb|season|episode`) does only while the file it names is placed on the episode, since
/// the tree checks an episode's slot by its file: another file of the release placed on it does
/// not count. A slot of another shape is left alone.
pub(crate) fn serves(record: &TorrentRecord, slot: &str, entry: &SelectionEntry) -> bool {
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

/// How the copy `after` counts as having arrived (rules 13 and 17, rulings 13 and 14): a copy DMM
/// fetched (`arrived`) that holds what it was fetched for is fetched, with what it was fetched for;
/// one that does not hold it is added directly, with nothing it was fetched for, also when it did
/// not hold it before the correction either. A copy added directly stays as it was (`before`).
fn arrival_after(
    before: &TorrentRecord,
    arrived: (Origin, Option<FetchedFor>),
    after: &TorrentRecord,
) -> (Origin, Option<FetchedFor>) {
    match arrived {
        (Origin::Fetched, fetched_for) if holds_what_it_was_fetched_for(after, fetched_for) => {
            (Origin::Fetched, fetched_for)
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
                numbering: FileNumbering::AsNamed,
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

    /// Rule 17 and ruling 13: a copy fetched for a whole show whose files were all shown beside
    /// it, and so held none of it, corrected as a whole to a film, holds nothing it was fetched
    /// for and becomes added directly, and the film waits for the designated user's list. The
    /// undo that leaves the release no correction puts it back as DMM read it before (rule 13):
    /// fetched for the show, and so not protected from dedup and the prune as a copy added
    /// directly with files DMM could not place would be.
    #[tokio::test]
    async fn a_fetched_copy_whose_files_were_all_beside_its_show_becomes_added_directly() {
        let before = fetched(
            &breaking_bad(),
            vec![breaking_bad()],
            vec![
                beside("Breaking.Bad.Part.One.mkv", 2 * GB, MediaKind::Series, 1396),
                beside("Breaking.Bad.Part.Two.mkv", GB, MediaKind::Series, 1396),
            ],
        );
        let store = store_with(before).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let whole = Subject::Title {
            hash: HASH.into(),
            title: TitleRef {
                kind: MediaKind::Series,
                tmdb_id: 1396,
            },
        };
        corrected(&app, &whole, Some(&Target::Film(206647))).await;
        let after = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(
            (after.origin, after.fetched_for),
            (Origin::AddedDirectly, None)
        );
        let records = store.try_all_torrents().await.unwrap();
        let (listed, leaving) =
            crate::keeping::listed_and_leaving(&store.list_snapshot().await.unwrap());
        assert!(
            crate::keeping::waiting_for_the_designated_user(&records, &listed, &leaving)
                .contains(&SPECTRE_KEY)
        );

        corrected_at(&app, &undo("Breaking.Bad.Part.One.mkv"), None, NOW + 60).await;
        let undone = store.get_torrent(HASH.into()).await.unwrap();
        assert_eq!(
            (undone.origin, undone.fetched_for),
            (
                Origin::Fetched,
                Some(FetchedFor {
                    kind: MediaKind::Series,
                    tmdb_id: 1396,
                    season: None,
                    episode: None,
                })
            )
        );
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
        assert!(!crate::keeping::protected(&undone, &[]));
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

    /// Rules 28 and 29: an admin corrects any file or title of a copy. A member does not, even of
    /// a title on their list that they started, and removes no correction; and an admin's own
    /// correction of a title they neither list nor started is refused as a member's is.
    #[tokio::test]
    async fn an_admin_may_still_use_file_and_title() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let target = Target::Film(206647);
        let title = Subject::Title {
            hash: HASH.into(),
            title: movie(37724),
        };
        assert!(planned(&app, &file_subject(SKYFALL_FILE), Some(&target))
            .await
            .is_ok());
        assert!(planned(&app, &title, Some(&target)).await.is_ok());
        let mine = Subject::Mine {
            title: movie(37724),
            episode: None,
        };
        assert_eq!(
            planned(&app, &mine, Some(&target)).await,
            Err(Refused::NotAllowed),
            "the admin neither lists nor started Skyfall"
        );

        corrected(&app, &file_subject(SKYFALL_FILE), Some(&target)).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SPECTRE_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(206647), 600, PLAYED_AT).await;
        serving(&app, &[HASH]).await;
        let as_member = |subject: Subject, target: Option<Target>| {
            let (app, member) = (&app, &member);
            async move { plan(app, member, &subject, target.as_ref(), NOW, WAIT).await }
        };
        let back = Some(Target::Film(37724));
        for subject in [
            file_subject(SKYFALL_FILE),
            Subject::Title {
                hash: HASH.into(),
                title: movie(206647),
            },
        ] {
            assert_eq!(
                as_member(subject.clone(), back).await,
                Err(Refused::NotAllowed),
                "{subject:?}"
            );
        }
        assert_eq!(
            as_member(undo(SKYFALL_FILE), None).await,
            Err(Refused::NotAllowed)
        );
        let mine = Subject::Mine {
            title: movie(206647),
            episode: None,
        };
        assert!(as_member(mine, back).await.is_ok(), "their own is allowed");
    }

    /// The member's correction of their own title (rule 29).
    fn mine(title: TitleRef, episode: Option<(u32, u32)>) -> Subject {
        Subject::Mine { title, episode }
    }

    /// The member's plan of `subject` to `target` at `NOW`.
    async fn members_plan(
        app: &AppState,
        subject: &Subject,
        target: Option<&Target>,
    ) -> Result<Plan, Refused> {
        plan(app, &member(), subject, target, NOW, WAIT).await
    }

    /// Build the served tree as a scan does, from the records of `hashes`, the torrents the debrid
    /// service lists, each listed as its record holds its files, with the stored selection and
    /// episode files named as `names` says.
    async fn serve(app: &AppState, hashes: &[&str], names: crate::vfs::EpisodeNames) {
        let mut shown = Vec::new();
        for hash in hashes {
            let record = app.store.get_torrent((*hash).into()).await.unwrap();
            let Files::Read(files) = &record.files else {
                panic!("{hash}'s files are unread");
            };
            let listed: Vec<(&str, u64)> =
                files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
            shown.push(crate::vfs::ShownTorrent {
                info: crate::vfs::test_support::torrent_of(hash, hash, &listed),
                placed: crate::torrents::Placed {
                    titles: record.titles.clone(),
                    files: files.clone(),
                },
                fallback: crate::vfs::MediaMetadata {
                    title: hash.to_string(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: None,
                },
            });
        }
        let selection = app.store.all_selection().await.into_iter().collect();
        *app.vfs.write().await = crate::vfs::DebridVfs::build_placed(shown, &selection, names);
    }

    /// [`serve`] with each file under its own name.
    async fn serving(app: &AppState, hashes: &[&str]) {
        serve(app, hashes, crate::vfs::EpisodeNames::Original).await;
    }

    /// Rule 29: a member may correct a film on their list that they started. A film on their list
    /// they have not started, and one they started that is not on their list, are not offered and
    /// are refused.
    #[tokio::test]
    async fn a_user_may_correct_a_listed_film_they_have_started() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        serving(&app, &[HASH]).await;
        let member = member();
        let skyfall_mine = mine(movie(37724), None);

        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        assert_eq!(
            may_correct(&store, &member, movie(37724)).await.unwrap(),
            Vec::<(u32, u32)>::new(),
            "listed, not started"
        );
        assert_eq!(
            members_plan(&app, &skyfall_mine, Some(&to_spectre())).await,
            Err(Refused::NotAllowed)
        );

        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        assert_eq!(
            may_correct(&store, &member, movie(37724)).await.unwrap(),
            [MOVIE_ITEM]
        );
        let plan = members_plan(&app, &skyfall_mine, Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(the_copy(&plan).hash, HASH);
        assert_eq!(
            placements(&the_copy(&plan).after),
            [
                at(SKYFALL_FILE, the_film_is(206647)),
                at(SKYFALL_720P, beside_title(movie(206647)))
            ]
        );
        assert!(the_copy(&plan)
            .corrections
            .iter()
            .all(|c| c.by == member.id && c.by_name == member.name));
        assert_eq!(
            members_plan(&app, &mine(movie(37724), Some((1, 1))), Some(&to_spectre())).await,
            Err(Refused::NotAllowed),
            "a film has no episode"
        );

        let elsewhere = added_directly(
            vec![inception()],
            vec![film_file("Inception.2010.mkv", 8 * GB, 27205)],
        );
        store
            .put_torrent(OTHER_HASH.into(), elsewhere)
            .await
            .unwrap();
        started(&store, &member.id, the_film(27205), 600, PLAYED_AT).await;
        assert!(may_correct(&store, &member, movie(27205))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            members_plan(&app, &mine(movie(27205), None), Some(&to_spectre())).await,
            Err(Refused::NotAllowed),
            "started, not listed"
        );

        // A film's play is of the film alone: a row that holds another item is no play of it.
        listed(
            &store,
            vec![entry(
                &member.id,
                (MediaType::Movie, 27205),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        let not_the_film = TitleWatch {
            items: vec![ItemWatch {
                season: 1,
                episode: 1,
                played: false,
                position_secs: 600,
                last_played_at: Some(PLAYED_AT),
            }],
            ..TitleWatch::default()
        };
        store.put_raw_watch_row(
            &member.id,
            MediaType::Movie,
            27205,
            &serde_json::to_vec(&not_the_film).unwrap(),
        );
        assert!(may_correct(&store, &member, movie(27205))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            members_plan(&app, &mine(movie(27205), None), Some(&to_spectre())).await,
            Err(Refused::NotAllowed),
            "no play of the film"
        );
    }

    /// Rule 29: a member may correct one episode they started, and only the file the library
    /// serves it from moves; an episode they have not started is refused.
    #[tokio::test]
    async fn a_user_may_correct_one_episode_they_have_started() {
        let store = store_with(breaking_bad_pair()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        serving(&app, &[HASH]).await;
        let member = member();
        listed(
            &store,
            vec![entry(
                &member.id,
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        started(&store, &member.id, the_episode(1396, 1, 2), 60, PLAYED_AT).await;
        assert_eq!(
            may_correct(&store, &member, series(1396)).await.unwrap(),
            [(1, 2)]
        );

        let plan = members_plan(
            &app,
            &mine(series(1396), Some((1, 2))),
            Some(&to_episode(1396, 2, 5)),
        )
        .await
        .unwrap();
        assert_eq!(the_copy(&plan).hash, HASH);
        assert_eq!(
            placements(&the_copy(&plan).after),
            [
                at("Breaking.Bad.S01E01.mkv", on_episodes(1396, &[(1, 1)])),
                at("Breaking.Bad.S01E02.mkv", on_episodes(1396, &[(2, 5)])),
            ]
        );
        assert_eq!(the_copy(&plan).corrections.len(), 1);
        assert_eq!(the_copy(&plan).corrections[0].scope, Scope::File);

        assert_eq!(
            members_plan(
                &app,
                &mine(series(1396), Some((1, 1))),
                Some(&to_episode(1396, 2, 5)),
            )
            .await,
            Err(Refused::NotAllowed),
            "not started"
        );
    }

    /// Rule 30, ruling 18: the copy corrected is the one the served tree serves the film or the
    /// episode from. A film's slot on a release the debrid service does not list decides nothing,
    /// as in the tree; of two copies of an episode under one name the tree serves the larger
    /// torrent's, though the other's file is the larger; and an item the tree serves from no copy
    /// is `NoSuchCopy`.
    #[tokio::test]
    async fn the_copy_is_the_one_the_library_serves() {
        const THIRD: &str = "3333333344444444555555556666666677777777";
        const FOURTH: &str = "4444444455555555666666667777777788888888";
        let store = store_with(only_skyfall()).await;
        let smaller = added_directly(
            vec![skyfall()],
            vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
        );
        store.put_torrent(OTHER_HASH.into(), smaller).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        let film_plan =
            || async { members_plan(&app, &mine(movie(37724), None), Some(&to_spectre())).await };
        let served = || async { the_copy(&film_plan().await.unwrap()).hash.clone() };

        assert_eq!(
            film_plan().await,
            Err(Refused::NoSuchCopy),
            "the tree serves the film from no copy"
        );
        serving(&app, &[HASH, OTHER_HASH]).await;
        assert_eq!(served().await, HASH, "no slot: the tree's");
        store
            .put_selection(
                crate::store::movie_slot(37724),
                SelectionEntry {
                    hash: OTHER_HASH.to_ascii_uppercase(),
                    file_path: "Skyfall.720p.mkv".into(),
                },
            )
            .await
            .unwrap();
        serving(&app, &[HASH, OTHER_HASH]).await;
        assert_eq!(served().await, OTHER_HASH, "the slot's");
        // The slot's release is no longer in the account: the tree serves the other copy.
        serving(&app, &[HASH]).await;
        assert_eq!(served().await, HASH, "the slot's copy is not served");

        // An episode with no slot: two copies of S01E01 under one name. The tree serves the larger
        // torrent's (the pack's), whose file is the smaller.
        let pack = added_directly(
            vec![breaking_bad()],
            vec![
                episode_file("BB.S01/Breaking.Bad.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
                episode_file("BB.S01/Breaking.Bad.S01E02.mkv", 6 * GB, 1396, &[(1, 2)]),
            ],
        );
        store.put_torrent(THIRD.into(), pack).await.unwrap();
        let single = added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S01E01.mkv",
                3 * GB,
                1396,
                &[(1, 1)],
            )],
        );
        store.put_torrent(FOURTH.into(), single).await.unwrap();
        listed(
            &store,
            vec![entry(
                &member.id,
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        started(&store, &member.id, the_episode(1396, 1, 1), 60, PLAYED_AT).await;
        let episode_plan = || async {
            members_plan(
                &app,
                &mine(series(1396), Some((1, 1))),
                Some(&Target::Nothing),
            )
            .await
        };
        assert_eq!(
            episode_plan().await,
            Err(Refused::NoSuchCopy),
            "the tree serves the episode from no copy"
        );
        serving(&app, &[THIRD, FOURTH]).await;
        let plan = episode_plan().await.unwrap();
        let copy = the_copy(&plan);
        let moved: Vec<&str> = copy.corrections.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            (copy.hash.as_str(), moved),
            (THIRD, vec!["BB.S01/Breaking.Bad.S01E01.mkv"])
        );
    }

    /// The names of the folders the served tree holds under `section`, in the tree's order.
    async fn folders_in(app: &AppState, section: &str) -> Vec<String> {
        let vfs = app.vfs.read().await;
        let VfsNode::Directory { children } = &vfs.root else {
            panic!("the root is a folder");
        };
        match children.get(section) {
            Some(VfsNode::Directory { children }) => children.keys().cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// Ruling 19: the tree is read only in the title's own folder, so a tree built before a
    /// correction moved another copy's file onto the title does not offer that copy, though its
    /// record now places the file on the title and its folder comes first.
    #[tokio::test]
    async fn a_tree_older_than_a_correction_offers_no_file_moved_onto_the_title() {
        let store = store_with(only_skyfall()).await;
        let inception_copy = added_directly(
            vec![inception()],
            vec![film_file("Inception.2010.mkv", 8 * GB, 27205)],
        );
        store
            .put_torrent(OTHER_HASH.into(), inception_copy)
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        serving(&app, &[HASH, OTHER_HASH]).await;
        assert_eq!(
            folders_in(&app, "Movies").await,
            ["Inception [tmdbid-27205]", "Skyfall [tmdbid-37724]"]
        );

        // The other copy's file is corrected from Inception to Skyfall; no scan has run since.
        let corrected = added_directly(
            vec![skyfall()],
            vec![film_file("Inception.2010.mkv", 8 * GB, 37724)],
        );
        store
            .put_torrent(OTHER_HASH.into(), corrected)
            .await
            .unwrap();

        let plan = members_plan(&app, &mine(movie(37724), None), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(the_copy(&plan).hash, HASH);
    }

    /// Ruling 19: the title's own folder is the one named for its TMDB id, with or without the
    /// ` (n)` suffix the tree gives a name another folder took first.
    #[test]
    fn a_titles_folder_is_named_for_its_id() {
        for (name, is) in [
            ("Skyfall [tmdbid-37724]", true),
            ("Skyfall [tmdbid-37724] (1)", true),
            ("Skyfall [tmdbid-37724] (12)", true),
            ("Skyfall [tmdbid-137724]", false),
            ("Skyfall [tmdbid-3772]", false),
            ("Skyfall [tmdbid-37724] ()", false),
            ("Skyfall [tmdbid-37724] (x)", false),
            ("Skyfall", false),
            ("Skyfall (1)", false),
        ] {
            assert_eq!(is_title_folder(name, 37724), is, "{name}");
        }
    }

    /// Put a folder `name` under `Movies` in the served tree, serving `path` of `hash`'s listing.
    async fn put_film_folder(app: &AppState, name: &str, hash: &str, path: &str, bytes: u64) {
        let mut vfs = app.vfs.write().await;
        let VfsNode::Directory { children } = &mut vfs.root else {
            panic!("the root is a folder");
        };
        let Some(VfsNode::Directory { children: movies }) = children.get_mut("Movies") else {
            panic!("the tree has a Movies folder");
        };
        let file = VfsNode::MediaFile {
            file_size: bytes,
            locator: crate::provider::FileLocator {
                hash: hash.into(),
                torrent_id: hash.into(),
                file_id: 0,
                file_path: path.into(),
                link: None,
            },
        };
        let folder = VfsNode::Directory {
            children: [(path.to_string(), file)].into_iter().collect(),
        };
        movies.insert(name.into(), folder);
    }

    /// Ruling 19: a film the tree serves from two copies is `NoSuchCopy` for a user's own
    /// correction, since DMM cannot tell which they watched. The builder serves a film from one
    /// torrent in its folder, so the second copy's folder is written by hand: the title's own
    /// folder under a ` (1)` suffix, as the tree names it when another group took its name.
    #[tokio::test]
    async fn a_film_the_tree_serves_from_two_copies_is_no_such_copy() {
        let store = store_with(only_skyfall()).await;
        let smaller = added_directly(
            vec![skyfall()],
            vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
        );
        store.put_torrent(OTHER_HASH.into(), smaller).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        let film_plan =
            || async { members_plan(&app, &mine(movie(37724), None), Some(&to_spectre())).await };

        serving(&app, &[HASH]).await;
        put_film_folder(
            &app,
            "Skyfall [tmdbid-37724] (1)",
            OTHER_HASH,
            "Skyfall.720p.mkv",
            4 * GB,
        )
        .await;
        assert_eq!(film_plan().await, Err(Refused::NoSuchCopy));

        // The suffixed folder alone serves it: it is the title's folder.
        serving(&app, &[]).await;
        put_film_folder(
            &app,
            "Skyfall [tmdbid-37724] (1)",
            OTHER_HASH,
            "Skyfall.720p.mkv",
            4 * GB,
        )
        .await;
        assert_eq!(the_copy(&film_plan().await.unwrap()).hash, OTHER_HASH);
    }

    /// Ruling 19: an episode the tree serves from two copies under two original names is
    /// `NoSuchCopy` corrected alone, and a whole show's correction takes both copies.
    #[tokio::test]
    async fn an_episode_served_from_two_copies_is_refused_alone_and_taken_twice_in_the_show() {
        let store = store_with(breaking_bad_pair()).await;
        let repack = added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S01E01.REPACK.mkv",
                3 * GB,
                1396,
                &[(1, 1)],
            )],
        );
        store.put_torrent(OTHER_HASH.into(), repack).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(
                &member.id,
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        started(&store, &member.id, the_episode(1396, 1, 1), 60, PLAYED_AT).await;
        serving(&app, &[HASH, OTHER_HASH]).await;

        assert_eq!(
            members_plan(
                &app,
                &mine(series(1396), Some((1, 1))),
                Some(&Target::Nothing)
            )
            .await,
            Err(Refused::NoSuchCopy)
        );
        let plan = members_plan(&app, &mine(series(1396), None), Some(&Target::Show(1399)))
            .await
            .unwrap();
        let mut copies: Vec<&str> = plan.copies.iter().map(|c| c.hash.as_str()).collect();
        copies.sort_unstable();
        assert_eq!(copies, [OTHER_HASH, HASH]);
    }

    /// A whole show's correction takes the copies that serve its started episodes and leaves out
    /// a started episode the tree serves from no copy: here one whose release is not in the account.
    #[tokio::test]
    async fn a_whole_show_leaves_out_a_started_episode_the_tree_does_not_serve() {
        let store = store_with(breaking_bad_pair()).await;
        let season_two = added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S02E01.mkv",
                2 * GB,
                1396,
                &[(2, 1)],
            )],
        );
        store
            .put_torrent(OTHER_HASH.into(), season_two)
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(
                &member.id,
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        started(&store, &member.id, the_episode(1396, 1, 1), 60, PLAYED_AT).await;
        started(&store, &member.id, the_episode(1396, 2, 1), 60, PLAYED_AT).await;
        serving(&app, &[HASH]).await;

        let plan = members_plan(&app, &mine(series(1396), None), Some(&Target::Show(1399)))
            .await
            .unwrap();
        let copies: Vec<&str> = plan.copies.iter().map(|c| c.hash.as_str()).collect();
        assert_eq!(copies, [HASH]);
        assert_eq!(
            members_plan(
                &app,
                &mine(series(1396), Some((2, 1))),
                Some(&Target::Nothing)
            )
            .await,
            Err(Refused::NoSuchCopy)
        );
    }

    /// A copy the tree serves the item from whose record's files are unread, as when the record
    /// was written after the tree was built, is taken, so the plan refuses it as unread.
    #[tokio::test]
    async fn a_served_copy_whose_files_are_unread_is_refused_as_unread() {
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        serving(&app, &[HASH]).await;
        store
            .put_torrent(
                HASH.into(),
                TorrentRecord {
                    files: Files::Unread {
                        episodes: vec![],
                        quality: None,
                    },
                    ..only_skyfall()
                },
            )
            .await
            .unwrap();

        assert_eq!(
            members_plan(&app, &mine(movie(37724), None), Some(&to_spectre())).await,
            Err(Refused::NotReadYet)
        );
    }

    /// Breaking Bad's show listed by the member, who started S01E01.
    async fn started_breaking_bad(store: &Store, member: &UserRecord) {
        listed(
            store,
            vec![entry(
                &member.id,
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        started(store, &member.id, the_episode(1396, 1, 1), 60, PLAYED_AT).await;
    }

    /// Ruling 19: an episode the tree serves from two files of one copy is `NoSuchCopy` corrected
    /// alone, since DMM cannot tell which file the member watched; the whole show takes the copy.
    #[tokio::test]
    async fn an_episode_served_from_two_files_of_one_copy_is_refused_alone() {
        let pack = added_directly(
            vec![breaking_bad()],
            vec![
                episode_file("Breaking.Bad.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
                episode_file("Breaking.Bad.S01E01.REPACK.mkv", 2 * GB, 1396, &[(1, 1)]),
                episode_file("Breaking.Bad.S01E02.mkv", 2 * GB, 1396, &[(1, 2)]),
            ],
        );
        let store = store_with(pack).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        started_breaking_bad(&store, &member).await;
        serving(&app, &[HASH]).await;

        assert_eq!(
            members_plan(
                &app,
                &mine(series(1396), Some((1, 1))),
                Some(&Target::Nothing)
            )
            .await,
            Err(Refused::NoSuchCopy)
        );
        let plan = members_plan(&app, &mine(series(1396), None), Some(&Target::Show(1399)))
            .await
            .unwrap();
        let copies: Vec<&str> = plan.copies.iter().map(|c| c.hash.as_str()).collect();
        assert_eq!(copies, [HASH]);
    }

    /// Ruling 19 and rule 30: a copy the tree shows an episode from whose record's files are
    /// unread serves it beside a read copy, so the episode corrected alone is `NoSuchCopy`, and the
    /// whole show takes the unread copy and is refused as unread.
    #[tokio::test]
    async fn a_shown_copy_whose_files_are_unread_serves_beside_a_read_one() {
        let store = store_with(breaking_bad_pair()).await;
        let repack = added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S01E01.REPACK.mkv",
                3 * GB,
                1396,
                &[(1, 1)],
            )],
        );
        store
            .put_torrent(OTHER_HASH.into(), repack.clone())
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        started_breaking_bad(&store, &member).await;
        serving(&app, &[HASH, OTHER_HASH]).await;
        store
            .put_torrent(
                OTHER_HASH.into(),
                TorrentRecord {
                    files: Files::Unread {
                        episodes: vec![(1, 1)],
                        quality: None,
                    },
                    ..repack
                },
            )
            .await
            .unwrap();

        assert_eq!(
            members_plan(
                &app,
                &mine(series(1396), Some((1, 1))),
                Some(&Target::Nothing)
            )
            .await,
            Err(Refused::NoSuchCopy)
        );
        assert_eq!(
            members_plan(&app, &mine(series(1396), None), Some(&Target::Show(1399))).await,
            Err(Refused::NotReadYet)
        );
    }

    /// Rule 30: a show corrected as a whole takes each copy that serves an episode the member
    /// started, with every file of it shown as the show, and leaves a copy of a season they have
    /// seen nothing of alone.
    #[tokio::test]
    async fn a_whole_shows_correction_takes_each_copy_that_serves_a_started_episode() {
        const SPECIALS: &str = "5555555566666666777777778888888899999999";
        let season_one = added_directly(
            vec![breaking_bad()],
            vec![
                episode_file("Breaking.Bad.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
                episode_file("Breaking.Bad.S01E02.mkv", 2 * GB, 1396, &[(1, 2)]),
                beside(
                    "Breaking.Bad.Unaired.Pilot.mkv",
                    GB,
                    MediaKind::Series,
                    1396,
                ),
            ],
        );
        let store = store_with(season_one).await;
        let season_two = added_directly(
            vec![breaking_bad()],
            vec![episode_file(
                "Breaking.Bad.S02E01.mkv",
                2 * GB,
                1396,
                &[(2, 1)],
            )],
        );
        store
            .put_torrent(OTHER_HASH.into(), season_two)
            .await
            .unwrap();
        let specials = added_directly(
            vec![breaking_bad()],
            vec![episode_file("Breaking.Bad.S00E01.mkv", GB, 1396, &[(0, 1)])],
        );
        let before_specials = specials.clone();
        store.put_torrent(SPECIALS.into(), specials).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(
                &member.id,
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                1,
            )],
        )
        .await;
        started(&store, &member.id, the_episode(1396, 1, 1), 60, PLAYED_AT).await;
        watched(&store, &member.id, the_episode(1396, 2, 1), Some(PLAYED_AT)).await;
        serving(&app, &[HASH, OTHER_HASH, SPECIALS]).await;

        let plan = members_plan(&app, &mine(series(1396), None), Some(&Target::Show(1399)))
            .await
            .unwrap();

        let mut copies: Vec<&str> = plan.copies.iter().map(|c| c.hash.as_str()).collect();
        copies.sort_unstable();
        assert_eq!(copies, [OTHER_HASH, HASH]);
        for copy in &plan.copies {
            for (path, placement) in placements(&copy.after) {
                assert_eq!(placed_title(&placement), Some(series(1399)), "{path}");
            }
            assert!(copy.corrections.iter().all(|c| c.scope == Scope::Title));
        }
        assert_eq!(plan.from, [breaking_bad()]);
        assert_eq!(plan.to, Some(from_tmdb(MediaKind::Series, 1399)));

        let drawn = plan.fingerprint();
        apply(
            &app,
            &member,
            &mine(series(1396), None),
            Some(&Target::Show(1399)),
            &drawn,
            NOW,
            WAIT,
        )
        .await
        .unwrap();
        assert_eq!(
            store.get_torrent(SPECIALS.into()).await,
            Some(before_specials)
        );
        assert!(store
            .corrections_of(SPECIALS.into())
            .await
            .unwrap()
            .is_empty());
        for hash in [HASH, OTHER_HASH] {
            let stored = store.get_torrent(hash.into()).await.unwrap();
            let planned = plan.copies.iter().find(|c| c.hash == hash).unwrap();
            assert_eq!(stored, planned.after);
        }
    }

    /// Rule 30: a member's correction has the effect an admin's has on the same files, the one who
    /// made it apart: the same copies, placements, rows, slots, plays and lists.
    #[tokio::test]
    async fn a_members_correction_has_the_effect_of_an_admins() {
        let store = store_with(skyfall_copy()).await;
        store
            .put_selection(
                crate::store::movie_slot(37724),
                SelectionEntry {
                    hash: HASH.into(),
                    file_path: SKYFALL_FILE.into(),
                },
            )
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        serving(&app, &[HASH]).await;

        let admins = planned(
            &app,
            &Subject::Title {
                hash: HASH.into(),
                title: movie(37724),
            },
            Some(&to_spectre()),
        )
        .await
        .unwrap();
        let members = members_plan(&app, &mine(movie(37724), None), Some(&to_spectre()))
            .await
            .unwrap();

        let as_made_by = |plan: &Plan, user: &UserRecord| {
            let mut plan = plan.clone();
            for copy in &mut plan.copies {
                for c in &mut copy.corrections {
                    (c.by, c.by_name) = (user.id.clone(), user.name.clone());
                }
            }
            plan
        };
        assert!(!members.plays.is_empty() && !members.copies[0].slots.is_empty());
        assert_eq!(members, as_made_by(&admins, &member));
    }

    /// Rule 29 at the write: a title that left the member's list while their correction waited for
    /// the user changes' lock is `NotAllowed`, and nothing is written, though another user's entry
    /// keeps everything else the correction plans as it was.
    #[tokio::test]
    async fn a_title_that_left_the_list_before_the_write_is_not_corrected() {
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let member = member();
        listed(
            &store,
            vec![
                entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1),
                entry("u2", SKYFALL_KEY, EntryOrigin::Ui, 1),
            ],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        serving(&app, &[HASH]).await;
        let subject = mine(movie(37724), None);
        let drawn = members_plan(&app, &subject, Some(&to_spectre()))
            .await
            .unwrap()
            .fingerprint();
        let plan_drawn = Arc::new(tokio::sync::Notify::new());

        let guard = crate::users::user_changes_guard().await;
        let correction = {
            let (app, member, subject) = (app.clone(), member.clone(), subject.clone());
            let waits = Waits {
                tmdb: WAIT,
                jellyfin: Duration::from_secs(1),
                plan_drawn: Some(plan_drawn.clone()),
            };
            tokio::spawn(async move {
                apply_within(
                    &app,
                    &member,
                    &subject,
                    Some(&to_spectre()),
                    &drawn,
                    NOW,
                    waits,
                )
                .await
            })
        };
        // The correction's own plan is drawn; the write waits for the lock the list page takes.
        plan_drawn.notified().await;
        let removed = ListChange::Remove {
            user_id: member.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: 37724,
            reason: LeftReason::Removed,
        };
        store.apply_list_changes(vec![removed], NOW).await.unwrap();
        drop(guard);

        assert_eq!(correction.await.unwrap(), Err(Refused::NotAllowed));
        assert_eq!(store.get_torrent(HASH.into()).await, Some(only_skyfall()));
        assert!(store.corrections_of(HASH.into()).await.unwrap().is_empty());
        assert!(watch_of(&store, &member.id, the_film(37724))
            .await
            .is_some());
    }

    /// `may_correct` reads the lists and the plays whole: one that cannot be read is an error, not
    /// an answer that the title may not be corrected. The list is read first, so a title not on it
    /// is not offered whatever its watch state holds.
    #[tokio::test]
    async fn may_correct_fails_when_the_lists_or_the_plays_cannot_be_read() {
        let store = store_with(skyfall_copy()).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        store.put_raw_watch_row(&member.id, MediaType::Movie, 37724, b"not a play");
        assert!(may_correct(&store, &member, movie(37724)).await.is_err());
        // A title not on the list is not offered, whatever its watch state holds.
        store.put_raw_watch_row(&member.id, MediaType::Movie, 27205, b"not a play");
        assert_eq!(
            may_correct(&store, &member, movie(27205)).await.unwrap(),
            Vec::<(u32, u32)>::new()
        );

        let store = store_with(skyfall_copy()).await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        store.put_undecodable_list_row(crate::store::ListTable::Entries);
        assert!(may_correct(&store, &member, movie(37724)).await.is_err());
    }

    /// A record that cannot be read is `Unreadable`, not a copy that is not there.
    #[tokio::test]
    async fn a_copy_whose_record_cannot_be_read_is_unreadable() {
        let store = Store::in_memory();
        store.put_raw_row("torrents", HASH, b"not a record");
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
    }

    /// Ruling 9: a member's own correction of a title the library serves from no copy, while a
    /// release that holds it has a corrections row that does not decode, is `Unreadable` and not
    /// `NoSuchCopy`, since an admin cannot correct that release either.
    #[tokio::test]
    async fn a_members_title_held_by_a_release_whose_corrections_cannot_be_read_is_unreadable() {
        let store = store_with(skyfall_copy()).await;
        store.put_raw_row("corrections", HASH, b"not a correction");
        let (app, _tmdb) = app_over(&store, &[]).await;
        serving(&app, &[]).await;
        let member = member();
        listed(
            &store,
            vec![entry(&member.id, SKYFALL_KEY, EntryOrigin::Ui, 1)],
        )
        .await;
        started(&store, &member.id, the_film(37724), 600, PLAYED_AT).await;
        assert_eq!(
            members_plan(&app, &mine(movie(37724), None), Some(&Target::Film(206647))).await,
            Err(Refused::Unreadable)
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

    /// Ruling 21: a change that shows every file as it is shown now is nothing to change, though
    /// its row would say it: a file set to the film it is shown as, and a whole title set to
    /// itself. The admin's page and a member's give the same answer.
    #[tokio::test]
    async fn a_change_to_what_the_files_are_shown_as_is_nothing_to_change() {
        let store = store_with(skyfall_copy()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        assert_eq!(
            planned(
                &app,
                &file_subject(SKYFALL_FILE),
                Some(&Target::Film(37724))
            )
            .await,
            Err(Refused::NothingToChange)
        );
        let whole = Subject::Title {
            hash: HASH.into(),
            title: TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: 37724,
            },
        };
        assert_eq!(
            planned(&app, &whole, Some(&Target::Film(37724))).await,
            Err(Refused::NothingToChange)
        );
        // A change that moves a file is still planned.
        assert!(planned(&app, &whole, Some(&Target::Film(206647)))
            .await
            .is_ok());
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
        let expected: Vec<Placement> = show_placements(&listing, &videos, 1399, None, None)
            .into_iter()
            .map(|(placement, _)| placement)
            .collect();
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

    /// Rule 8 of the episode numbering design: a show corrected as a whole to a show with a
    /// translation has its files' names read in that translation, as the scan places them, and each
    /// correction keeps how its file's name was read.
    #[tokio::test]
    async fn a_show_becomes_a_show_with_a_translation_read_in_it() {
        use crate::numbering::FileNumbering;
        const PART_5: &str = "Show.S05E09.mkv";
        const CUT: &str = "Show.S01E05.mkv";
        let files = vec![
            episode_file(PART_5, 2 * GB, 1396, &[(5, 9)]),
            episode_file(CUT, 2 * GB, 1396, &[(1, 5)]),
        ];
        let store = store_with(added_directly(vec![breaking_bad()], files)).await;
        let row = crate::numbering::fixtures::row_in_force(
            "tt0001399",
            crate::numbering::fixtures::money_heist(),
        );
        store.put_numbering(1399, row).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: series(1396),
        };
        let plan = planned(&app, &subject, Some(&Target::Show(1399)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        let Files::Read(after) = &copy.after.files else {
            panic!("the copy's files are read");
        };
        let read: Vec<(&str, &Placement, FileNumbering)> = after
            .iter()
            .map(|f| (f.path.as_str(), &f.placement, f.numbering))
            .collect();
        let beside_heist = beside(CUT, 2 * GB, MediaKind::Series, 1399).placement;
        assert_eq!(
            read,
            [
                (
                    PART_5,
                    &on_episodes(1399, &[(3, 9)]),
                    FileNumbering::Translated
                ),
                (CUT, &beside_heist, FileNumbering::NotInTmdb),
            ]
        );
        let kept: Vec<(&str, FileNumbering)> = copy
            .corrections
            .iter()
            .map(|c| (c.path.as_str(), c.numbering))
            .collect();
        assert_eq!(
            kept,
            [
                (PART_5, FileNumbering::Translated),
                (CUT, FileNumbering::NotInTmdb)
            ]
        );
    }

    /// Rule 8 of the episode numbering design: one file corrected to a show with a translation is
    /// read in it, as the scan would place it.
    #[tokio::test]
    async fn a_file_becomes_a_file_of_a_show_with_a_translation_read_in_it() {
        use crate::numbering::FileNumbering;
        const PART_5: &str = "Show.S05E09.mkv";
        let files = vec![episode_file(PART_5, 2 * GB, 1396, &[(5, 9)])];
        let store = store_with(added_directly(vec![breaking_bad()], files)).await;
        let row = crate::numbering::fixtures::row_in_force(
            "tt0001399",
            crate::numbering::fixtures::money_heist(),
        );
        store.put_numbering(1399, row).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(PART_5), Some(&Target::Show(1399)))
            .await
            .unwrap();
        let copy = the_copy(&plan);
        let Files::Read(after) = &copy.after.files else {
            panic!("the copy's files are read");
        };
        assert_eq!(after[0].placement, on_episodes(1399, &[(3, 9)]));
        assert_eq!(after[0].numbering, FileNumbering::Translated);
        assert_eq!(copy.corrections[0].numbering, FileNumbering::Translated);
    }

    /// Decision 5 of the episode numbering work: an undo that puts files back on a show with a
    /// translation reads them again in it, though the correction was made before the translation,
    /// when their names were read as TMDB's.
    #[tokio::test]
    async fn an_undo_reads_the_files_put_back_on_a_show_in_its_translation() {
        use crate::numbering::FileNumbering;
        const PART_5: &str = "Show.S05E09.mkv";
        const CUT: &str = "Show.S01E05.mkv";
        let files = vec![
            episode_file(PART_5, 2 * GB, 1399, &[(5, 9)]),
            episode_file(CUT, 2 * GB, 1399, &[(1, 5)]),
        ];
        let store = store_with(added_directly(
            vec![from_tmdb(MediaKind::Series, 1399)],
            files,
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: series(1399),
        };
        corrected(&app, &subject, Some(&Target::Show(1396))).await;
        let row = crate::numbering::fixtures::row_in_force(
            "tt0001399",
            crate::numbering::fixtures::money_heist(),
        );
        store.put_numbering(1399, row).await.unwrap();
        let plan = corrected_at(&app, &undo(PART_5), None, NOW + 60).await;
        let Files::Read(after) = &the_copy(&plan).after.files else {
            panic!("the copy's files are read");
        };
        let read: Vec<(&str, &Placement, FileNumbering)> = after
            .iter()
            .map(|f| (f.path.as_str(), &f.placement, f.numbering))
            .collect();
        assert_eq!(
            read,
            [
                (
                    PART_5,
                    &on_episodes(1399, &[(3, 9)]),
                    FileNumbering::Translated
                ),
                (CUT, &beside_title(series(1399)), FileNumbering::NotInTmdb),
            ]
        );
    }

    /// An undo that puts files back on a show numbered alike reads them again as named, though
    /// the correction was made while a translation was in force and kept their places by it.
    #[tokio::test]
    async fn an_undo_reads_the_files_put_back_on_a_show_numbered_alike_since_as_named() {
        use crate::numbering::{FileNumbering, NumberingRow};
        const PART_5: &str = "Show.S05E09.mkv";
        const CUT: &str = "Show.S01E05.mkv";
        let files = vec![
            FileRecord {
                numbering: FileNumbering::Translated,
                ..episode_file(PART_5, 2 * GB, 1399, &[(3, 9)])
            },
            FileRecord {
                numbering: FileNumbering::NotInTmdb,
                ..beside(CUT, 2 * GB, MediaKind::Series, 1399)
            },
        ];
        let store = store_with(added_directly(
            vec![from_tmdb(MediaKind::Series, 1399)],
            files,
        ))
        .await;
        let row = crate::numbering::fixtures::row_in_force(
            "tt0001399",
            crate::numbering::fixtures::money_heist(),
        );
        store.put_numbering(1399, row).await.unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = Subject::Title {
            hash: HASH.into(),
            title: series(1399),
        };
        corrected(&app, &subject, Some(&Target::Show(1396))).await;
        let alike = NumberingRow {
            imdb_id: "tt0001399".into(),
            fetched_at: 2,
            read: None,
            in_force: None,
            problem: None,
        };
        store.put_numbering(1399, alike).await.unwrap();
        let plan = corrected_at(&app, &undo(PART_5), None, NOW + 60).await;
        let Files::Read(after) = &the_copy(&plan).after.files else {
            panic!("the copy's files are read");
        };
        let read: Vec<(&str, &Placement, FileNumbering)> = after
            .iter()
            .map(|f| (f.path.as_str(), &f.placement, f.numbering))
            .collect();
        assert_eq!(
            read,
            [
                (
                    PART_5,
                    &on_episodes(1399, &[(5, 9)]),
                    FileNumbering::AsNamed
                ),
                (CUT, &on_episodes(1399, &[(1, 5)]), FileNumbering::AsNamed),
            ]
        );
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
        assert!(crate::keeping::is_unsplit_set(&set().await, &[]));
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
        assert!(!crate::keeping::is_unsplit_set(&set().await, &[]));
    }

    // ── what follows for the plays, the lists and Jellyfin ──────────────────

    use crate::jellyfin_sync::tests::client as jellyfin_client_for;
    use crate::watch_state::WatchUpdate;
    use crate::watchlist::{LeftRecord, ListEntry};

    /// When the plays below were played: after the release's records were first written.
    const PLAYED_AT: u64 = NOW - 3_600;
    /// The Jellyfin server the settings record names, and the ids of two Jellyfin accounts and of
    /// the items of Skyfall and Spectre.
    const SERVER: &str = "aaaa0000aaaa0000aaaa0000aaaa0000";
    const JF_ONE: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
    const JF_TWO: &str = "b2b2c3d4e5f60718293a4b5c6d7e8f90";
    const SKYFALL_ITEM: &str = "c3b2c3d4e5f60718293a4b5c6d7e8f90";
    const SPECTRE_ITEM: &str = "d4b2c3d4e5f60718293a4b5c6d7e8f90";
    const OTHER_SKYFALL_ITEM: &str = "e5b2c3d4e5f60718293a4b5c6d7e8f90";

    type Item = (MediaType, u64, (u32, u32));

    fn the_film(tmdb_id: u64) -> Item {
        (MediaType::Movie, tmdb_id, (0, 0))
    }

    fn the_episode(tmdb_id: u64, season: u32, episode: u32) -> Item {
        (MediaType::Show, tmdb_id, (season, episode))
    }

    /// The only copy of Skyfall, added directly: one file, the film.
    fn only_skyfall() -> TorrentRecord {
        added_directly(
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        )
    }

    /// Breaking Bad's first two episodes, added directly, a file each.
    fn breaking_bad_pair() -> TorrentRecord {
        added_directly(
            vec![breaking_bad()],
            vec![
                episode_file("Breaking.Bad.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
                episode_file("Breaking.Bad.S01E02.mkv", 2 * GB, 1396, &[(1, 2)]),
            ],
        )
    }

    fn to_spectre() -> Target {
        Target::Film(206647)
    }

    fn to_episode(show: u64, season: u32, episode: u32) -> Target {
        Target::Episodes {
            show,
            season,
            first: episode,
            last: episode,
        }
    }

    /// `user`'s play of `item`: played to the end or not, at a position, last played at `at`.
    fn play_of(item: Item, played: bool, position_secs: u64, at: Option<u64>) -> WatchUpdate {
        let (media_type, tmdb_id, (season, episode)) = item;
        WatchUpdate {
            media_type,
            tmdb_id,
            item: ItemWatch {
                season,
                episode,
                played,
                position_secs,
                last_played_at: at,
            },
        }
    }

    /// Store that `user` watched `item` to the end at `at`.
    async fn watched(store: &Store, user: &str, item: Item, at: Option<u64>) {
        store
            .merge_watch(user.into(), vec![play_of(item, true, 0, at)])
            .await
            .unwrap();
    }

    /// Store that `user` is `position_secs` into `item`, last played at `at`.
    async fn started(store: &Store, user: &str, item: Item, position_secs: u64, at: u64) {
        store
            .merge_watch(
                user.into(),
                vec![play_of(item, false, position_secs, Some(at))],
            )
            .await
            .unwrap();
    }

    async fn watch_of(store: &Store, user: &str, item: Item) -> Option<ItemWatch> {
        let (media_type, tmdb_id, (season, episode)) = item;
        store
            .get_watch(user.into(), media_type, tmdb_id)
            .await
            .and_then(|w| w.item(season, episode).cloned())
    }

    async fn row_of(store: &Store, user: &str, item: Item) -> Option<TitleWatch> {
        store.get_watch(user.into(), item.0, item.1).await
    }

    /// The play move of `user`'s `from` to `to` at `NOW`.
    fn moved(user: &str, from: Item, to: Item, server: Option<&str>) -> PlayMove {
        PlayMove {
            user_id: user.into(),
            from,
            to,
            at: NOW,
            server: server.map(str::to_string),
            linked: server.is_some(),
        }
    }

    fn entry(user: &str, title: (MediaType, u64), origin: EntryOrigin, at: u64) -> ListEntry {
        ListEntry {
            user_id: user.into(),
            media_type: title.0,
            tmdb_id: title.1,
            added_at: at,
            origin,
            keep_forever: false,
            counts_from: None,
        }
    }

    /// Put `entries` on their users' lists.
    async fn listed(store: &Store, entries: Vec<ListEntry>) {
        let adds = entries.into_iter().map(ListChange::Add).collect();
        store.apply_list_changes(adds, NOW - 7_200).await.unwrap();
    }

    /// The drop of `user`'s entry for `title`, added at `at`.
    fn dropped(user: &str, title: (MediaType, u64), at: u64) -> ListChange {
        ListChange::Drop {
            user_id: user.into(),
            media_type: title.0,
            tmdb_id: title.1,
            added_at: at,
            counts_from: None,
        }
    }

    fn started_watching(user: &str, title: (MediaType, u64)) -> ListChange {
        ListChange::Add(entry(user, title, EntryOrigin::StartedWatching, NOW))
    }

    const SKYFALL_KEY: (MediaType, u64) = (MediaType::Movie, 37724);
    const SPECTRE_KEY: (MediaType, u64) = (MediaType::Movie, 206647);

    /// A user `id` with `role`, linked to the Jellyfin account `linked` when given.
    async fn a_user(store: &Store, id: &str, role: Role, linked: Option<&str>) -> UserRecord {
        let user = UserRecord {
            jellyfin_user_id: linked.map(str::to_string),
            ..person(id, id, role)
        };
        store.put_user(user.clone()).await.unwrap();
        user
    }

    /// Name [`SERVER`] in the settings record as the Jellyfin server.
    async fn with_server(store: &Store) {
        let mut record = crate::settings::load(store)
            .await
            .unwrap()
            .unwrap_or_default();
        record.identity.jellyfin_server = Some(SERVER.into());
        crate::settings::save(store, &record).await.unwrap();
    }

    /// Rule 25: a play of the only copy of film A moves to film B with its played mark, position
    /// and time, and A keeps a cut-off at the correction's time (rule 26).
    #[tokio::test]
    async fn a_play_of_the_only_copy_moves() {
        let store = store_with(only_skyfall()).await;
        started(&store, "u1", the_film(37724), 1_200, PLAYED_AT).await;
        let (app, _tmdb) = app_over(&store, &[]).await;

        let plan = corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;

        assert_eq!(
            plan.plays,
            [moved("u1", the_film(37724), the_film(206647), None)]
        );
        assert_eq!(
            watch_of(&store, "u1", the_film(206647)).await,
            Some(ItemWatch {
                season: 0,
                episode: 0,
                played: false,
                position_secs: 1_200,
                last_played_at: Some(PLAYED_AT),
            })
        );
        let old = row_of(&store, "u1", the_film(37724)).await.unwrap();
        assert!(old.items.is_empty());
        assert_eq!(old.moved_away_at(0, 0), Some(NOW));
    }

    /// Rule 25 and decision 12: a play stays when another copy, whatever its status, held the film.
    #[tokio::test]
    async fn a_play_stays_when_another_copy_held_the_film() {
        let store = store_with(only_skyfall()).await;
        store
            .put_torrent(
                OTHER_HASH.into(),
                TorrentRecord {
                    status: OwnedStatus::Pending,
                    ..fetched(
                        &skyfall(),
                        vec![skyfall()],
                        vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
                    )
                },
            )
            .await
            .unwrap();
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(plan.plays.is_empty(), "{:?}", plan.plays);
    }

    /// Rule 25: a play older than the release's stay in the library stays; the stay counts from
    /// when the record was first written (`in_library_since`), not from its last writing.
    #[tokio::test]
    async fn a_play_older_than_the_releases_stay_stays() {
        let store = store_with(TorrentRecord {
            added_at: NOW - 100,
            first_written: Some(NOW - 10_000),
            ..only_skyfall()
        })
        .await;
        watched(&store, "u1", the_film(37724), Some(NOW - 20_000)).await;
        watched(&store, "u2", the_film(37724), Some(NOW - 5_000)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(
            plan.plays,
            [moved("u2", the_film(37724), the_film(206647), None)]
        );
    }

    /// Rule 25: a play with no date stays.
    #[tokio::test]
    async fn a_play_with_no_date_stays() {
        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), None).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(plan.plays.is_empty(), "{:?}", plan.plays);
    }

    /// Rule 25: a play stays when the user has a later play of B's item, and moves over an earlier
    /// one.
    #[tokio::test]
    async fn a_play_stays_when_the_user_has_a_later_play_of_b() {
        let store = store_with(only_skyfall()).await;
        for user in ["u1", "u2"] {
            watched(&store, user, the_film(37724), Some(PLAYED_AT)).await;
        }
        started(&store, "u1", the_film(206647), 60, PLAYED_AT + 60).await;
        started(&store, "u2", the_film(206647), 60, PLAYED_AT - 60).await;
        let (app, _tmdb) = app_over(&store, &[]).await;

        let plan = corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;

        assert_eq!(
            plan.plays,
            [moved("u2", the_film(37724), the_film(206647), None)]
        );
        let later = watch_of(&store, "u1", the_film(206647)).await.unwrap();
        assert_eq!(later.last_played_at, Some(PLAYED_AT + 60));
        assert!(watch_of(&store, "u1", the_film(37724)).await.is_some());
        let moved_over = watch_of(&store, "u2", the_film(206647)).await.unwrap();
        assert_eq!(
            (moved_over.played, moved_over.last_played_at),
            (true, Some(PLAYED_AT))
        );
    }

    /// Rule 25: each episode's play moves to the same season and episode of the show B.
    #[tokio::test]
    async fn a_show_corrected_as_a_whole_moves_each_episodes_play_to_the_same_episode() {
        let store = store_with(breaking_bad_pair()).await;
        watched(&store, "u1", the_episode(1396, 1, 1), Some(PLAYED_AT)).await;
        started(&store, "u1", the_episode(1396, 1, 2), 300, PLAYED_AT + 60).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let whole = Subject::Title {
            hash: HASH.into(),
            title: series(1396),
        };
        let plan = planned(&app, &whole, Some(&Target::Show(1399)))
            .await
            .unwrap();
        assert_eq!(
            plan.plays,
            [
                moved("u1", the_episode(1396, 1, 1), the_episode(1399, 1, 1), None),
                moved("u1", the_episode(1396, 1, 2), the_episode(1399, 1, 2), None),
            ]
        );
    }

    /// Rule 25: a correction of one episode's file moves that episode's play only.
    #[tokio::test]
    async fn one_episodes_correction_moves_that_episodes_play_only() {
        let store = store_with(breaking_bad_pair()).await;
        watched(&store, "u1", the_episode(1396, 1, 1), Some(PLAYED_AT)).await;
        watched(&store, "u1", the_episode(1396, 1, 2), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(
            &app,
            &file_subject("Breaking.Bad.S01E02.mkv"),
            Some(&to_episode(1399, 1, 5)),
        )
        .await
        .unwrap();
        assert_eq!(
            plan.plays,
            [moved(
                "u1",
                the_episode(1396, 1, 2),
                the_episode(1399, 1, 5),
                None
            )]
        );
    }

    /// Rules 12 and 25: a film corrected to an episode takes its play to that episode.
    #[tokio::test]
    async fn a_film_corrected_to_an_episode_moves_the_play_to_that_episode() {
        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&to_episode(1399, 1, 1)),
        )
        .await;
        let arrived = watch_of(&store, "u1", the_episode(1399, 1, 1))
            .await
            .unwrap();
        assert_eq!(
            (arrived.played, arrived.last_played_at),
            (true, Some(PLAYED_AT))
        );
        assert_eq!(watch_of(&store, "u1", the_film(37724)).await, None);
    }

    /// Rule 27: a user linked to Jellyfin has the moved play marked to be written to the server the
    /// settings record names; an unlinked user's has no server. `Debug` does not name the server.
    #[tokio::test]
    async fn a_linked_users_moved_play_is_to_be_written() {
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        with_server(&store).await;
        a_user(&store, "u1", Role::User, Some(JF_ONE)).await;
        a_user(&store, "u2", Role::User, None).await;
        for user in ["u1", "u2"] {
            watched(&store, user, the_film(37724), Some(PLAYED_AT)).await;
        }
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(
            plan.plays,
            [
                moved("u1", the_film(37724), the_film(206647), Some(SERVER)),
                moved("u2", the_film(37724), the_film(206647), None),
            ]
        );
        assert!(!format!("{plan:?}").contains(SERVER));
    }

    /// Decision 10: a linked user's moved play is still to be written before the server's id is
    /// recorded, so Jellyfin's first report of B's item, not yet played, does not take it away.
    #[tokio::test]
    async fn a_linked_users_moved_play_stays_before_a_server_is_recorded() {
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        a_user(&store, "u1", Role::User, Some(JF_ONE)).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let plan = corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;
        assert_eq!(
            plan.plays,
            [PlayMove {
                linked: true,
                ..moved("u1", the_film(37724), the_film(206647), None)
            }]
        );
        store
            .merge_reading(
                "u1".into(),
                None,
                vec![play_of(the_film(206647), false, 0, None)],
            )
            .await
            .unwrap();
        let kept = watch_of(&store, "u1", the_film(206647)).await;
        assert_eq!(
            kept.map(|w| (w.played, w.last_played_at)),
            Some((true, Some(PLAYED_AT)))
        );
    }

    /// Two files of a copy corrected as a whole whose plays would land on one episode of B: the
    /// later play moves there, and the other stays where it is. A file named as episode 1 that DMM
    /// had placed on episode 2 goes to B's episode 1 by its name, as the other file does.
    #[tokio::test]
    async fn two_plays_that_would_land_on_one_item_keep_the_later() {
        let store = store_with(added_directly(
            vec![breaking_bad()],
            vec![
                episode_file("Show.S01E01.mkv", 2 * GB, 1396, &[(1, 1)]),
                episode_file("Show.S01E01.Proper.mkv", 2 * GB, 1396, &[(1, 2)]),
            ],
        ))
        .await;
        watched(&store, "u1", the_episode(1396, 1, 1), Some(PLAYED_AT)).await;
        watched(&store, "u1", the_episode(1396, 1, 2), Some(PLAYED_AT + 60)).await;
        watched(&store, "u2", the_episode(1396, 1, 1), Some(PLAYED_AT + 60)).await;
        watched(&store, "u2", the_episode(1396, 1, 2), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let whole = Subject::Title {
            hash: HASH.into(),
            title: series(1396),
        };
        let plan = corrected(&app, &whole, Some(&Target::Show(1399))).await;
        assert_eq!(
            placements(&the_copy(&plan).after)
                .into_iter()
                .map(|(_, p)| p)
                .collect::<Vec<_>>(),
            [on_episodes(1399, &[(1, 1)]), on_episodes(1399, &[(1, 1)])]
        );
        assert_eq!(
            plan.plays,
            [
                moved("u1", the_episode(1396, 1, 2), the_episode(1399, 1, 1), None),
                moved("u2", the_episode(1396, 1, 1), the_episode(1399, 1, 1), None),
            ]
        );
        assert!(watch_of(&store, "u1", the_episode(1396, 1, 1))
            .await
            .is_some());
        assert!(watch_of(&store, "u2", the_episode(1396, 1, 2))
            .await
            .is_some());
    }

    /// Rule 23: an entry its user keeps for ever is theirs, as one a person made is, so it stays
    /// though only this copy made it.
    #[tokio::test]
    async fn an_entry_kept_for_ever_is_not_dropped() {
        for origin in [EntryOrigin::DirectAdd, EntryOrigin::StartedWatching] {
            let store = store_with(only_skyfall()).await;
            watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
            listed(
                &store,
                vec![ListEntry {
                    keep_forever: true,
                    ..entry("u1", SKYFALL_KEY, origin, PLAYED_AT)
                }],
            )
            .await;
            let (app, _tmdb) = app_over(&store, &[]).await;
            let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
                .await
                .unwrap();
            assert!(
                !plan
                    .lists
                    .iter()
                    .any(|c| matches!(c, ListChange::Drop { .. })),
                "{origin:?}: {:?}",
                plan.lists
            );
        }
    }

    /// Rule 23: a `DirectAdd` entry for A is dropped, with no record of its leaving, when no copy
    /// added directly holds A any more, and A starts its removal delay; it stays when another does.
    #[tokio::test]
    async fn a_direct_add_entry_is_dropped_when_no_copy_added_directly_holds_the_title() {
        let store = store_with(only_skyfall()).await;
        listed(
            &store,
            vec![entry(
                "u1",
                SKYFALL_KEY,
                EntryOrigin::DirectAdd,
                NOW - 7_200,
            )],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;
        assert_eq!(plan.lists, [dropped("u1", SKYFALL_KEY, NOW - 7_200)]);
        let lists = store.list_snapshot().await.unwrap();
        assert!(
            lists.entries.is_empty() && lists.left.is_empty(),
            "{lists:?}"
        );
        assert_eq!(lists.leaving, [(MediaType::Movie, 37724, NOW)]);

        let store = store_with(only_skyfall()).await;
        store
            .put_torrent(
                OTHER_HASH.into(),
                added_directly(
                    vec![skyfall()],
                    vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
                ),
            )
            .await
            .unwrap();
        listed(
            &store,
            vec![entry(
                "u1",
                SKYFALL_KEY,
                EntryOrigin::DirectAdd,
                NOW - 7_200,
            )],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(plan.lists.is_empty(), "{:?}", plan.lists);
    }

    /// Rule 23: a `StartedWatching` entry is dropped when every play the user had of the title
    /// moved, and stays when one play stayed.
    #[tokio::test]
    async fn a_started_watching_entry_is_dropped_when_every_play_moved() {
        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        listed(
            &store,
            vec![entry(
                "u1",
                SKYFALL_KEY,
                EntryOrigin::StartedWatching,
                PLAYED_AT,
            )],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(plan.lists.contains(&dropped("u1", SKYFALL_KEY, PLAYED_AT)));

        let store = store_with(breaking_bad_pair()).await;
        const SHOW: (MediaType, u64) = (MediaType::Show, 1396);
        watched(&store, "u1", the_episode(1396, 1, 1), Some(PLAYED_AT)).await;
        watched(&store, "u1", the_episode(1396, 1, 2), Some(PLAYED_AT)).await;
        watched(&store, "u2", the_episode(1396, 1, 2), Some(PLAYED_AT)).await;
        listed(
            &store,
            ["u1", "u2"]
                .into_iter()
                .map(|u| entry(u, SHOW, EntryOrigin::StartedWatching, PLAYED_AT))
                .collect(),
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(
            &app,
            &file_subject("Breaking.Bad.S01E02.mkv"),
            Some(&to_episode(1399, 1, 5)),
        )
        .await
        .unwrap();
        assert!(
            !plan.lists.contains(&dropped("u1", SHOW, PLAYED_AT)),
            "{:?}",
            plan.lists
        );
        assert!(
            plan.lists.contains(&dropped("u2", SHOW, PLAYED_AT)),
            "{:?}",
            plan.lists
        );
    }

    /// Rules 22 and 23: an entry a person made stays, and A is to be fetched again while it is
    /// listed and no copy holds it.
    #[tokio::test]
    async fn an_entry_a_person_made_stays_and_the_title_is_to_be_fetched() {
        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        listed(
            &store,
            vec![
                entry("u1", SKYFALL_KEY, EntryOrigin::Ui, NOW - 7_200),
                entry("u2", SKYFALL_KEY, EntryOrigin::Setup, NOW - 7_200),
            ],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(
            !plan
                .lists
                .iter()
                .any(|c| matches!(c, ListChange::Drop { tmdb_id: 37724, .. })),
            "{:?}",
            plan.lists
        );
        assert_eq!(plan.refetch, [movie(37724)]);

        // Not while another copy holds it, nor when nobody lists it.
        store
            .put_torrent(
                OTHER_HASH.into(),
                fetched(
                    &skyfall(),
                    vec![skyfall()],
                    vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
                ),
            )
            .await
            .unwrap();
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(plan.refetch.is_empty());
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(plan.refetch.is_empty());
    }

    /// Store a `list_left` row of an earlier build, with no entry.
    fn left_by_an_earlier_build(store: &Store, user: &str, title: (MediaType, u64), at: u64) {
        let row = LeftRecord {
            user_id: user.into(),
            media_type: title.0,
            tmdb_id: title.1,
            left_at: at,
            reason: LeftReason::Finished,
            entry: None,
        };
        let key = format!("{user}|m|{}", title.1);
        store.put_raw_row("list_left", &key, &serde_json::to_vec(&row).unwrap());
    }

    /// Rule 23 and decision 11: a title that came off a user's list because they finished it goes
    /// back as its entry was when the play that finished it moved. A row of an earlier build, which
    /// holds no entry, puts back an entry made in the UI, except for the designated user when the
    /// corrected copy was added directly.
    #[tokio::test]
    async fn a_title_that_came_off_as_finished_goes_back_as_it_was() {
        let store = store_with(only_skyfall()).await;
        let was = ListEntry {
            keep_forever: false,
            counts_from: Some(NOW - 9_000),
            ..entry("u1", SKYFALL_KEY, EntryOrigin::Setup, NOW - 10_000)
        };
        listed(&store, vec![was.clone()]).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        store
            .apply_list_changes(
                vec![ListChange::RemoveFinished {
                    user_id: "u1".into(),
                    media_type: MediaType::Movie,
                    tmdb_id: 37724,
                    added_at: was.added_at,
                    counts_from: was.counts_from,
                }],
                PLAYED_AT + 60,
            )
            .await
            .unwrap();
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;
        assert!(
            plan.lists.contains(&ListChange::Add(was.clone())),
            "{:?}",
            plan.lists
        );
        let lists = store.list_snapshot().await.unwrap();
        assert!(lists.entries.contains(&was));
        assert!(lists.left.is_empty(), "{:?}", lists.left);

        // Rows of an earlier build: a member's and the designated admin's.
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let admin = a_user(&store, &admin().id, Role::Admin, None).await;
        a_user(&store, "u1", Role::User, None).await;
        for user in ["u1", admin.id.as_str()] {
            watched(&store, user, the_film(37724), Some(PLAYED_AT)).await;
            left_by_an_earlier_build(&store, user, SKYFALL_KEY, PLAYED_AT + 60);
        }
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        let skyfall_changes: Vec<&ListChange> = plan
            .lists
            .iter()
            .filter(|c| matches!(c, ListChange::Add(e) if e.tmdb_id == 37724))
            .collect();
        assert_eq!(
            skyfall_changes,
            [&ListChange::Add(entry(
                "u1",
                SKYFALL_KEY,
                EntryOrigin::Ui,
                NOW
            ))]
        );
    }

    /// Rule 24 and decision 13: a user whose play moved to B gets B on their list as started, a
    /// show as well as a film.
    #[tokio::test]
    async fn a_user_who_started_b_gets_it_on_their_list() {
        let store = store_with(only_skyfall()).await;
        started(&store, "u1", the_film(37724), 600, PLAYED_AT).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(plan.lists, [started_watching("u1", SPECTRE_KEY)]);

        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(
            &app,
            &file_subject(SKYFALL_FILE),
            Some(&to_episode(1399, 1, 1)),
        )
        .await
        .unwrap();
        assert_eq!(
            plan.lists,
            [started_watching("u1", (MediaType::Show, 1399))]
        );
    }

    /// Rule 24 and decision 13: a user whose moved play finished the film B gets no entry.
    #[tokio::test]
    async fn a_user_whose_moved_play_finished_the_film_gets_no_entry() {
        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(plan.plays.len(), 1);
        assert!(plan.lists.is_empty(), "{:?}", plan.lists);
    }

    /// Rule 24: a user who lists B already gets no second entry.
    #[tokio::test]
    async fn a_user_who_lists_b_already_gets_no_second_entry() {
        let store = store_with(only_skyfall()).await;
        started(&store, "u1", the_film(37724), 600, PLAYED_AT).await;
        listed(
            &store,
            vec![entry("u1", SPECTRE_KEY, EntryOrigin::Ui, NOW - 7_200)],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(plan.plays.len(), 1);
        assert!(plan.lists.is_empty(), "{:?}", plan.lists);
    }

    /// Rule 24: B on no list once the correction is written waits for the designated user's list,
    /// as a title added directly does, and the list rules put it there.
    #[tokio::test]
    async fn b_on_no_list_waits_for_the_designated_user() {
        let store = store_with(only_skyfall()).await;
        let admin = a_user(&store, &admin().id, Role::Admin, None).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;

        let records = store.try_all_torrents().await.unwrap();
        let (listed, leaving) =
            crate::keeping::listed_and_leaving(&store.list_snapshot().await.unwrap());
        assert!(
            crate::keeping::waiting_for_the_designated_user(&records, &listed, &leaving)
                .contains(&SPECTRE_KEY)
        );
        crate::watchlist::maintain_lists(&store, NOW + 60)
            .await
            .unwrap();
        let entries = store.all_list_entries().await;
        assert!(
            entries.iter().any(|e| e.user_id == admin.id
                && e.tmdb_id == 206647
                && e.origin == EntryOrigin::DirectAdd),
            "{entries:?}"
        );
    }

    /// Rule 13: removing a correction moves the plays back under the same three conditions: one
    /// whose user has played A later since stays.
    #[tokio::test]
    async fn an_undo_moves_the_plays_back_under_the_same_conditions() {
        let store = store_with(only_skyfall()).await;
        for user in ["u1", "u2"] {
            watched(&store, user, the_film(37724), Some(PLAYED_AT)).await;
        }
        let (app, _tmdb) = app_over(&store, &[]).await;
        corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;
        // u2 plays Skyfall again from another copy after the correction.
        started(&store, "u2", the_film(37724), 30, NOW + 30).await;

        let plan = corrected_at(&app, &undo(SKYFALL_FILE), None, NOW + 60).await;

        assert_eq!(
            plan.plays,
            [PlayMove {
                at: NOW + 60,
                ..moved("u1", the_film(206647), the_film(37724), None)
            }]
        );
        let back = watch_of(&store, "u1", the_film(37724)).await.unwrap();
        assert_eq!((back.played, back.last_played_at), (true, Some(PLAYED_AT)));
        assert!(watch_of(&store, "u2", the_film(206647)).await.is_some());
    }

    /// Rule 13: an undo does not make up the entries the correction dropped unless the rules give
    /// them, and drops B's entries that only this copy caused.
    #[tokio::test]
    async fn an_undo_drops_the_entries_this_copy_caused_and_makes_up_none() {
        let store = store_with(only_skyfall()).await;
        let admin = a_user(&store, &admin().id, Role::Admin, None).await;
        listed(
            &store,
            vec![entry(
                &admin.id,
                SKYFALL_KEY,
                EntryOrigin::DirectAdd,
                NOW - 7_200,
            )],
        )
        .await;
        started(&store, "u1", the_film(37724), 600, PLAYED_AT).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;
        assert_eq!(
            plan.lists,
            [
                dropped(&admin.id, SKYFALL_KEY, NOW - 7_200),
                started_watching("u1", SPECTRE_KEY)
            ]
        );

        let plan = corrected_at(&app, &undo(SKYFALL_FILE), None, NOW + 60).await;
        assert_eq!(
            plan.lists,
            [
                ListChange::Add(entry(
                    "u1",
                    SKYFALL_KEY,
                    EntryOrigin::StartedWatching,
                    NOW + 60
                )),
                dropped("u1", SPECTRE_KEY, NOW),
            ]
        );
    }

    /// Rule 38: the fingerprint follows the list changes and the play moves, and leaves out the
    /// plan's time in them: the time of each move and of each entry the plan makes. The time of an
    /// entry put back as it was counts, even when it is the plan's.
    #[tokio::test]
    async fn the_fingerprint_follows_the_lists_and_the_plays_and_leaves_out_their_time() {
        let subject = file_subject(SKYFALL_FILE);
        let fingerprint_at = |store: Store, now: u64| {
            let subject = subject.clone();
            async move {
                let (app, _tmdb) = app_over(&store, &[]).await;
                plan(&app, &admin(), &subject, Some(&to_spectre()), now, WAIT)
                    .await
                    .unwrap()
                    .fingerprint()
            }
        };

        let quiet = store_with(only_skyfall()).await;
        let with_a_play = store_with(only_skyfall()).await;
        started(&with_a_play, "u1", the_film(37724), 600, PLAYED_AT).await;
        let with_an_entry = store_with(only_skyfall()).await;
        listed(
            &with_an_entry,
            vec![entry(
                "u1",
                SKYFALL_KEY,
                EntryOrigin::DirectAdd,
                NOW - 7_200,
            )],
        )
        .await;
        let quiet = fingerprint_at(quiet, NOW).await;
        let played = fingerprint_at(with_a_play.clone(), NOW).await;
        assert_ne!(played, quiet, "a play move");
        assert_ne!(fingerprint_at(with_an_entry, NOW).await, quiet, "a drop");
        assert_eq!(
            fingerprint_at(with_a_play, NOW + 90).await,
            played,
            "the same plan drawn later, with its move and its new entry"
        );

        let mut put_back = Vec::new();
        for added_at in [NOW, NOW - 1] {
            let store = store_with(only_skyfall()).await;
            let was = entry("u1", SKYFALL_KEY, EntryOrigin::Ui, added_at);
            listed(&store, vec![was.clone()]).await;
            watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
            store
                .apply_list_changes(
                    vec![ListChange::RemoveFinished {
                        user_id: "u1".into(),
                        media_type: MediaType::Movie,
                        tmdb_id: 37724,
                        added_at,
                        counts_from: None,
                    }],
                    PLAYED_AT + 60,
                )
                .await
                .unwrap();
            put_back.push(fingerprint_at(store, NOW).await);
        }
        assert_ne!(put_back[0], put_back[1], "the time of an entry put back");
    }

    /// Rule 8 with rules 23 to 25: the copy, the lists and the plays are written together, and a
    /// record that changed since the plan writes none of them.
    #[tokio::test]
    async fn apply_writes_the_lists_and_the_plays_with_the_copy_or_none_of_them() {
        let store = store_with(only_skyfall()).await;
        started(&store, "u1", the_film(37724), 600, PLAYED_AT).await;
        listed(
            &store,
            vec![entry(
                "u1",
                SKYFALL_KEY,
                EntryOrigin::StartedWatching,
                PLAYED_AT,
            )],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        let drawn = planned(&app, &subject, Some(&to_spectre()))
            .await
            .unwrap()
            .fingerprint();
        let lists_before = store.list_snapshot().await.unwrap();
        let watch_before = store.all_watch().await;
        store
            .put_torrent(
                HASH.into(),
                TorrentRecord {
                    added_at: only_skyfall().added_at + 1,
                    ..only_skyfall()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            apply(
                &app,
                &admin(),
                &subject,
                Some(&to_spectre()),
                &drawn,
                NOW,
                WAIT
            )
            .await,
            Err(Refused::Changed)
        );
        assert_eq!(store.list_snapshot().await.unwrap(), lists_before);
        assert_eq!(store.all_watch().await, watch_before);

        let plan = corrected(&app, &subject, Some(&to_spectre())).await;
        assert_eq!(
            plan.lists,
            [
                dropped("u1", SKYFALL_KEY, PLAYED_AT),
                started_watching("u1", SPECTRE_KEY)
            ]
        );
        let entries = store.all_list_entries().await;
        assert_eq!(
            entries,
            [entry("u1", SPECTRE_KEY, EntryOrigin::StartedWatching, NOW)]
        );
        assert!(watch_of(&store, "u1", the_film(206647)).await.is_some());
        assert_eq!(watch_of(&store, "u1", the_film(37724)).await, None);
    }

    /// A Jellyfin item of film `tmdb`, `id`, as the item listing gives it.
    fn jellyfin_film(
        id: &str,
        tmdb: u64,
        played: bool,
        ticks: u64,
        at: Option<u64>,
    ) -> serde_json::Value {
        let mut item = serde_json::json!({
            "Id": id, "Type": "Movie",
            "ProviderIds": {"Tmdb": tmdb.to_string()},
            "UserData": {"PlaybackPositionTicks": ticks, "Played": played}
        });
        if let Some(at) = at {
            let date = chrono::DateTime::from_timestamp(at as i64, 0).unwrap();
            item["UserData"]["LastPlayedDate"] = serde_json::json!(date.to_rfc3339());
        }
        item
    }

    /// A Jellyfin on which each account sees its items. Each write is answered 204, except that
    /// a request to clear a played mark is never answered when `hold_clears` is set.
    async fn jellyfin_serving(
        accounts: Vec<(&'static str, Vec<serde_json::Value>)>,
        hold_clears: bool,
    ) -> Loopback {
        serve_fn_or_hold(move |request| {
            let line = request.lines().next().unwrap_or_default();
            let mut parts = line.split_whitespace();
            let (method, target) = (
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
            );
            let done = Reply {
                status: 204,
                headers: vec![],
                body: String::new(),
            };
            match method {
                "DELETE" if hold_clears => return None,
                "DELETE" | "POST" => return Some(done),
                _ => {}
            }
            let query = target.split_once('?').map_or("", |(_, q)| q);
            let seen: Vec<serde_json::Value> = if query.contains("includeItemTypes=Series") {
                vec![]
            } else {
                accounts
                    .iter()
                    .find(|(account, _)| query.contains(&format!("userId={account}")))
                    .map(|(_, items)| items.clone())
                    .unwrap_or_default()
            };
            let body = serde_json::json!({"Items": seen, "TotalRecordCount": seen.len()});
            Some(Reply::json(200, body.to_string()))
        })
        .await
    }

    /// The requests `server` was sent to clear a played mark, each as its request line.
    fn clears_sent(server: &Loopback) -> Vec<String> {
        server
            .heads()
            .into_iter()
            .filter_map(|h| h.lines().next().map(str::to_string))
            .filter(|l| l.starts_with("DELETE "))
            .collect()
    }

    /// Two linked users who watched Skyfall's only copy, with the server named in the settings
    /// record, and an app over it whose Jellyfin is `jellyfin`. Jo's play moves; Sam has played
    /// Spectre later, so Sam's stays.
    async fn two_linked_viewers(jellyfin: &Loopback) -> (Store, AppState, Loopback) {
        let store = store_with(only_skyfall()).await;
        let (app, tmdb) = app_over(&store, &[]).await;
        with_server(&store).await;
        a_user(&store, "jo", Role::User, Some(JF_ONE)).await;
        a_user(&store, "sam", Role::User, Some(JF_TWO)).await;
        for user in ["jo", "sam"] {
            watched(&store, user, the_film(37724), Some(PLAYED_AT)).await;
        }
        started(&store, "sam", the_film(206647), 60, PLAYED_AT + 60).await;
        app.jellyfin_client
            .set(Some(Arc::new(jellyfin_client_for(jellyfin))));
        (store, app, tmdb)
    }

    /// The Jellyfin each of [`two_linked_viewers`] sees: Skyfall played, as an item of its own each.
    fn skyfall_played_for_both() -> Vec<(&'static str, Vec<serde_json::Value>)> {
        vec![
            (
                JF_ONE,
                vec![jellyfin_film(SKYFALL_ITEM, 37724, true, 0, Some(PLAYED_AT))],
            ),
            (
                JF_TWO,
                vec![jellyfin_film(
                    OTHER_SKYFALL_ITEM,
                    37724,
                    true,
                    0,
                    Some(PLAYED_AT),
                )],
            ),
        ]
    }

    /// The admin's correction of Skyfall's file to Spectre at `NOW`, made with `jellyfin` seconds
    /// for its Jellyfin calls.
    async fn corrected_within(app: &AppState, jellyfin: u64) -> Result<Plan, Refused> {
        let subject = file_subject(SKYFALL_FILE);
        let drawn = planned(app, &subject, Some(&to_spectre()))
            .await
            .unwrap()
            .fingerprint();
        let waits = Waits {
            tmdb: WAIT,
            jellyfin: Duration::from_secs(jellyfin),
            plan_drawn: None,
        };
        apply_within(
            app,
            &admin(),
            &subject,
            Some(&to_spectre()),
            &drawn,
            NOW,
            waits,
        )
        .await
    }

    /// Rule 27: one request clears the user's Jellyfin item of A, sent once the store holds the
    /// move, and none is sent for a play that stayed.
    #[tokio::test]
    async fn the_old_items_mark_is_cleared_once() {
        let jellyfin = jellyfin_serving(skyfall_played_for_both(), true).await;
        let (store, app, _tmdb) = two_linked_viewers(&jellyfin).await;
        let correction = {
            let app = app.clone();
            tokio::spawn(async move { corrected_within(&app, 2).await })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while clears_sent(&jellyfin).is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a request to clear a played mark");
        assert!(
            watch_of(&store, "jo", the_film(206647)).await.is_some(),
            "the store holds the move before the request is sent"
        );
        correction.await.unwrap().unwrap();
        assert_eq!(
            clears_sent(&jellyfin),
            [format!(
                "DELETE /UserPlayedItems/{SKYFALL_ITEM}?userId={JF_ONE} HTTP/1.1"
            )]
        );
    }

    /// Rules 26 and 27, with ruling 1: a Jellyfin that never answers does not stop the correction,
    /// which returns within its bound with the store written. A later reading that reports A's
    /// item played with no date, or dated before the correction, stores nothing; one dated later
    /// counts.
    #[tokio::test]
    async fn an_unreachable_jellyfin_does_not_stop_the_correction() {
        let silent = serve_fn_or_hold(|_| None).await;
        let (store, app, _tmdb) = two_linked_viewers(&silent).await;

        let made = tokio::time::timeout(Duration::from_secs(5), corrected_within(&app, 1)).await;

        assert!(made.expect("within its bound").is_ok());
        assert!(watch_of(&store, "jo", the_film(206647)).await.is_some());
        let jo = store.get_user("jo".into()).await.unwrap();
        for (at, counts) in [
            (None, false),
            (Some(NOW - 10), false),
            (Some(NOW + 50), true),
        ] {
            let jellyfin = jellyfin_serving(
                vec![(
                    JF_ONE,
                    vec![jellyfin_film(SKYFALL_ITEM, 37724, true, 0, at)],
                )],
                false,
            )
            .await;
            crate::jellyfin_sync::sync_user(
                &store,
                &jellyfin_client_for(&jellyfin),
                &jo,
                NOW + 100,
            )
            .await
            .unwrap();
            assert_eq!(
                watch_of(&store, "jo", the_film(37724)).await.is_some(),
                counts,
                "a report dated {at:?}"
            );
        }
    }

    /// Rule 27: the new item's report that it is unplayed does not clear the moved play, which is
    /// still to be written.
    #[tokio::test]
    async fn the_new_items_unplayed_report_does_not_clear_the_moved_play() {
        let jellyfin = jellyfin_serving(skyfall_played_for_both(), false).await;
        let (store, app, _tmdb) = two_linked_viewers(&jellyfin).await;
        corrected_within(&app, 2).await.unwrap();

        let unplayed = jellyfin_serving(
            vec![(
                JF_ONE,
                vec![jellyfin_film(SPECTRE_ITEM, 206647, false, 0, None)],
            )],
            false,
        )
        .await;
        let jo = store.get_user("jo".into()).await.unwrap();
        crate::jellyfin_sync::sync_user(&store, &jellyfin_client_for(&unplayed), &jo, NOW + 100)
            .await
            .unwrap();
        let row = row_of(&store, "jo", the_film(206647)).await.unwrap();
        assert!(row.item(0, 0).is_some_and(|i| i.played));
        assert!(row.is_unwritten(0, 0));
    }

    /// Rule 27: the next full reading writes the moved play to the new item once Jellyfin has it.
    #[tokio::test]
    async fn the_next_full_reading_writes_the_moved_play_to_the_new_item() {
        let jellyfin = jellyfin_serving(skyfall_played_for_both(), false).await;
        let (store, app, _tmdb) = two_linked_viewers(&jellyfin).await;
        corrected_within(&app, 2).await.unwrap();

        let rescanned = jellyfin_serving(
            vec![(
                JF_ONE,
                vec![jellyfin_film(SPECTRE_ITEM, 206647, false, 0, None)],
            )],
            false,
        )
        .await;
        let gate = crate::account_move::RunGate::default();
        let outcome = crate::jellyfin_sync::sync_all(
            &store,
            &jellyfin_client_for(&rescanned),
            &gate.run().await,
            NOW + 100,
        )
        .await;

        assert_eq!(outcome.written, 1);
        let writes: Vec<String> = rescanned
            .heads()
            .into_iter()
            .filter_map(|h| h.lines().next().map(str::to_string))
            .filter(|l| l.starts_with("POST "))
            .collect();
        assert_eq!(
            writes,
            [format!(
                "POST /UserItems/{SPECTRE_ITEM}/UserData?userId={JF_ONE} HTTP/1.1"
            )]
        );
        let row = row_of(&store, "jo", the_film(206647)).await.unwrap();
        assert!(!row.is_unwritten(0, 0));
    }

    /// Rule 26: a reading under way, which has read Jellyfin and waits to store what it read,
    /// cannot put the moved play back: the correction waits for the user changes' lock, so it
    /// writes before or after the reading, never between its reading of the store and its write.
    #[tokio::test]
    async fn a_reading_in_flight_cannot_put_the_play_back() {
        let jellyfin = jellyfin_serving(skyfall_played_for_both(), false).await;
        let (store, app, tmdb) = two_linked_viewers(&jellyfin).await;
        let jo = store.get_user("jo".into()).await.unwrap();

        let guard = crate::users::user_changes_guard().await;
        let reading = {
            let (store, jo, jellyfin) = (store.clone(), jo.clone(), jellyfin_client_for(&jellyfin));
            tokio::spawn(async move {
                crate::jellyfin_sync::sync_user(&store, &jellyfin, &jo, NOW + 10).await
            })
        };
        jellyfin.requests_reach(2).await;
        let correction = {
            let app = app.clone();
            tokio::spawn(async move { corrected_within(&app, 2).await })
        };
        // The confirming screen's plan and the correction's own each read Spectre and its ids.
        tmdb.requests_reach(4).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            watch_of(&store, "jo", the_film(206647)).await,
            None,
            "nothing is written while a reading holds the lock"
        );
        drop(guard);

        reading.await.unwrap().unwrap();
        correction.await.unwrap().unwrap();
        assert_eq!(watch_of(&store, "jo", the_film(37724)).await, None);
        assert!(watch_of(&store, "jo", the_film(206647)).await.is_some());
    }

    /// Rule 22 and decision 14: a correction that leaves a listed title without a copy wakes the
    /// reconcile job, and leaves the title's fetch misses as they were; one that leaves it a copy
    /// does not wake it.
    #[tokio::test]
    async fn a_correction_that_leaves_a_listed_title_without_a_copy_wakes_the_reconcile_job() {
        for other_copy in [false, true] {
            let store = store_with(only_skyfall()).await;
            if other_copy {
                store
                    .put_torrent(
                        OTHER_HASH.into(),
                        fetched(
                            &skyfall(),
                            vec![skyfall()],
                            vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
                        ),
                    )
                    .await
                    .unwrap();
            }
            listed(
                &store,
                vec![entry("u1", SKYFALL_KEY, EntryOrigin::Ui, NOW - 7_200)],
            )
            .await;
            store
                .record_fetch_miss("m|37724".into(), NOW - 600)
                .await
                .unwrap();
            let misses = store.all_fetch_misses().await;
            let (app, _tmdb) = app_over(&store, &[]).await;
            let mut woken = app.reconcile_nudge.subscribe();
            woken.mark_unchanged();

            corrected(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await;

            assert_eq!(woken.has_changed().unwrap(), !other_copy, "{other_copy}");
            assert_eq!(store.all_fetch_misses().await, misses);
        }
    }

    /// A plan reads the designated user and the setup mark whole, or is refused: a failed read
    /// taken for none would give decision 11's exception to the wrong user, or plan no list change
    /// while the plays move.
    #[tokio::test]
    async fn a_designated_user_or_setup_mark_that_cannot_be_read_is_refused() {
        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        store.put_raw_ui_setting_row(DIRECT_ADD_USER, b"not a user id");
        assert_eq!(
            planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await,
            Err(Refused::Unreadable)
        );

        let store = store_with(only_skyfall()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        store.fail_setup_mark_reads_after(0);
        assert_eq!(
            planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre())).await,
            Err(Refused::Unreadable)
        );
    }

    /// Rule 23 and ruling 16: a `DirectAdd` entry stays while a copy DMM fetched for the title
    /// holds it, since that copy keeps the title waiting for the designated user by itself. A
    /// copy fetched for another title does not keep it.
    #[tokio::test]
    async fn a_direct_add_entry_stays_while_a_copy_fetched_for_the_title_holds_it() {
        for (fetched_for, stays) in [(skyfall(), true), (spectre(), false)] {
            let store = store_with(only_skyfall()).await;
            store
                .put_torrent(
                    OTHER_HASH.into(),
                    fetched(
                        &fetched_for,
                        vec![skyfall()],
                        vec![film_file("Skyfall.720p.mkv", 4 * GB, 37724)],
                    ),
                )
                .await
                .unwrap();
            listed(
                &store,
                vec![entry(
                    "u1",
                    SKYFALL_KEY,
                    EntryOrigin::DirectAdd,
                    NOW - 7_200,
                )],
            )
            .await;
            let (app, _tmdb) = app_over(&store, &[]).await;
            let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
                .await
                .unwrap();
            assert_eq!(
                !plan
                    .lists
                    .contains(&dropped("u1", SKYFALL_KEY, NOW - 7_200)),
                stays,
                "fetched for {}: {:?}",
                fetched_for.title,
                plan.lists
            );
        }
    }

    /// Ruling 15: a file shown beside A does not hold A. With the film's file corrected to B and
    /// an extra left beside A, the plays move, the `DirectAdd` entry is dropped, and a person's
    /// entry puts A among the titles to fetch again.
    #[tokio::test]
    async fn a_file_shown_beside_the_title_does_not_hold_it() {
        let store = store_with(added_directly(
            vec![skyfall()],
            vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                beside("Skyfall.Featurette.mkv", GB, MediaKind::Movie, 37724),
            ],
        ))
        .await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        listed(
            &store,
            vec![
                entry("u1", SKYFALL_KEY, EntryOrigin::DirectAdd, NOW - 7_200),
                entry("u2", SKYFALL_KEY, EntryOrigin::Ui, NOW - 7_200),
            ],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert_eq!(
            plan.plays,
            [moved("u1", the_film(37724), the_film(206647), None)]
        );
        assert!(
            plan.lists
                .contains(&dropped("u1", SKYFALL_KEY, NOW - 7_200)),
            "{:?}",
            plan.lists
        );
        assert_eq!(plan.refetch, [movie(37724)]);
    }

    /// Take `entry` off its list because its user finished the title, at `at`.
    async fn finished(store: &Store, entry: &ListEntry, at: u64) {
        store
            .apply_list_changes(
                vec![ListChange::RemoveFinished {
                    user_id: entry.user_id.clone(),
                    media_type: entry.media_type.clone(),
                    tmdb_id: entry.tmdb_id,
                    added_at: entry.added_at,
                    counts_from: entry.counts_from,
                }],
                at,
            )
            .await
            .unwrap();
    }

    /// Rule 23 and ruling 16: a title that came off as finished whose stored entry is `DirectAdd`
    /// goes back only while a copy holds the title as its own: not a film whose only copy the
    /// correction takes, and a show whose copy added directly still holds another episode.
    #[tokio::test]
    async fn a_finished_direct_add_entry_goes_back_only_while_a_copy_holds_the_title_as_its_own() {
        let store = store_with(only_skyfall()).await;
        let was = entry("u1", SKYFALL_KEY, EntryOrigin::DirectAdd, NOW - 10_000);
        listed(&store, vec![was.clone()]).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        finished(&store, &was, PLAYED_AT + 60).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(
            !plan.lists.contains(&ListChange::Add(was)),
            "{:?}",
            plan.lists
        );
        assert!(plan.refetch.is_empty(), "{:?}", plan.refetch);

        let store = store_with(breaking_bad_pair()).await;
        let was = entry(
            "u1",
            (MediaType::Show, 1396),
            EntryOrigin::DirectAdd,
            NOW - 10_000,
        );
        listed(&store, vec![was.clone()]).await;
        watched(&store, "u1", the_episode(1396, 1, 2), Some(PLAYED_AT)).await;
        finished(&store, &was, PLAYED_AT + 60).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let plan = planned(
            &app,
            &file_subject("Breaking.Bad.S01E02.mkv"),
            Some(&to_episode(1399, 1, 5)),
        )
        .await
        .unwrap();
        assert!(
            plan.lists.contains(&ListChange::Add(was)),
            "{:?}",
            plan.lists
        );
    }

    /// Rule 22 and ruling 17: a listed show is to be fetched again when the correction leaves an
    /// episode the corrected copy supplied with no copy, though copies of other episodes remain,
    /// and the reconcile job is woken.
    #[tokio::test]
    async fn a_listed_show_left_without_a_copy_of_an_episode_is_to_be_fetched_again() {
        let store = store_with(breaking_bad_pair()).await;
        store
            .put_torrent(
                OTHER_HASH.into(),
                fetched(
                    &breaking_bad(),
                    vec![breaking_bad()],
                    vec![episode_file(
                        "Breaking.Bad.S01E03.mkv",
                        2 * GB,
                        1396,
                        &[(1, 3)],
                    )],
                ),
            )
            .await
            .unwrap();
        listed(
            &store,
            vec![entry(
                "u1",
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                NOW - 7_200,
            )],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let mut woken = app.reconcile_nudge.subscribe();
        woken.mark_unchanged();

        let plan = corrected(
            &app,
            &file_subject("Breaking.Bad.S01E02.mkv"),
            Some(&to_episode(1399, 1, 5)),
        )
        .await;

        assert_eq!(plan.refetch, [series(1396)]);
        assert!(woken.has_changed().unwrap());
    }

    /// Ruling 17: an episode the corrected copy supplied that another copy that counts still
    /// supplies does not put the show among the titles to fetch again.
    #[tokio::test]
    async fn a_listed_show_whose_episode_another_copy_still_supplies_is_not_fetched_again() {
        let store = store_with(breaking_bad_pair()).await;
        store
            .put_torrent(
                OTHER_HASH.into(),
                fetched(
                    &breaking_bad(),
                    vec![breaking_bad()],
                    vec![episode_file(
                        "Breaking.Bad.S01E02.720p.mkv",
                        GB,
                        1396,
                        &[(1, 2)],
                    )],
                ),
            )
            .await
            .unwrap();
        listed(
            &store,
            vec![entry(
                "u1",
                (MediaType::Show, 1396),
                EntryOrigin::Ui,
                NOW - 7_200,
            )],
        )
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let mut woken = app.reconcile_nudge.subscribe();
        woken.mark_unchanged();

        let plan = corrected(
            &app,
            &file_subject("Breaking.Bad.S01E02.mkv"),
            Some(&to_episode(1399, 1, 5)),
        )
        .await;

        assert!(plan.refetch.is_empty(), "{:?}", plan.refetch);
        assert!(!woken.has_changed().unwrap());
    }

    /// The plays and the lists are drawn again under the user changes' lock: a play of B stored
    /// between the plan `apply` draws and its write is not overwritten by the move, and the press
    /// is `Changed`, with nothing written.
    #[tokio::test]
    async fn a_play_stored_between_the_plan_and_the_write_is_not_overwritten() {
        let store = store_with(only_skyfall()).await;
        watched(&store, "u1", the_film(37724), Some(PLAYED_AT)).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let subject = file_subject(SKYFALL_FILE);
        let drawn = planned(&app, &subject, Some(&to_spectre()))
            .await
            .unwrap()
            .fingerprint();
        let plan_drawn = Arc::new(tokio::sync::Notify::new());

        let guard = crate::users::user_changes_guard().await;
        let correction = {
            let (app, subject) = (app.clone(), subject.clone());
            let waits = Waits {
                tmdb: WAIT,
                jellyfin: Duration::from_secs(1),
                plan_drawn: Some(plan_drawn.clone()),
            };
            tokio::spawn(async move {
                apply_within(
                    &app,
                    &admin(),
                    &subject,
                    Some(&to_spectre()),
                    &drawn,
                    NOW,
                    waits,
                )
                .await
            })
        };
        // The correction's own plan is drawn and matches the screen's; the write waits for the lock.
        plan_drawn.notified().await;
        started(&store, "u1", the_film(206647), 60, PLAYED_AT + 60).await;
        drop(guard);

        assert_eq!(correction.await.unwrap(), Err(Refused::Changed));
        let b = watch_of(&store, "u1", the_film(206647)).await.unwrap();
        assert_eq!((b.played, b.last_played_at), (false, Some(PLAYED_AT + 60)));
        assert!(watch_of(&store, "u1", the_film(37724)).await.is_some());
        assert_eq!(store.get_torrent(HASH.into()).await, Some(only_skyfall()));
    }

    /// Rule 38: a move to another Jellyfin server between the confirming screen and the press
    /// changes the plan, since each play move names the server it is to be written to, so the
    /// press is `Changed`.
    #[tokio::test]
    async fn a_move_to_another_server_since_the_confirming_screen_is_changed() {
        let jellyfin = jellyfin_serving(skyfall_played_for_both(), false).await;
        let (store, app, _tmdb) = two_linked_viewers(&jellyfin).await;
        let subject = file_subject(SKYFALL_FILE);
        let drawn = planned(&app, &subject, Some(&to_spectre()))
            .await
            .unwrap()
            .fingerprint();
        let mut record = crate::settings::load(&store).await.unwrap().unwrap();
        record.identity.jellyfin_server = Some("ffff0000ffff0000ffff0000ffff0000".into());
        crate::settings::save(&store, &record).await.unwrap();
        let waits = Waits {
            tmdb: WAIT,
            jellyfin: Duration::from_secs(1),
            plan_drawn: None,
        };

        let made = apply_within(
            &app,
            &admin(),
            &subject,
            Some(&to_spectre()),
            &drawn,
            NOW,
            waits,
        )
        .await;

        assert_eq!(made, Err(Refused::Changed));
        assert_eq!(watch_of(&store, "jo", the_film(206647)).await, None);
    }

    /// Decision 11: a row of an earlier build for the designated user puts back an entry made in
    /// the UI when the corrected copy was not added directly.
    #[tokio::test]
    async fn an_earlier_builds_row_of_the_designated_user_goes_back_when_the_copy_was_fetched() {
        let store = store_with(fetched(
            &skyfall(),
            vec![skyfall()],
            vec![film_file(SKYFALL_FILE, 9 * GB, 37724)],
        ))
        .await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        let admin = a_user(&store, &admin().id, Role::Admin, None).await;
        watched(&store, &admin.id, the_film(37724), Some(PLAYED_AT)).await;
        left_by_an_earlier_build(&store, &admin.id, SKYFALL_KEY, PLAYED_AT + 60);
        let plan = planned(&app, &file_subject(SKYFALL_FILE), Some(&to_spectre()))
            .await
            .unwrap();
        assert!(
            plan.lists.contains(&ListChange::Add(entry(
                &admin.id,
                SKYFALL_KEY,
                EntryOrigin::Ui,
                NOW
            ))),
            "{:?}",
            plan.lists
        );
    }

    /// Rule 27: an item Jellyfin holds for two episodes, one of whose plays stayed, is not
    /// cleared; the item of the episode whose play moved is.
    #[tokio::test]
    async fn the_clear_leaves_an_item_that_also_stands_for_an_episode_whose_play_stayed() {
        const DOUBLE_ITEM: &str = "f6b2c3d4e5f60718293a4b5c6d7e8f90";
        const SECOND_ITEM: &str = "a7b2c3d4e5f60718293a4b5c6d7e8f90";
        let episode = |id: &str, file: &str| {
            serde_json::json!({
                "Id": id, "Type": "Episode",
                "Path": format!("/mnt/media/Shows/Breaking Bad [tmdbid-1396]/Season 01/{file}"),
                "UserData": {"PlaybackPositionTicks": 0, "Played": true}
            })
        };
        let jellyfin = jellyfin_serving(
            vec![(
                JF_ONE,
                vec![
                    episode(DOUBLE_ITEM, "Breaking Bad - S01E01-E02.mkv"),
                    episode(SECOND_ITEM, "Breaking Bad - S01E02.mkv"),
                ],
            )],
            false,
        )
        .await;
        let store = store_with(breaking_bad_pair()).await;
        let (app, _tmdb) = app_over(&store, &[]).await;
        with_server(&store).await;
        a_user(&store, "jo", Role::User, Some(JF_ONE)).await;
        watched(&store, "jo", the_episode(1396, 1, 1), Some(PLAYED_AT)).await;
        watched(&store, "jo", the_episode(1396, 1, 2), Some(PLAYED_AT)).await;
        app.jellyfin_client
            .set(Some(Arc::new(jellyfin_client_for(&jellyfin))));
        let subject = file_subject("Breaking.Bad.S01E02.mkv");
        let target = to_episode(1399, 1, 5);
        let drawn = planned(&app, &subject, Some(&target))
            .await
            .unwrap()
            .fingerprint();
        let waits = Waits {
            tmdb: WAIT,
            jellyfin: Duration::from_secs(2),
            plan_drawn: None,
        };

        let plan = apply_within(&app, &admin(), &subject, Some(&target), &drawn, NOW, waits)
            .await
            .unwrap();

        assert_eq!(
            plan.plays,
            [moved(
                "jo",
                the_episode(1396, 1, 2),
                the_episode(1399, 1, 5),
                Some(SERVER)
            )]
        );
        assert_eq!(
            clears_sent(&jellyfin),
            [format!(
                "DELETE /UserPlayedItems/{SECOND_ITEM}?userId={JF_ONE} HTTP/1.1"
            )]
        );
    }

    /// Rule 27: with a Jellyfin that answers every request, exactly one request clears a played
    /// mark, for the moved play's item and user; Sam's play stayed, so Sam's item is left alone.
    #[tokio::test]
    async fn the_old_items_mark_is_cleared_for_the_moved_play_only() {
        let jellyfin = jellyfin_serving(skyfall_played_for_both(), false).await;
        let (_store, app, _tmdb) = two_linked_viewers(&jellyfin).await;
        corrected_within(&app, 2).await.unwrap();
        assert_eq!(
            clears_sent(&jellyfin),
            [format!(
                "DELETE /UserPlayedItems/{SKYFALL_ITEM}?userId={JF_ONE} HTTP/1.1"
            )]
        );
    }
}
