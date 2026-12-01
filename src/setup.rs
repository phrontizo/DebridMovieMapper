//! First-start setup: the draft the setup pages keep, what they suggest for each title already in
//! the library, and the one write that finishes setup.
//!
//! Until the admin confirms, setup writes the draft ([`SETUP_DRAFT`]), the settings record from its
//! connections and settings screens (`ui::pages::setup::connections`), and, when its pages take a
//! watch reading, the title records of the watched shows in the library (the scan loop's
//! `titles::refresh_titles`), which judge whether a show is finished; it writes nothing else. The
//! confirmation computes everything else from the library as it is at that moment and writes it in
//! one transaction ([`Store::commit_setup`]). A title starts leaving only when its row comes to no
//! list: the admin set it so in the library table, or left it ticked on the finished titles screen,
//! which shows every title it offers ticked.

use crate::error::AppError;
use crate::jellyfin_client::JellyfinClient;
use crate::jellyfin_sync::updates_for;
use crate::store::{title_key, SetupCommit, SetupSnapshot, Store, WantedRecord, WatchedState};
use crate::titles::TitleRecord;
use crate::users::{Role, UserRecord};
use crate::vfs::MediaType;
use crate::wanted::is_regular_episode;
use crate::watch_state::{ItemWatch, TitleWatch, WatchUpdate, MOVIE_ITEM};
use crate::watchlist::{
    counts_as_finished, has_started, new_entry, offered_as_finished, probably_finished,
    EntryOrigin, ListEntry,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tracing::{info, warn};

/// The `ui_settings` key the draft is kept under.
pub const SETUP_DRAFT: &str = "setup_draft";

// The draft types below (`SetupStep`, `DraftUser`, `RowChoice`, `SetupDraft`) are stored as JSON
// under `SETUP_DRAFT`. A new enum variant, or a new field without `#[serde(default)]`, needs a
// schema version step (`store::SCHEMA_VERSION`): an earlier build cannot read a draft holding a
// variant it does not know, and the build that adds a required field cannot read the drafts
// written before it.

/// The steps of setup, in order.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum SetupStep {
    #[default]
    Admin,
    Users,
    Trakt,
    Library,
    Confirm,
}

/// A user the draft will create. The password, if any, is already hashed.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DraftUser {
    /// 16 hex characters, generated when the user is added to the draft.
    pub id: String,
    pub name: String,
    pub role: Role,
    /// Argon2id PHC string.
    pub password_hash: Option<String>,
    /// The Jellyfin user id and user name.
    pub jellyfin: Option<(String, String)>,
}

// Manual `Debug` redacting the password hash, as `UserRecord` does.
impl std::fmt::Debug for DraftUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftUser")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("role", &self.role)
            .field("password_hash", &"<redacted>")
            .field("jellyfin", &self.jellyfin)
            .finish()
    }
}

/// The admin's choice for one title: the users whose lists it goes on (empty means no list, so it
/// leaves), and whether those entries are kept forever.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RowChoice {
    pub lists: Vec<String>,
    pub keep_forever: bool,
}

/// What setup has gathered so far. Kept under [`SETUP_DRAFT`] between requests. Its `Debug` says
/// only whether a Jellyfin server is named, never its id.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SetupDraft {
    /// The step the admin is on.
    #[serde(default)]
    pub step: SetupStep,
    /// The first is the admin.
    pub users: Vec<DraftUser>,
    /// Trakt slug → user id; `None` skips it.
    pub trakt_map: BTreeMap<String, Option<String>>,
    /// `title_key` → the admin's choice; absent means the suggestion.
    pub rows: BTreeMap<String, RowChoice>,
    /// A fresh random value on every save, so the confirmation can tell that the draft it commits
    /// is the one its summary was drawn from.
    #[serde(default)]
    pub revision: String,
    /// Whether the "Finished titles" screen was sent since the library table was last sent and the
    /// draft's users last changed. Until it is, the confirmation is shown only while that screen
    /// has nothing to offer.
    #[serde(default)]
    pub finished_submitted: bool,
    /// Whether the connections screen was sent and accepted: a provider and a TMDB key the service
    /// can use, each tested. Until it is, every screen after the admin's is the connections screen.
    #[serde(default)]
    pub connections_done: bool,
    /// Whether the settings screen was sent and accepted. Until it is, the confirmation is the
    /// settings screen.
    #[serde(default)]
    pub settings_done: bool,
    /// The id of the Jellyfin server the draft's links were made on, which the confirmation checks
    /// the settings record still names. Never shown or logged.
    #[serde(default)]
    pub jellyfin_server: Option<String>,
    /// The changes a save of the connections screen is making that the draft must follow, stored
    /// before each is made and cleared by the store that follows it ([`Changing`]).
    #[serde(default)]
    pub changing: Changing,
    /// Whether a change of the Jellyfin connection took links away since the users step was last
    /// sent, which the users step says until it is sent again.
    #[serde(default)]
    pub links_taken: bool,
}

/// The changes a save of the connections screen is making that the draft must follow: a switch to
/// another debrid account (`account`), after which the answers about the old library go, and a
/// change to another Jellyfin server or a clear (`server`), after which the links go. A draft
/// loaded with either set, by something that knows no save is in flight, belongs to a save that
/// was cut short ([`SetupDraft::finish_interrupted`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Changing {
    pub account: bool,
    pub server: bool,
}

impl std::fmt::Debug for SetupDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupDraft")
            .field("step", &self.step)
            .field("users", &self.users)
            .field("trakt_map", &self.trakt_map)
            .field("rows", &self.rows)
            .field("revision", &self.revision)
            .field("finished_submitted", &self.finished_submitted)
            .field("connections_done", &self.connections_done)
            .field("settings_done", &self.settings_done)
            .field(
                "jellyfin_server",
                &self.jellyfin_server.as_ref().map(|_| "<redacted>"),
            )
            .field("changing", &self.changing)
            .field("links_taken", &self.links_taken)
            .finish()
    }
}

impl SetupDraft {
    /// The draft user with this id.
    pub fn user(&self, id: &str) -> Option<&DraftUser> {
        self.users.iter().find(|u| u.id == id)
    }

    /// Take a user other than the first out of the draft, with them every row's and every Trakt
    /// name's reference to them. A row left with no users is deleted, so its title takes its
    /// suggestion again rather than going on no list. False, with nothing changed, for the first
    /// user or an id the draft does not have.
    pub fn remove_user(&mut self, id: &str) -> bool {
        let Some(at) = self.users.iter().position(|u| u.id == id) else {
            return false;
        };
        if at == 0 {
            return false;
        }
        self.users.remove(at);
        self.rows.retain(|_, row| {
            let had_users = !row.lists.is_empty();
            row.lists.retain(|u| u != id);
            !(had_users && row.lists.is_empty())
        });
        for user in self.trakt_map.values_mut() {
            if user.as_deref() == Some(id) {
                *user = None;
            }
        }
        true
    }

    /// The draft once the library is another debrid account's (decision 3 of Task 10): the
    /// choices made for the old library's titles go, the finished titles screen is due again, and
    /// a draft past the library step goes back to it.
    pub fn library_changed(&mut self) {
        self.rows.clear();
        self.finished_submitted = false;
        if self.step > SetupStep::Library {
            self.step = SetupStep::Library;
        }
    }

    /// The draft once the Jellyfin connection changed to the server `server`, or was cleared
    /// (`None`), while setup is open (decision 3 of Task 10). The draft names `server` as the
    /// server its links are made on, whether or not it held a link. Every link the draft held was
    /// to an account of the old server, so every link goes, and a user other than the first left
    /// with neither a password nor a link goes too ([`Self::remove_user`]); the first user, the
    /// admin, always has a password. A draft that held a link then goes back to the users step,
    /// its finished titles screen is due again, and `links_taken` is set, so the users step says so.
    /// True when the draft held a link.
    pub fn jellyfin_changed(&mut self, server: Option<String>) -> bool {
        let linked = self.users.iter().any(|u| u.jellyfin.is_some());
        self.jellyfin_server = server;
        if !linked {
            return false;
        }
        self.links_taken = true;
        for user in &mut self.users {
            user.jellyfin = None;
        }
        let stranded: Vec<String> = self
            .users
            .iter()
            .skip(1)
            .filter(|u| u.password_hash.is_none())
            .map(|u| u.id.clone())
            .collect();
        for id in stranded {
            self.remove_user(&id);
        }
        self.finished_submitted = false;
        if self.step > SetupStep::Users {
            self.step = SetupStep::Users;
        }
        true
    }

    /// Finish what a save of the connections screen that was cut short left marked in `changing`,
    /// for a caller that knows no save is in flight: the change of the draft that save would have
    /// made once its switch or move was made, [`Self::library_changed`] for an account and
    /// [`Self::jellyfin_changed`] with no server for a Jellyfin server, and only that one. It is
    /// right whether or not the switch itself was made: at worst the admin passes a step again.
    /// The mark is cleared. True when a mark was set, so the draft is to be stored.
    pub fn finish_interrupted(&mut self) -> bool {
        let Changing { account, server } = std::mem::take(&mut self.changing);
        if account {
            self.library_changed();
        }
        if server {
            self.jellyfin_changed(None);
        }
        account || server
    }

    /// Whether every user a row names is in the draft. A row that names anyone else is ignored,
    /// and its title takes its suggestion.
    fn row_is_valid(&self, row: &RowChoice) -> bool {
        row.lists.iter().all(|id| self.user(id).is_some())
    }
}

/// At the start of the process, when no save can be in flight, finish a change the stored draft
/// marks as under way (`SetupDraft::finish_interrupted`), which a stop or a panic cut short, and
/// store the draft again with a fresh revision. A draft with no mark, one that does not decode,
/// and a database with no draft are left as they are; a failure to store is logged at warn, and
/// the setup page's next form finishes the change instead. Nothing logged holds the draft.
pub async fn finish_interrupted_change(store: &Store) {
    let Some(text) = store.ui_setting(SETUP_DRAFT).await else {
        return;
    };
    let Ok(mut draft) = serde_json::from_str::<SetupDraft>(&text) else {
        return;
    };
    if !draft.finish_interrupted() {
        return;
    }
    draft.revision = crate::auth::random_hex(8);
    let stored = match serde_json::to_string(&draft) {
        Ok(text) => store.set_ui_setting(SETUP_DRAFT, text).await,
        Err(e) => Err(AppError::Task(format!(
            "the setup draft did not serialise: {e}"
        ))),
    };
    match stored {
        Ok(()) => info!(
            "Setup's draft followed a change of connection that a stop cut short; the step it \
             changed comes again"
        ),
        Err(e) => warn!("Setup's draft could not follow a change a stop cut short: {e}"),
    }
}

/// What is known about a title in the library, which decides its suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    OnTraktList,
    PartWay,
    NobodyStarted,
    AllFinished,
}

/// The lists setup suggests for a title, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub known: Known,
    pub lists: Vec<String>,
    pub keep_forever: bool,
}

/// The suggestion for one title. The lists are the users whose mapped Trakt lists have it when
/// there are any, otherwise the users partway through it, otherwise the users who have finished
/// it, and the admin's when nobody has started it. A finished title therefore goes on the lists of
/// the people who finished it, which need not include the admin's, so the finished titles screen
/// can offer it. `keep_forever` is suggested for a title with a legacy `Manual` copy.
pub fn suggest(
    admin_id: &str,
    trakt_listers: &[String],
    part_way: &[String],
    finished: &[String],
    has_manual_copy: bool,
) -> Suggestion {
    let (known, lists) = if !trakt_listers.is_empty() {
        (Known::OnTraktList, trakt_listers.to_vec())
    } else if !part_way.is_empty() {
        (Known::PartWay, part_way.to_vec())
    } else if !finished.is_empty() {
        (Known::AllFinished, finished.to_vec())
    } else {
        (Known::NobodyStarted, vec![admin_id.to_string()])
    };
    Suggestion {
        known,
        lists,
        keep_forever: has_manual_copy,
    }
}

/// One title of the library step's table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryRow {
    pub media_type: MediaType,
    pub tmdb_id: u64,
    pub title: String,
    pub year: Option<String>,
    pub suggestion: Suggestion,
    /// What the confirmation would do: the draft's row, or the suggestion when it has none.
    pub choice: RowChoice,
}

/// Each draft user's watch state: user id → title → state.
pub type SetupWatch = HashMap<String, HashMap<(MediaType, u64), TitleWatch>>;

/// What the confirmation page says will happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupSummary {
    /// Titles in the library that go on at least one list.
    pub on_a_list: usize,
    /// Titles in the library that go on no list, and leave.
    pub leaving: usize,
    /// When those are removed.
    pub leaving_on: u64,
    /// Listed movies the library does not hold.
    pub movies_to_fetch: usize,
    /// Listed shows with episodes to fetch, and those whose episode count is unknown.
    pub shows_to_fetch: usize,
    /// Episodes to fetch across the shows whose episode count is known.
    pub episodes_to_fetch: usize,
}

/// One title already in the library, as setup sees it.
#[derive(Debug, Clone, Default)]
pub(crate) struct LibraryTitle {
    pub has_manual_copy: bool,
    /// The regular `(season, episode)` pairs the library holds.
    pub owned_episodes: BTreeSet<(u32, u32)>,
    /// The title and year the owned records were identified as, for a title with no title record.
    pub identified_as: Option<(String, Option<String>)>,
}

/// Everything the plan reads from the store.
#[derive(Debug, Clone, Default)]
pub(crate) struct SetupInputs {
    pub library: BTreeMap<(MediaType, u64), LibraryTitle>,
    pub titles: HashMap<(MediaType, u64), TitleRecord>,
    pub wanted: Vec<WantedRecord>,
}

/// One library title in the plan.
#[derive(Debug, Clone)]
pub(crate) struct PlannedRow {
    pub title: (MediaType, u64),
    pub suggestion: Suggestion,
    pub choice: RowChoice,
}

/// What confirming the draft now would write.
#[derive(Debug, Clone, Default)]
pub(crate) struct Plan {
    pub rows: Vec<PlannedRow>,
    pub entries: Vec<ListEntry>,
    pub leaving: Vec<(MediaType, u64)>,
    pub imdb_ids: Vec<(MediaType, u64, String)>,
    /// The watch state to write: the reading's, plus the mapped Trakt rows', for draft users only.
    pub watch: SetupWatch,
}

/// What the store holds that the plan reads: the library, the title records and the Trakt rows,
/// from one read ([`Store::setup_snapshot`]). Fails when that read fails, so nothing is planned
/// from a table read as empty.
pub(crate) async fn gather(store: &Store) -> Result<SetupInputs, AppError> {
    Ok(inputs_from(store.setup_snapshot().await?))
}

/// [`SetupInputs`] from the records of one read.
pub(crate) fn inputs_from(snapshot: SetupSnapshot) -> SetupInputs {
    let groups = crate::tasks::group_owned(&snapshot.owned);
    let titles: HashMap<(MediaType, u64), TitleRecord> = snapshot
        .titles
        .into_iter()
        .map(|(media_type, id, rec)| ((media_type, id), rec))
        .collect();
    // The name each owned title was identified as, for a title with no title record.
    let mut identified: HashMap<(MediaType, u64), (String, Option<String>)> = HashMap::new();
    for (_, rec) in snapshot.owned {
        let meta = rec.request.metadata;
        if meta.title.trim().is_empty() {
            continue;
        }
        identified
            .entry((meta.media_type.clone(), rec.request.tmdb_id))
            .or_insert((meta.title, meta.year));
    }
    let library = groups
        .into_iter()
        .map(|(title, group)| {
            let info = LibraryTitle {
                has_manual_copy: group.provenance.has_manual_entry(),
                owned_episodes: group
                    .owned_episodes
                    .iter()
                    .copied()
                    .filter(is_regular_episode)
                    .collect(),
                identified_as: identified.remove(&title),
            };
            (title, info)
        })
        .collect();
    SetupInputs {
        library,
        titles,
        wanted: snapshot.wanted,
    }
}

/// The mapped Trakt rows: each row whose Trakt name the draft gives to one of its users, with
/// that user's id.
fn mapped_rows<'a>(
    draft: &'a SetupDraft,
    wanted: &'a [WantedRecord],
) -> impl Iterator<Item = (&'a str, &'a WantedRecord)> {
    wanted.iter().filter_map(move |row| {
        let user = draft.trakt_map.get(&row.user)?.as_deref()?;
        draft.user(user).map(|u| (u.id.as_str(), row))
    })
}

/// The `(season, episode)` items a Trakt row says were watched. A row whose state does not match
/// its media type gives none.
fn trakt_watched(row: &WantedRecord) -> Vec<(u32, u32)> {
    match (&row.media_type, &row.watched_state) {
        (MediaType::Movie, WatchedState::Movie { watched: true }) => vec![MOVIE_ITEM],
        (
            MediaType::Show,
            WatchedState::Show {
                watched_episodes, ..
            },
        ) => watched_episodes.clone(),
        _ => Vec::new(),
    }
}

/// `watch` for the draft's users only, with each mapped Trakt row's watched movie or episodes added
/// as played items with no time. An item the reading already holds is left as it is, since
/// Jellyfin's report is the newer one.
fn with_trakt(draft: &SetupDraft, wanted: &[WantedRecord], watch: &SetupWatch) -> SetupWatch {
    let mut out: SetupWatch = watch
        .iter()
        .filter(|(user, _)| draft.user(user).is_some())
        .map(|(user, titles)| (user.clone(), titles.clone()))
        .collect();
    for (user, row) in mapped_rows(draft, wanted) {
        let items = trakt_watched(row);
        if items.is_empty() {
            continue;
        }
        let state = out
            .entry(user.to_string())
            .or_default()
            .entry((row.media_type.clone(), row.tmdb_id))
            .or_default();
        for (season, episode) in items {
            if state
                .items
                .iter()
                .any(|i| (i.season, i.episode) == (season, episode))
            {
                continue;
            }
            state.apply(ItemWatch {
                season,
                episode,
                played: true,
                position_secs: 0,
                last_played_at: None,
            });
        }
    }
    out
}

/// `watch` with every time at or after `now` lowered to `now - 1`, so no item the commit writes
/// counts as watched at the `counts_from = now` an entry may get.
fn before(mut watch: SetupWatch, now: u64) -> SetupWatch {
    let latest = now.saturating_sub(1);
    for titles in watch.values_mut() {
        for state in titles.values_mut() {
            for item in &mut state.items {
                if item.last_played_at.is_some_and(|at| at >= now) {
                    item.last_played_at = Some(latest);
                }
            }
        }
    }
    watch
}

/// Turn a draft, the library and a watch reading into what the confirmation writes.
///
/// A title in the library goes on exactly the lists of its row, or of its suggestion when the
/// draft has no valid row for it, and starts leaving only when that comes to no list. A mapped
/// Trakt row for a title outside the library becomes an entry for its user. An entry has origin
/// `Trakt` when its user's mapped Trakt list has the title, and `Setup` otherwise, and counts from
/// `now` when its user has already finished the title.
pub(crate) fn plan(draft: &SetupDraft, inputs: &SetupInputs, watch: &SetupWatch, now: u64) -> Plan {
    let watch = before(with_trakt(draft, &inputs.wanted, watch), now);
    let admin_id = draft.users.first().map_or("", |u| u.id.as_str());
    let state_of =
        |user: &str, title: &(MediaType, u64)| watch.get(user).and_then(|w| w.get(title));
    let mut trakt_listers: BTreeMap<(MediaType, u64), BTreeSet<&str>> = BTreeMap::new();
    for (user, row) in mapped_rows(draft, &inputs.wanted) {
        trakt_listers
            .entry((row.media_type.clone(), row.tmdb_id))
            .or_default()
            .insert(user);
    }
    let mut entries: BTreeMap<(String, MediaType, u64), ListEntry> = BTreeMap::new();
    let mut add = |user: &str, title: &(MediaType, u64), keep_forever: bool| {
        let (media_type, id) = title.clone();
        let done = counts_as_finished(state_of(user, title), &media_type, inputs.titles.get(title));
        let origin = if trakt_listers.get(title).is_some_and(|l| l.contains(user)) {
            EntryOrigin::Trakt
        } else {
            EntryOrigin::Setup
        };
        let mut entry = new_entry(user, media_type.clone(), id, origin, now, done);
        entry.keep_forever = keep_forever;
        entries
            .entry((user.to_string(), media_type, id))
            .or_insert(entry);
    };

    let mut rows = Vec::with_capacity(inputs.library.len());
    let mut leaving = Vec::new();
    for (title, info) in &inputs.library {
        // In draft order, so the table and the entries do not depend on how ids sort.
        let listers: Vec<String> = draft
            .users
            .iter()
            .filter(|u| {
                trakt_listers
                    .get(title)
                    .is_some_and(|l| l.contains(u.id.as_str()))
            })
            .map(|u| u.id.clone())
            .collect();
        // Every user who started the title is partway through it or has finished it.
        let mut part_way = Vec::new();
        let mut finished = Vec::new();
        for u in &draft.users {
            let state = state_of(&u.id, title);
            if !has_started(state) {
                continue;
            }
            if probably_finished(state, &title.0, inputs.titles.get(title)) {
                finished.push(u.id.clone());
            } else {
                part_way.push(u.id.clone());
            }
        }
        let suggestion = suggest(
            admin_id,
            &listers,
            &part_way,
            &finished,
            info.has_manual_copy,
        );
        let choice = match draft.rows.get(&title_key(&title.0, title.1)) {
            Some(row) if draft.row_is_valid(row) => {
                let mut lists: Vec<String> = Vec::new();
                for id in &row.lists {
                    if !lists.contains(id) {
                        lists.push(id.clone());
                    }
                }
                RowChoice {
                    lists,
                    keep_forever: row.keep_forever,
                }
            }
            _ => RowChoice {
                lists: suggestion.lists.clone(),
                keep_forever: suggestion.keep_forever,
            },
        };
        for user in &choice.lists {
            add(user, title, choice.keep_forever);
        }
        if choice.lists.is_empty() {
            leaving.push(title.clone());
        }
        rows.push(PlannedRow {
            title: title.clone(),
            suggestion,
            choice,
        });
    }
    for (user, row) in mapped_rows(draft, &inputs.wanted) {
        let title = (row.media_type.clone(), row.tmdb_id);
        if !inputs.library.contains_key(&title) {
            add(user, &title, false);
        }
    }
    let entries: Vec<ListEntry> = entries.into_values().collect();
    let listed: BTreeSet<(MediaType, u64)> = entries
        .iter()
        .map(|e| (e.media_type.clone(), e.tmdb_id))
        .collect();
    leaving.retain(|t| !listed.contains(t));

    let mut imdb_ids: Vec<(MediaType, u64, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for row in &inputs.wanted {
        let Some(imdb) = row
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|i| !i.is_empty())
        else {
            continue;
        };
        if seen.insert((row.media_type.clone(), row.tmdb_id)) {
            imdb_ids.push((row.media_type.clone(), row.tmdb_id, imdb.to_string()));
        }
    }

    Plan {
        rows,
        entries,
        leaving,
        imdb_ids,
        watch,
    }
}

/// The watch reading the library step and the confirmation share: for every draft user with a
/// Jellyfin link, what Jellyfin reports now, plus each mapped Trakt row's watched movie or episodes.
/// Fails as a whole when any linked user's read fails, or when a user is linked and Jellyfin is not
/// configured.
pub async fn read_watch(
    jellyfin: Option<&JellyfinClient>,
    draft: &SetupDraft,
    wanted: &[WantedRecord],
    now: u64,
) -> Result<SetupWatch, AppError> {
    let mut watch = SetupWatch::new();
    for user in &draft.users {
        let Some((jellyfin_id, _)) = &user.jellyfin else {
            continue;
        };
        let Some(client) = jellyfin else {
            return Err(AppError::Config(
                "a setup user is linked to Jellyfin, and Jellyfin is not configured".into(),
            ));
        };
        let items = client.user_items(jellyfin_id).await?;
        // An undated play is stamped one second before the reading. Stamped at `now`, it would
        // count as watched at the `counts_from = now` its entry gets, and the first list
        // maintenance would take the entry off as finished.
        let stamp = now.saturating_sub(1);
        let updates = updates_for(&items, client.mount_path(), &HashMap::new(), Some(stamp));
        let titles = watch.entry(user.id.clone()).or_default();
        for u in updates {
            titles
                .entry((u.media_type, u.tmdb_id))
                .or_default()
                .apply(u.item);
        }
        titles.retain(|_, w| !w.items.is_empty());
    }
    Ok(with_trakt(draft, wanted, &watch))
}

/// The shows of `library_shows` that some user in `watch` has watched a regular episode of: the
/// ones whose title record decides whether their entries count from setup.
pub(crate) fn watched_shows(
    library_shows: &BTreeSet<u64>,
    watch: &SetupWatch,
) -> Vec<(MediaType, u64)> {
    library_shows
        .iter()
        .filter(|id| {
            watch.values().any(|titles| {
                titles
                    .get(&(MediaType::Show, **id))
                    .is_some_and(|w| w.watched(None).iter().any(is_regular_episode))
            })
        })
        .map(|id| (MediaType::Show, *id))
        .collect()
}

/// The name and year of a title in the library: its title record's, else what its owned copies
/// were identified as, else the name of a title whose name is not known
/// ([`crate::titles::UNKNOWN_TITLE`]).
fn name_of(inputs: &SetupInputs, title: &(MediaType, u64)) -> (String, Option<String>) {
    match inputs.titles.get(title) {
        Some(rec) if !rec.title.trim().is_empty() => (rec.title.clone(), rec.year.clone()),
        _ => inputs
            .library
            .get(title)
            .and_then(|l| l.identified_as.clone())
            .unwrap_or_else(|| (crate::titles::UNKNOWN_TITLE.to_string(), None)),
    }
}

/// The order of setup's tables and of the finished titles page: by title, then year, type and id.
pub(crate) fn table_order(
    title: &str,
    year: &Option<String>,
    media_type: &MediaType,
    tmdb_id: u64,
) -> (String, Option<String>, MediaType, u64) {
    (
        title.to_lowercase(),
        year.clone(),
        media_type.clone(),
        tmdb_id,
    )
}

/// `watch` is each draft user's state: what Jellyfin reports now, plus the mapped Trakt rows.
pub async fn library_rows(
    store: &Store,
    draft: &SetupDraft,
    watch: &SetupWatch,
) -> Result<Vec<LibraryRow>, AppError> {
    let inputs = gather(store).await?;
    let planned = plan(draft, &inputs, watch, crate::now_unix_secs());
    Ok(library_rows_of(&inputs, &planned))
}

/// [`library_rows`] and [`finished_rows`] from one read of the store and one plan, so the library
/// step's table and what it says of the finished titles screen come from the same reading.
pub async fn library_and_finished_rows(
    store: &Store,
    draft: &SetupDraft,
    watch: &SetupWatch,
) -> Result<(Vec<LibraryRow>, Vec<FinishedRow>), AppError> {
    let inputs = gather(store).await?;
    let planned = plan(draft, &inputs, watch, crate::now_unix_secs());
    Ok((
        library_rows_of(&inputs, &planned),
        finished_rows_of(draft, &inputs, &planned),
    ))
}

/// The library table's rows of `planned`, named from `inputs` and sorted.
fn library_rows_of(inputs: &SetupInputs, planned: &Plan) -> Vec<LibraryRow> {
    let mut rows: Vec<LibraryRow> = planned
        .rows
        .iter()
        .map(|r| {
            let (title, year) = name_of(inputs, &r.title);
            LibraryRow {
                media_type: r.title.0.clone(),
                tmdb_id: r.title.1,
                title,
                year,
                suggestion: r.suggestion.clone(),
                choice: r.choice.clone(),
            }
        })
        .collect();
    rows.sort_by_cached_key(|r| table_order(&r.title, &r.year, &r.media_type, r.tmdb_id));
    rows
}

/// A title in the library that the "Finished titles" screen offers, drawn from the draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedRow {
    pub media_type: MediaType,
    pub tmdb_id: u64,
    pub title: String,
    pub year: Option<String>,
    /// The ids of the users whose lists the library table chose for it, in draft order.
    pub listers: Vec<String>,
}

/// The titles in the library that the "Finished titles" screen offers, sorted as the library table
/// is: those [`crate::watchlist::offered_as_finished`] passes over the entries the confirmation
/// would make now. The listers are the lists the table chose for each title, "keep forever" is its
/// row's mark, every entry is made at setup, the watch state is `watch` with the mapped Trakt rows
/// as the plan reads it, and the users are the draft's. Fails when the read the plan makes fails.
pub async fn finished_rows(
    store: &Store,
    draft: &SetupDraft,
    watch: &SetupWatch,
) -> Result<Vec<FinishedRow>, AppError> {
    let inputs = gather(store).await?;
    let planned = plan(draft, &inputs, watch, crate::now_unix_secs());
    Ok(finished_rows_of(draft, &inputs, &planned))
}

/// The rows of `planned` the "Finished titles" screen offers, named from `inputs` and sorted
/// ([`finished_rows`]).
fn finished_rows_of(draft: &SetupDraft, inputs: &SetupInputs, planned: &Plan) -> Vec<FinishedRow> {
    let users: Vec<&str> = draft.users.iter().map(|u| u.id.as_str()).collect();
    let mut entries: BTreeMap<(MediaType, u64), Vec<&ListEntry>> = BTreeMap::new();
    for e in &planned.entries {
        entries
            .entry((e.media_type.clone(), e.tmdb_id))
            .or_default()
            .push(e);
    }
    let mut rows: Vec<FinishedRow> = planned
        .rows
        .iter()
        .filter(|r| {
            offered_as_finished(
                &r.title,
                entries.get(&r.title).map(Vec::as_slice).unwrap_or_default(),
                |user| planned.watch.get(user).and_then(|w| w.get(&r.title)),
                inputs.titles.get(&r.title),
                &users,
            )
        })
        .map(|r| {
            let (title, year) = name_of(inputs, &r.title);
            FinishedRow {
                media_type: r.title.0.clone(),
                tmdb_id: r.title.1,
                title,
                year,
                listers: r.choice.lists.clone(),
            }
        })
        .collect();
    rows.sort_by_cached_key(|r| table_order(&r.title, &r.year, &r.media_type, r.tmdb_id));
    rows
}

/// What confirming now would do, for the confirmation page.
pub async fn summarise(
    store: &Store,
    draft: &SetupDraft,
    watch: &SetupWatch,
    now: u64,
    removal_delay_secs: u64,
) -> Result<SetupSummary, AppError> {
    let inputs = gather(store).await?;
    Ok(summary_of(
        &plan(draft, &inputs, watch, now),
        &inputs,
        now,
        removal_delay_secs,
    ))
}

/// Count what a plan lists, leaves and fetches.
///
/// A listed movie the library does not hold is fetched. A listed show is fetched up to its
/// `episode_count` regular episodes, less those the library holds and those every lister has
/// watched (counting from their entry's `counts_from`), never below zero; one with episodes to
/// fetch counts in `shows_to_fetch`, and so does one whose count is unknown.
fn summary_of(
    plan: &Plan,
    inputs: &SetupInputs,
    now: u64,
    removal_delay_secs: u64,
) -> SetupSummary {
    let mut by_title: BTreeMap<(MediaType, u64), Vec<&ListEntry>> = BTreeMap::new();
    for e in &plan.entries {
        by_title
            .entry((e.media_type.clone(), e.tmdb_id))
            .or_default()
            .push(e);
    }
    let mut summary = SetupSummary {
        on_a_list: inputs
            .library
            .keys()
            .filter(|t| by_title.contains_key(*t))
            .count(),
        leaving: plan.leaving.len(),
        leaving_on: now.saturating_add(removal_delay_secs),
        movies_to_fetch: 0,
        shows_to_fetch: 0,
        episodes_to_fetch: 0,
    };
    for (title, listers) in &by_title {
        let owned = inputs.library.get(title);
        match title.0 {
            MediaType::Movie => {
                if owned.is_none() {
                    summary.movies_to_fetch += 1;
                }
            }
            MediaType::Show => {
                let Some(count) = inputs.titles.get(title).and_then(|r| r.episode_count) else {
                    summary.shows_to_fetch += 1;
                    continue;
                };
                let mut covered: BTreeSet<(u32, u32)> =
                    owned.map(|l| l.owned_episodes.clone()).unwrap_or_default();
                let mut watched_by_all: Option<BTreeSet<(u32, u32)>> = None;
                for e in listers {
                    let watched: BTreeSet<(u32, u32)> = plan
                        .watch
                        .get(&e.user_id)
                        .and_then(|w| w.get(title))
                        .map(|w| w.watched(e.counts_from))
                        .unwrap_or_default()
                        .into_iter()
                        .filter(is_regular_episode)
                        .collect();
                    watched_by_all = Some(match watched_by_all {
                        None => watched,
                        Some(all) => all.intersection(&watched).copied().collect(),
                    });
                }
                covered.extend(watched_by_all.unwrap_or_default());
                let to_fetch = usize::try_from(count)
                    .unwrap_or(usize::MAX)
                    .saturating_sub(covered.len());
                if to_fetch > 0 {
                    summary.shows_to_fetch += 1;
                    summary.episodes_to_fetch += to_fetch;
                }
            }
        }
    }
    summary
}

/// Ok(false), with nothing changed, when setup was already finished.
///
/// The commit is computed from the library as it is now, and written in one transaction
/// ([`Store::commit_setup`]). It fails, writing nothing, when the draft's first user is not an
/// admin with a local password.
pub async fn confirm(
    store: &Store,
    draft: &SetupDraft,
    watch: &SetupWatch,
    now: u64,
) -> Result<bool, AppError> {
    if store.setup_finished_at().await.is_some() {
        return Ok(false);
    }
    let Some(admin) = draft
        .users
        .first()
        .filter(|u| u.role == Role::Admin && u.password_hash.is_some())
    else {
        return Err(AppError::Config(
            "setup's first user must be an admin with a local password".into(),
        ));
    };
    let inputs = gather(store).await?;
    let plan = plan(draft, &inputs, watch, now);
    let users = draft
        .users
        .iter()
        .map(|u| UserRecord {
            id: u.id.clone(),
            name: u.name.clone(),
            role: u.role,
            password_hash: u.password_hash.clone(),
            jellyfin_user_id: u.jellyfin.as_ref().map(|(id, _)| id.clone()),
            jellyfin_username: u.jellyfin.as_ref().map(|(_, name)| name.clone()),
            created_at: now,
            tracking_since: u.jellyfin.as_ref().map(|_| now),
            credentials_version: 0,
        })
        .collect();
    let mut watch_updates = Vec::new();
    for (user, titles) in &plan.watch {
        for ((media_type, tmdb_id), state) in titles {
            for item in &state.items {
                watch_updates.push((
                    user.clone(),
                    WatchUpdate {
                        media_type: media_type.clone(),
                        tmdb_id: *tmdb_id,
                        item: item.clone(),
                    },
                ));
            }
        }
    }
    let commit = SetupCommit {
        users,
        entries: plan.entries,
        watch: watch_updates,
        imdb_ids: plan.imdb_ids,
        leaving: plan.leaving,
        direct_add_user: admin.id.clone(),
        webhook_secret: crate::auth::new_token(),
        now,
    };
    let (entries, leaving) = (commit.entries.len(), commit.leaving.len());
    let wrote = store.commit_setup(commit).await?;
    if wrote {
        info!(
            "Setup finished: {} user(s), {entries} list entr{}, {leaving} title(s) leaving",
            draft.users.len(),
            if entries == 1 { "y" } else { "ies" }
        );
    }
    Ok(wrote)
}

/// Owned records and draft users for the tests of setup and of its pages.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{DraftUser, SetupDraft, SetupStep};
    use crate::scraper::MediaKind;
    use crate::store::{AcquireRequest, OwnedRecord, OwnedStatus, Provenance, Store, TraktTokens};
    use crate::users::Role;
    use crate::vfs::{MediaMetadata, MediaType};

    /// The admin's id in the test drafts.
    pub(crate) const ADMIN: &str = "a0a0a0a0a0a0a0a0";
    /// A password hash in the PHC form; nothing verifies it.
    pub(crate) const HASH: &str = "$argon2id$v=19$m=8,t=1,p=1$c2FsdHNhbHQ$aGFzaGhhc2g";

    pub(crate) fn admin() -> DraftUser {
        DraftUser {
            id: ADMIN.into(),
            name: "Sam".into(),
            role: Role::Admin,
            password_hash: Some(HASH.into()),
            jellyfin: None,
        }
    }

    pub(crate) fn user(id: &str, name: &str) -> DraftUser {
        DraftUser {
            id: id.into(),
            name: name.into(),
            role: Role::User,
            password_hash: Some(HASH.into()),
            jellyfin: None,
        }
    }

    /// A draft at the confirm step with `users`, whose connections and settings screens were sent.
    pub(crate) fn draft(users: Vec<DraftUser>) -> SetupDraft {
        SetupDraft {
            step: SetupStep::Confirm,
            users,
            connections_done: true,
            settings_done: true,
            ..Default::default()
        }
    }

    /// An owned record of a title, identified as "Owned <id>" (2001).
    pub(crate) fn owned(
        media_type: MediaType,
        tmdb_id: u64,
        provenance: Provenance,
    ) -> OwnedRecord {
        let kind = match media_type {
            MediaType::Movie => MediaKind::Movie,
            MediaType::Show => MediaKind::Series,
        };
        OwnedRecord {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id,
                kind,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: format!("Owned {tmdb_id}"),
                    year: Some("2001".into()),
                    media_type,
                    external_id: Some(format!("tmdb:{tmdb_id}")),
                },
            },
            provenance,
            added_at: 0,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        }
    }

    /// The provenance of an account-mirror record: empty.
    pub(crate) fn mirror() -> Provenance {
        Provenance { entries: vec![] }
    }

    fn hash_of(media_type: &MediaType, tmdb_id: u64) -> String {
        let show = if *media_type == MediaType::Show {
            1u64 << 32
        } else {
            0
        };
        format!("{:040x}", show + tmdb_id)
    }

    /// Put a title in the library: one account-mirror copy.
    pub(crate) async fn own(store: &Store, media_type: MediaType, tmdb_id: u64) {
        store
            .put_owned(
                hash_of(&media_type, tmdb_id),
                owned(media_type, tmdb_id, mirror()),
            )
            .await
            .unwrap();
    }

    /// Put a show in the library with one copy that supplies `provides`.
    pub(crate) async fn own_show(store: &Store, tmdb_id: u64, provides: Vec<(u32, u32)>) {
        let mut rec = owned(MediaType::Show, tmdb_id, mirror());
        rec.provides = provides;
        store
            .put_owned(hash_of(&MediaType::Show, tmdb_id), rec)
            .await
            .unwrap();
    }

    /// A stored Trakt name's tokens row.
    pub(crate) fn tokens(username: &str) -> TraktTokens {
        TraktTokens {
            access: "access".into(),
            refresh: "refresh".into(),
            expires_at: 0,
            username: username.into(),
            needs_reenrolment: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::store::{WantedSources, WatchedState};
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::tmdb_client::ShowStatus;
    use crate::watch_state::ItemWatch;
    use crate::watchlist::EntryOrigin;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn row(lists: &[&str], keep_forever: bool) -> RowChoice {
        RowChoice {
            lists: ids(lists),
            keep_forever,
        }
    }

    fn key(media_type: MediaType, tmdb_id: u64) -> String {
        crate::store::title_key(&media_type, tmdb_id)
    }

    async fn put_title(
        store: &Store,
        media_type: MediaType,
        tmdb_id: u64,
        episode_count: Option<u32>,
        status: Option<ShowStatus>,
    ) {
        store
            .put_title(
                media_type,
                tmdb_id,
                TitleRecord {
                    title: format!("Title {tmdb_id}"),
                    year: Some("2010".into()),
                    status,
                    overview: String::new(),
                    poster_path: None,
                    imdb_id: None,
                    episode_count,
                    fetched_at: 5,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    fn played(season: u32, episode: u32, at: Option<u64>) -> ItemWatch {
        ItemWatch {
            season,
            episode,
            played: true,
            position_secs: 0,
            last_played_at: at,
        }
    }

    fn state(items: Vec<ItemWatch>) -> TitleWatch {
        let mut w = TitleWatch::default();
        for i in items {
            w.apply(i);
        }
        w
    }

    /// A reading where `user` has `items` for one title.
    fn watching(user: &str, title: (MediaType, u64), items: Vec<ItemWatch>) -> SetupWatch {
        let mut watch = SetupWatch::new();
        add_watch(&mut watch, user, title, items);
        watch
    }

    fn add_watch(
        watch: &mut SetupWatch,
        user: &str,
        title: (MediaType, u64),
        items: Vec<ItemWatch>,
    ) {
        watch
            .entry(user.to_string())
            .or_default()
            .insert(title, state(items));
    }

    fn wanted_movie(slug: &str, tmdb_id: u64, watched: bool, imdb: Option<&str>) -> WantedRecord {
        WantedRecord {
            user: slug.into(),
            tmdb_id,
            media_type: MediaType::Movie,
            sources: WantedSources {
                watchlist: true,
                in_progress: false,
            },
            watched_state: WatchedState::Movie { watched },
            show_status: None,
            imdb_id: imdb.map(str::to_string),
        }
    }

    fn wanted_show(
        slug: &str,
        tmdb_id: u64,
        watched: Vec<(u32, u32)>,
        imdb: Option<&str>,
    ) -> WantedRecord {
        WantedRecord {
            user: slug.into(),
            tmdb_id,
            media_type: MediaType::Show,
            sources: WantedSources {
                watchlist: false,
                in_progress: true,
            },
            watched_state: WatchedState::Show {
                watched_episodes: watched,
                trakt_behind: true,
            },
            show_status: Some(ShowStatus::Returning),
            imdb_id: imdb.map(str::to_string),
        }
    }

    async fn entry_for(
        store: &Store,
        user: &str,
        media_type: MediaType,
        tmdb_id: u64,
    ) -> ListEntry {
        store
            .all_list_entries()
            .await
            .into_iter()
            .find(|e| e.user_id == user && e.media_type == media_type && e.tmdb_id == tmdb_id)
            .unwrap_or_else(|| panic!("no entry for {user} on {media_type:?} {tmdb_id}"))
    }

    fn titles_of(entries: &[ListEntry]) -> BTreeSet<(MediaType, u64)> {
        entries
            .iter()
            .map(|e| (e.media_type.clone(), e.tmdb_id))
            .collect()
    }

    // ── suggestions ──────────────────────────────────────────────────────────

    #[test]
    fn the_suggestion_table() {
        let s = |trakt: &[&str], part: &[&str], finished: &[&str], manual| {
            suggest("admin", &ids(trakt), &ids(part), &ids(finished), manual)
        };
        assert_eq!(
            s(&["u2"], &["u3"], &["u4"], false),
            Suggestion {
                known: Known::OnTraktList,
                lists: ids(&["u2"]),
                keep_forever: false
            }
        );
        assert_eq!(
            s(&[], &["u3"], &["u4"], false),
            Suggestion {
                known: Known::PartWay,
                lists: ids(&["u3"]),
                keep_forever: false
            }
        );
        assert_eq!(
            s(&[], &[], &[], false),
            Suggestion {
                known: Known::NobodyStarted,
                lists: ids(&["admin"]),
                keep_forever: false
            }
        );
        assert_eq!(
            s(&[], &[], &["u4", "u5"], false),
            Suggestion {
                known: Known::AllFinished,
                lists: ids(&["u4", "u5"]),
                keep_forever: false
            }
        );
        assert!(s(&[], &[], &[], true).keep_forever);
        assert!(s(&[], &[], &["u4"], true).keep_forever);
    }

    // ── the plan ─────────────────────────────────────────────────────────────

    #[test]
    fn a_title_with_a_manual_copy_is_suggested_kept_forever_and_the_entry_keeps_it() {
        let mut inputs = SetupInputs::default();
        inputs.library.insert(
            (MediaType::Movie, 1),
            LibraryTitle {
                has_manual_copy: true,
                ..Default::default()
            },
        );
        let p = plan(&draft(vec![admin()]), &inputs, &SetupWatch::new(), 1000);
        assert_eq!(p.rows[0].suggestion.known, Known::NobodyStarted);
        assert!(p.rows[0].suggestion.keep_forever);
        assert_eq!(p.entries.len(), 1);
        assert!(p.entries[0].keep_forever && p.entries[0].user_id == ADMIN);
    }

    // Notes ruling 8
    #[test]
    fn keep_forever_on_a_row_marks_every_entry_that_row_creates() {
        let mut inputs = SetupInputs::default();
        inputs
            .library
            .insert((MediaType::Movie, 1), LibraryTitle::default());
        let mut d = draft(vec![admin(), user("u1", "Jo")]);
        d.rows
            .insert(key(MediaType::Movie, 1), row(&[ADMIN, "u1"], true));
        let p = plan(&d, &inputs, &SetupWatch::new(), 1000);
        assert_eq!(p.entries.len(), 2);
        assert!(p
            .entries
            .iter()
            .all(|e| e.keep_forever && e.origin == EntryOrigin::Setup));
    }

    // Notes ruling 9
    #[test]
    fn started_partway_and_finished_come_from_each_users_state() {
        let mut inputs = SetupInputs::default();
        for id in [1, 2, 3] {
            inputs
                .library
                .insert((MediaType::Movie, id), LibraryTitle::default());
        }
        inputs
            .library
            .insert((MediaType::Show, 4), LibraryTitle::default());
        inputs.titles.insert(
            (MediaType::Show, 4),
            TitleRecord {
                title: "Four".into(),
                year: None,
                status: Some(ShowStatus::Ended),
                overview: String::new(),
                poster_path: None,
                imdb_id: None,
                episode_count: Some(2),
                fetched_at: 1,
                ..Default::default()
            },
        );
        let d = draft(vec![admin(), user("u1", "Jo")]);
        let mut watch = SetupWatch::new();
        // Movie 1: Jo has a resume position, so Jo is partway through it.
        let mut resume = played(0, 0, Some(10));
        resume.position_secs = 600;
        add_watch(&mut watch, "u1", (MediaType::Movie, 1), vec![resume]);
        // Movie 2: Jo has played it.
        add_watch(
            &mut watch,
            "u1",
            (MediaType::Movie, 2),
            vec![played(0, 0, Some(10))],
        );
        // Show 4: Jo has watched both regular episodes of an ended show, and a special.
        add_watch(
            &mut watch,
            "u1",
            (MediaType::Show, 4),
            vec![
                played(0, 1, Some(9)),
                played(1, 1, Some(10)),
                played(1, 2, Some(11)),
            ],
        );
        let p = plan(&d, &inputs, &watch, 1000);
        let known = |t: (MediaType, u64)| {
            let r = p.rows.iter().find(|r| r.title == t).unwrap();
            (r.suggestion.known, r.suggestion.lists.clone())
        };
        assert_eq!(known((MediaType::Movie, 1)), (Known::PartWay, ids(&["u1"])));
        // Jo finished movie 2 and show 4, so they go on Jo's list, not the admin's.
        assert_eq!(
            known((MediaType::Movie, 2)),
            (Known::AllFinished, ids(&["u1"]))
        );
        assert_eq!(
            known((MediaType::Movie, 3)),
            (Known::NobodyStarted, ids(&[ADMIN]))
        );
        assert_eq!(
            known((MediaType::Show, 4)),
            (Known::AllFinished, ids(&["u1"]))
        );
        // The same test of finished decides `counts_from`: Jo's entries for the titles Jo
        // finished count from now, and no other entry does.
        let counted: Vec<(&str, u64, Option<u64>)> = p
            .entries
            .iter()
            .map(|e| (e.user_id.as_str(), e.tmdb_id, e.counts_from))
            .collect();
        assert_eq!(
            counted,
            vec![
                (ADMIN, 3, None),
                ("u1", 1, None),
                ("u1", 2, Some(1000)),
                ("u1", 4, Some(1000)),
            ]
        );
        // A finished title that its row gives to the admin, who has not finished it, does not.
        let mut d = d;
        d.rows
            .insert(key(MediaType::Movie, 2), row(&[ADMIN], false));
        let p = plan(&d, &inputs, &watch, 1000);
        let movie_2: Vec<(&str, Option<u64>)> = p
            .entries
            .iter()
            .filter(|e| (e.media_type.clone(), e.tmdb_id) == (MediaType::Movie, 2))
            .map(|e| (e.user_id.as_str(), e.counts_from))
            .collect();
        assert_eq!(movie_2, vec![(ADMIN, None)], "the row's list alone");
    }

    // Notes ruling 6
    #[test]
    fn a_library_title_goes_on_exactly_its_rows_lists_and_trakt_marks_only_the_trakt_users_entry() {
        let mut inputs = SetupInputs::default();
        inputs
            .library
            .insert((MediaType::Movie, 1), LibraryTitle::default());
        inputs.wanted = vec![wanted_movie("jo-trakt", 1, false, None)];
        let mut d = draft(vec![admin(), user("u1", "Jo"), user("u2", "Kim")]);
        d.trakt_map.insert("jo-trakt".into(), Some("u1".into()));
        // With no row, the Trakt lister's list is the suggestion.
        let p = plan(&d, &inputs, &SetupWatch::new(), 1000);
        assert_eq!(p.rows[0].suggestion.known, Known::OnTraktList);
        assert_eq!(
            p.entries
                .iter()
                .map(|e| (e.user_id.as_str(), e.origin))
                .collect::<Vec<_>>(),
            vec![("u1", EntryOrigin::Trakt)]
        );
        // A row decides, and only the user whose Trakt list has the title gets origin Trakt.
        d.rows
            .insert(key(MediaType::Movie, 1), row(&[ADMIN, "u1"], false));
        let p = plan(&d, &inputs, &SetupWatch::new(), 1000);
        let mut got: Vec<_> = p
            .entries
            .iter()
            .map(|e| (e.user_id.as_str(), e.origin))
            .collect();
        got.sort_by_key(|(u, _)| *u);
        assert_eq!(
            got,
            vec![(ADMIN, EntryOrigin::Setup), ("u1", EntryOrigin::Trakt)]
        );
        // A row without the Trakt user leaves them off.
        d.rows.insert(key(MediaType::Movie, 1), row(&["u2"], false));
        let p = plan(&d, &inputs, &SetupWatch::new(), 1000);
        assert_eq!(
            p.entries
                .iter()
                .map(|e| (e.user_id.as_str(), e.origin))
                .collect::<Vec<_>>(),
            vec![("u2", EntryOrigin::Setup)]
        );
    }

    // Notes ruling 7
    #[test]
    fn a_row_naming_a_user_the_draft_no_longer_has_falls_back_to_its_suggestion() {
        let mut inputs = SetupInputs::default();
        inputs
            .library
            .insert((MediaType::Movie, 1), LibraryTitle::default());
        inputs
            .library
            .insert((MediaType::Movie, 2), LibraryTitle::default());
        let mut d = draft(vec![admin(), user("u1", "Jo")]);
        d.rows
            .insert(key(MediaType::Movie, 1), row(&["gone"], false));
        d.rows
            .insert(key(MediaType::Movie, 2), row(&["u1", "gone"], false));
        let p = plan(&d, &inputs, &SetupWatch::new(), 1000);
        assert!(p.leaving.is_empty(), "{:?}", p.leaving);
        assert_eq!(p.entries.len(), 2);
        assert!(
            p.entries.iter().all(|e| e.user_id == ADMIN),
            "{:?}",
            p.entries
        );
        assert!(p.rows.iter().all(|r| r.choice.lists == ids(&[ADMIN])));
    }

    // Notes ruling 7
    #[test]
    fn removing_a_draft_user_clears_their_rows_and_trakt_names_and_never_the_first_user() {
        let mut d = draft(vec![admin(), user("u1", "Jo"), user("u2", "Kim")]);
        d.rows.insert(key(MediaType::Movie, 1), row(&["u1"], true));
        d.rows
            .insert(key(MediaType::Movie, 2), row(&[ADMIN, "u1"], false));
        d.rows.insert(key(MediaType::Movie, 3), row(&[], false));
        d.trakt_map.insert("jo-trakt".into(), Some("u1".into()));
        d.trakt_map.insert("kim-trakt".into(), Some("u2".into()));
        assert!(!d.remove_user(ADMIN), "the first user stays");
        assert!(!d.remove_user("nobody"));
        assert!(d.remove_user("u1"));
        assert_eq!(
            d.users.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(),
            vec![ADMIN, "u2"]
        );
        assert!(
            !d.rows.contains_key(&key(MediaType::Movie, 1)),
            "a row left empty takes the suggestion"
        );
        assert_eq!(d.rows[&key(MediaType::Movie, 2)], row(&[ADMIN], false));
        assert_eq!(
            d.rows[&key(MediaType::Movie, 3)],
            row(&[], false),
            "a row the admin set to no list stays"
        );
        assert_eq!(d.trakt_map["jo-trakt"], None);
        assert_eq!(d.trakt_map["kim-trakt"], Some("u2".into()));
    }

    #[test]
    fn a_trakt_row_for_a_title_outside_the_library_becomes_an_entry_and_its_watched_items_state() {
        let inputs = SetupInputs {
            wanted: vec![
                wanted_movie("jo-trakt", 10, true, Some("tt10")),
                wanted_show("jo-trakt", 11, vec![(1, 1), (1, 2)], None),
                wanted_movie("skip-trakt", 12, false, Some("tt12")),
            ],
            ..Default::default()
        };
        let mut d = draft(vec![admin(), user("u1", "Jo")]);
        d.trakt_map.insert("jo-trakt".into(), Some("u1".into()));
        d.trakt_map.insert("skip-trakt".into(), None);
        // Jellyfin already reports episode (1, 2) with a time; the Trakt row does not replace it.
        let watch = watching("u1", (MediaType::Show, 11), vec![played(1, 2, Some(77))]);
        let p = plan(&d, &inputs, &watch, 1000);
        assert_eq!(
            titles_of(&p.entries),
            BTreeSet::from([(MediaType::Movie, 10), (MediaType::Show, 11)])
        );
        assert!(p
            .entries
            .iter()
            .all(|e| e.origin == EntryOrigin::Trakt && e.user_id == "u1"));
        let movie = p.entries.iter().find(|e| e.tmdb_id == 10).unwrap();
        assert_eq!(
            movie.counts_from,
            Some(1000),
            "a watched movie counts from setup"
        );
        assert!(p.leaving.is_empty());
        let jo = &p.watch["u1"];
        assert_eq!(jo[&(MediaType::Movie, 10)].items, vec![played(0, 0, None)]);
        assert_eq!(
            jo[&(MediaType::Show, 11)].items,
            vec![played(1, 1, None), played(1, 2, Some(77))]
        );
        assert_eq!(
            p.imdb_ids,
            vec![
                (MediaType::Movie, 10, "tt10".into()),
                (MediaType::Movie, 12, "tt12".into())
            ]
        );
    }

    // Fix round 1, finding 1
    #[test]
    fn no_watch_item_the_commit_writes_is_at_or_after_its_time() {
        let mut inputs = SetupInputs::default();
        for id in [1, 2, 3] {
            inputs
                .library
                .insert((MediaType::Movie, id), LibraryTitle::default());
        }
        let mut watch = SetupWatch::new();
        add_watch(
            &mut watch,
            ADMIN,
            (MediaType::Movie, 1),
            vec![played(0, 0, Some(1000))],
        );
        add_watch(
            &mut watch,
            ADMIN,
            (MediaType::Movie, 2),
            vec![played(0, 0, Some(1500))],
        );
        add_watch(
            &mut watch,
            ADMIN,
            (MediaType::Movie, 3),
            vec![played(0, 0, Some(998))],
        );
        let p = plan(&draft(vec![admin()]), &inputs, &watch, 1000);
        let times: Vec<Option<u64>> = [1, 2, 3]
            .iter()
            .map(|id| p.watch[ADMIN][&(MediaType::Movie, *id)].items[0].last_played_at)
            .collect();
        assert_eq!(times, vec![Some(999), Some(999), Some(998)]);
        assert!(p.entries.iter().all(|e| e.counts_from == Some(1000)));
    }

    // Fix round 1, finding 2
    #[test]
    fn a_show_setup_cannot_judge_counts_from_setup_for_a_user_who_watched_a_regular_episode() {
        let mut inputs = SetupInputs::default();
        for id in [1, 2, 3, 4] {
            inputs
                .library
                .insert((MediaType::Show, id), LibraryTitle::default());
        }
        let record = |status: Option<ShowStatus>, episode_count: Option<u32>| TitleRecord {
            title: "Show".into(),
            year: None,
            status,
            overview: String::new(),
            poster_path: None,
            imdb_id: None,
            episode_count,
            fetched_at: 1,
            ..Default::default()
        };
        // Show 1 has no record, show 2 no status, show 3 no episode count, show 4 a zero count.
        inputs
            .titles
            .insert((MediaType::Show, 2), record(None, Some(5)));
        inputs
            .titles
            .insert((MediaType::Show, 3), record(Some(ShowStatus::Ended), None));
        inputs.titles.insert(
            (MediaType::Show, 4),
            record(Some(ShowStatus::Ended), Some(0)),
        );
        let mut watch = SetupWatch::new();
        for id in [1, 2, 3, 4] {
            add_watch(
                &mut watch,
                ADMIN,
                (MediaType::Show, id),
                vec![played(1, 1, Some(10))],
            );
        }
        // Jo has watched only a special of show 1.
        add_watch(
            &mut watch,
            "u1",
            (MediaType::Show, 1),
            vec![played(0, 1, Some(10))],
        );
        let mut d = draft(vec![admin(), user("u1", "Jo")]);
        d.rows
            .insert(key(MediaType::Show, 1), row(&[ADMIN, "u1"], false));
        let p = plan(&d, &inputs, &watch, 1000);
        for id in [1, 2, 3, 4] {
            let sam = p
                .entries
                .iter()
                .find(|e| e.user_id == ADMIN && e.tmdb_id == id)
                .unwrap();
            assert_eq!(sam.counts_from, Some(1000), "show {id}");
            let row = p
                .rows
                .iter()
                .find(|r| r.title == (MediaType::Show, id))
                .unwrap();
            assert_eq!(
                row.suggestion.known,
                Known::PartWay,
                "show {id} keeps the estimate"
            );
        }
        let jo = p.entries.iter().find(|e| e.user_id == "u1").unwrap();
        assert_eq!(
            jo.counts_from, None,
            "a special alone is no regular episode"
        );
    }

    // ── confirm, against a store ─────────────────────────────────────────────

    // Review Focus 3
    #[tokio::test]
    async fn confirming_twice_changes_nothing_the_second_time() {
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 1).await;
        own(&store, MediaType::Movie, 2).await;
        let mut draft = draft(vec![admin(), user("u1", "Jo")]);
        draft.rows.insert(key(MediaType::Movie, 2), row(&[], false));
        let watch = SetupWatch::new();
        assert!(confirm(&store, &draft, &watch, 1000).await.unwrap());
        let before = (
            store.all_users().await,
            store.all_list_entries().await,
            store.all_leaving().await,
        );
        assert_eq!(before.0.len(), 2);
        assert_eq!(before.1.len(), 1);
        assert_eq!(before.2, vec![(MediaType::Movie, 2, 1000)]);
        // The second confirmation has another title on no list; it must not apply.
        draft.rows.insert(key(MediaType::Movie, 1), row(&[], false));
        assert!(!confirm(&store, &draft, &watch, 2000).await.unwrap());
        assert_eq!(
            (
                store.all_users().await,
                store.all_list_entries().await,
                store.all_leaving().await
            ),
            before
        );
        assert_eq!(store.setup_finished_at().await, Some(1000));
    }

    // Notes ruling 13
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_confirmations_that_arrive_together_write_once() {
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 1).await;
        let d = draft(vec![admin()]);
        let attempts: Vec<_> = (0..4)
            .map(|i| {
                let (store, d) = (store.clone(), d.clone());
                tokio::spawn(async move { confirm(&store, &d, &SetupWatch::new(), 1000 + i).await })
            })
            .collect();
        let mut wrote = 0;
        for a in attempts {
            if a.await.unwrap().unwrap() {
                wrote += 1;
            }
        }
        assert_eq!(wrote, 1);
        assert_eq!(store.all_users().await.len(), 1);
        assert_eq!(store.all_list_entries().await.len(), 1);
    }

    // Review Focus 3
    #[tokio::test]
    async fn a_title_that_appeared_after_the_table_was_drawn_gets_its_suggestion_not_a_leaving_time(
    ) {
        // The draft has a row for movie 1 only. Movie 2 is owned by the time of confirm and nobody
        // has started it.
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 1).await;
        let mut draft = draft(vec![admin()]);
        draft
            .rows
            .insert(key(MediaType::Movie, 1), row(&[ADMIN], false));
        own(&store, MediaType::Movie, 2).await;
        let watch = SetupWatch::new();
        let admin_id = ADMIN;
        confirm(&store, &draft, &watch, 1000).await.unwrap();
        assert!(store
            .all_list_entries()
            .await
            .iter()
            .any(|e| e.tmdb_id == 2 && e.user_id == admin_id && e.origin == EntryOrigin::Setup));
        assert!(store.all_leaving().await.is_empty());
    }

    #[tokio::test]
    async fn a_failed_commit_writes_nothing() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        // Seed owned records and the draft, then arm the switch so the commit fails.
        own(&store, MediaType::Movie, 1).await;
        own(&store, MediaType::Movie, 2).await;
        let mut draft = draft(vec![admin(), user("u1", "Jo")]);
        draft.rows.insert(key(MediaType::Movie, 2), row(&[], false));
        store
            .set_ui_setting(SETUP_DRAFT, serde_json::to_string(&draft).unwrap())
            .await
            .unwrap();
        let syncs = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(0, syncs);
        let watch = SetupWatch::new();
        assert!(confirm(&store, &draft, &watch, 1000).await.is_err());
        switch.disarm();
        let store = switch.reopen();
        assert!(store.all_users().await.is_empty());
        assert!(store.all_list_entries().await.is_empty());
        assert!(store.all_leaving().await.is_empty());
        assert_eq!(store.setup_finished_at().await, None);
        assert!(
            store.ui_setting(SETUP_DRAFT).await.is_some(),
            "the draft is kept"
        );
    }

    #[tokio::test]
    async fn trakt_lists_become_entries_watch_state_and_imdb_ids_and_the_trakt_tables_are_emptied()
    {
        // Slug "sam-trakt" → u1: wanted rows for movie 27205 (watchlist, not watched, imdb
        // tt1375666, not owned) and show 1399 (in progress, watched (1,1)). Slug "alexr" → None,
        // with one row for movie 9.
        let store = Store::in_memory();
        for (slug, name) in [("sam-trakt", "sam"), ("alexr", "alex")] {
            store
                .put_trakt_tokens(slug.into(), tokens(name))
                .await
                .unwrap();
        }
        for row in [
            wanted_movie("sam-trakt", 27205, false, Some("tt1375666")),
            wanted_show("sam-trakt", 1399, vec![(1, 1)], Some("tt0944947")),
            wanted_movie("alexr", 9, false, None),
        ] {
            store.put_wanted(row).await.unwrap();
        }
        let mut draft = draft(vec![admin(), user("u1", "Jo")]);
        draft
            .trakt_map
            .insert("sam-trakt".into(), Some("u1".into()));
        draft.trakt_map.insert("alexr".into(), None);
        let watch = SetupWatch::new();
        confirm(&store, &draft, &watch, 1000).await.unwrap();
        let e = store.all_list_entries().await;
        assert_eq!(
            e.iter()
                .filter(|e| e.origin == EntryOrigin::Trakt && e.user_id == "u1")
                .count(),
            2
        );
        assert!(!e.iter().any(|e| e.tmdb_id == 9));
        assert_eq!(
            store
                .get_watch("u1".into(), MediaType::Show, 1399)
                .await
                .unwrap()
                .watched(None),
            vec![(1, 1)]
        );
        assert_eq!(
            store
                .get_title(MediaType::Movie, 27205)
                .await
                .unwrap()
                .imdb_id
                .as_deref(),
            Some("tt1375666")
        );
        assert!(store.trakt_usernames().await.is_empty() && store.all_wanted().await.is_empty());
    }

    #[tokio::test]
    async fn an_entry_for_a_title_its_user_already_finished_counts_from_setup() {
        // Movie 5 is owned and the admin's Jellyfin state has it played at time 500. Confirm at 1000.
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 5).await;
        let admin_id = ADMIN;
        let watch = watching(ADMIN, (MediaType::Movie, 5), vec![played(0, 0, Some(500))]);
        confirm(&store, &draft(vec![admin()]), &watch, 1000)
            .await
            .unwrap();
        assert_eq!(
            entry_for(&store, admin_id, MediaType::Movie, 5)
                .await
                .counts_from,
            Some(1000)
        );
        // What Jellyfin reported is written as the admin's watch state.
        assert_eq!(
            store
                .get_watch(ADMIN.into(), MediaType::Movie, 5)
                .await
                .unwrap()
                .items,
            vec![played(0, 0, Some(500))]
        );
    }

    #[tokio::test]
    async fn letting_finished_titles_leave_starts_their_clock_at_confirmation_and_the_summary_counts_them(
    ) {
        // Three owned movies: one NobodyStarted, two AllFinished with rows set to no list. Delay 604_800.
        let store = Store::in_memory();
        let mut watch = SetupWatch::new();
        let mut draft = draft(vec![admin()]);
        for id in [1, 2, 3] {
            own(&store, MediaType::Movie, id).await;
        }
        for id in [2, 3] {
            add_watch(
                &mut watch,
                ADMIN,
                (MediaType::Movie, id),
                vec![played(0, 0, Some(400))],
            );
            draft
                .rows
                .insert(key(MediaType::Movie, id), row(&[], false));
        }
        let s = summarise(&store, &draft, &watch, 1000, 604_800)
            .await
            .unwrap();
        assert_eq!(
            (s.on_a_list, s.leaving, s.leaving_on),
            (1, 2, 1000 + 604_800)
        );
        confirm(&store, &draft, &watch, 1000).await.unwrap();
        assert_eq!(store.all_leaving().await.len(), 2);
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Movie, 2, 1000), (MediaType::Movie, 3, 1000)]
        );
    }

    #[tokio::test]
    async fn the_summary_counts_what_will_be_fetched() {
        // Listed: movie 27205 not owned; show 7 with episode_count 20, 8 regular episodes owned, 2
        // more watched by its only lister; show 8 with no episode_count.
        let store = Store::in_memory();
        store
            .put_wanted(wanted_movie("sam-trakt", 27205, false, None))
            .await
            .unwrap();
        own_show(&store, 7, (1..=8).map(|e| (1, e)).chain([(0, 1)]).collect()).await;
        put_title(
            &store,
            MediaType::Show,
            7,
            Some(20),
            Some(ShowStatus::Returning),
        )
        .await;
        own(&store, MediaType::Show, 8).await;
        let mut draft = draft(vec![admin()]);
        draft
            .trakt_map
            .insert("sam-trakt".into(), Some(ADMIN.into()));
        let watch = watching(
            ADMIN,
            (MediaType::Show, 7),
            vec![
                played(1, 2, Some(10)),
                played(1, 9, Some(10)),
                played(1, 10, Some(10)),
            ],
        );
        let s = summarise(&store, &draft, &watch, 1000, 604_800)
            .await
            .unwrap();
        assert_eq!(
            (s.movies_to_fetch, s.shows_to_fetch, s.episodes_to_fetch),
            (1, 2, 10)
        );
        assert_eq!((s.on_a_list, s.leaving), (2, 0));
    }

    #[tokio::test]
    async fn the_episodes_every_lister_has_watched_are_the_ones_not_fetched() {
        // Show 7 has 10 regular episodes and none in the library. Sam has watched 1 to 4 and Jo
        // 3 to 6, so only 3 and 4 are watched by every lister.
        let store = Store::in_memory();
        own_show(&store, 7, vec![]).await;
        put_title(
            &store,
            MediaType::Show,
            7,
            Some(10),
            Some(ShowStatus::Returning),
        )
        .await;
        let mut draft = draft(vec![admin(), user("u1", "Jo")]);
        draft
            .rows
            .insert(key(MediaType::Show, 7), row(&[ADMIN, "u1"], false));
        let mut watch = SetupWatch::new();
        add_watch(
            &mut watch,
            ADMIN,
            (MediaType::Show, 7),
            (1..=4).map(|e| played(1, e, Some(10))).collect(),
        );
        add_watch(
            &mut watch,
            "u1",
            (MediaType::Show, 7),
            (3..=6).map(|e| played(1, e, Some(10))).collect(),
        );
        let s = summarise(&store, &draft, &watch, 1000, 0).await.unwrap();
        assert_eq!((s.shows_to_fetch, s.episodes_to_fetch), (1, 8));
    }

    // Notes ruling 6
    #[tokio::test]
    async fn no_title_is_both_listed_and_leaving_after_a_confirmation() {
        let store = Store::in_memory();
        for id in 1..=5 {
            own(&store, MediaType::Movie, id).await;
        }
        own(&store, MediaType::Show, 1).await;
        // Movie 3 is on Jo's Trakt list and in the library; its row sets it to no list.
        store
            .put_wanted(wanted_movie("jo-trakt", 3, false, None))
            .await
            .unwrap();
        // Movie 6 is on Jo's Trakt list and not in the library.
        store
            .put_wanted(wanted_movie("jo-trakt", 6, false, None))
            .await
            .unwrap();
        let mut draft = draft(vec![admin(), user("u1", "Jo")]);
        draft.trakt_map.insert("jo-trakt".into(), Some("u1".into()));
        draft.rows.insert(key(MediaType::Movie, 1), row(&[], false));
        draft
            .rows
            .insert(key(MediaType::Movie, 2), row(&["u1"], false));
        draft.rows.insert(key(MediaType::Movie, 3), row(&[], true));
        draft.rows.insert(key(MediaType::Movie, 6), row(&[], false));
        // A row for a title that is not in the library changes nothing.
        draft
            .rows
            .insert(key(MediaType::Movie, 99), row(&[], false));
        confirm(&store, &draft, &SetupWatch::new(), 1000)
            .await
            .unwrap();
        let listed = titles_of(&store.all_list_entries().await);
        let leaving: BTreeSet<(MediaType, u64)> = store
            .all_leaving()
            .await
            .into_iter()
            .map(|(m, id, _)| (m, id))
            .collect();
        assert_eq!(
            leaving,
            BTreeSet::from([(MediaType::Movie, 1), (MediaType::Movie, 3)])
        );
        assert!(
            listed.is_disjoint(&leaving),
            "listed {listed:?}, leaving {leaving:?}"
        );
        // Every other title in the library is listed, and movie 6 too.
        for t in [
            (MediaType::Movie, 2),
            (MediaType::Movie, 4),
            (MediaType::Movie, 5),
            (MediaType::Movie, 6),
            (MediaType::Show, 1),
        ] {
            assert!(listed.contains(&t), "{t:?}");
        }
    }

    // Fix round 1, finding 1
    #[tokio::test]
    async fn an_undated_jellyfin_play_read_and_confirmed_at_the_same_time_keeps_its_entry() {
        // Jellyfin reports movie 5 as played with no LastPlayedDate.
        let server = serve_fn(|req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            if target.contains("includeItemTypes=Series") || !target.contains("userId=jf-sam") {
                return Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#);
            }
            Reply::json(
                200,
                r#"{"Items":[{"Id":"i5","Type":"Movie","ProviderIds":{"Tmdb":"5"},
                    "UserData":{"Played":true,"PlaybackPositionTicks":0}}],"TotalRecordCount":1}"#,
            )
        })
        .await;
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 5).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let d = draft(vec![sam]);
        let watch = read_watch(Some(&client(&server)), &d, &[], 1000)
            .await
            .unwrap();
        assert!(confirm(&store, &d, &watch, 1000).await.unwrap());
        assert_eq!(
            entry_for(&store, ADMIN, MediaType::Movie, 5)
                .await
                .counts_from,
            Some(1000)
        );
        crate::watchlist::maintain_lists(&store, 2000)
            .await
            .unwrap();
        assert!(
            store
                .all_list_entries()
                .await
                .iter()
                .any(|e| e.tmdb_id == 5),
            "the first list maintenance must not take the entry off"
        );
        assert!(store.all_leaving().await.is_empty());
    }

    // Pre-review fix
    #[tokio::test]
    async fn a_confirmation_whose_setup_read_fails_writes_nothing() {
        use crate::store::SetupTable;
        for broken in SetupTable::ALL {
            let store = Store::in_memory();
            own(&store, MediaType::Movie, 1).await;
            store
                .put_trakt_tokens("sam-trakt".into(), tokens("sam"))
                .await
                .unwrap();
            store
                .put_wanted(wanted_movie("sam-trakt", 2, false, None))
                .await
                .unwrap();
            let mut d = draft(vec![admin()]);
            d.trakt_map.insert("sam-trakt".into(), Some(ADMIN.into()));
            store
                .set_ui_setting(SETUP_DRAFT, serde_json::to_string(&d).unwrap())
                .await
                .unwrap();
            store.make_setup_table_unreadable(broken);
            assert!(
                confirm(&store, &d, &SetupWatch::new(), 1000).await.is_err(),
                "{broken:?}"
            );
            assert!(store.all_users().await.is_empty(), "{broken:?}");
            assert!(store.all_list_entries().await.is_empty(), "{broken:?}");
            assert!(store.all_leaving().await.is_empty(), "{broken:?}");
            assert_eq!(store.setup_finished_at().await, None, "{broken:?}");
            assert!(store.ui_setting(SETUP_DRAFT).await.is_some(), "{broken:?}");
            if !matches!(broken, SetupTable::Wanted) {
                assert_eq!(store.all_wanted().await.len(), 1, "{broken:?}");
            }
            if !matches!(broken, SetupTable::TraktTokens) {
                assert_eq!(store.trakt_usernames().await.len(), 1, "{broken:?}");
            }
        }
    }

    // Pre-review fix
    #[tokio::test]
    async fn the_table_and_the_summary_fail_when_the_setup_read_fails() {
        // Read as empty, the title records would make every finished show look unfinished.
        let store = Store::in_memory();
        own(&store, MediaType::Show, 1).await;
        store.make_setup_table_unreadable(crate::store::SetupTable::Titles);
        let d = draft(vec![admin()]);
        assert!(library_rows(&store, &d, &SetupWatch::new()).await.is_err());
        assert!(summarise(&store, &d, &SetupWatch::new(), 1000, 0)
            .await
            .is_err());
    }

    // Notes ruling 3
    #[tokio::test]
    async fn confirm_refuses_a_draft_whose_first_user_is_not_an_admin_with_a_password() {
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 1).await;
        let mut no_password = admin();
        no_password.password_hash = None;
        no_password.jellyfin = Some(("jf-sam".into(), "sam".into()));
        for d in [
            draft(vec![]),
            draft(vec![user("u1", "Jo")]),
            draft(vec![no_password]),
        ] {
            assert!(confirm(&store, &d, &SetupWatch::new(), 1000).await.is_err());
        }
        assert!(store.all_users().await.is_empty());
        assert!(store.all_list_entries().await.is_empty());
        assert_eq!(store.setup_finished_at().await, None);
    }

    #[tokio::test]
    async fn confirm_creates_the_users_the_designated_user_and_a_webhook_secret_and_drops_the_draft(
    ) {
        let store = Store::in_memory();
        let mut jo = user("u1", "Jo");
        jo.password_hash = None;
        jo.jellyfin = Some(("jf-jo".into(), "jo".into()));
        let d = draft(vec![admin(), jo]);
        store
            .set_ui_setting(SETUP_DRAFT, serde_json::to_string(&d).unwrap())
            .await
            .unwrap();
        assert!(confirm(&store, &d, &SetupWatch::new(), 1000).await.unwrap());
        let users = store.all_users().await;
        let sam = users.iter().find(|u| u.id == ADMIN).unwrap();
        assert_eq!(
            (
                sam.name.as_str(),
                sam.role,
                sam.password_hash.as_deref(),
                sam.created_at,
                sam.tracking_since
            ),
            ("Sam", Role::Admin, Some(HASH), 1000, None)
        );
        let jo = users.iter().find(|u| u.id == "u1").unwrap();
        assert_eq!(
            (
                jo.jellyfin_user_id.as_deref(),
                jo.jellyfin_username.as_deref(),
                jo.tracking_since
            ),
            (Some("jf-jo"), Some("jo"), Some(1000))
        );
        assert_eq!(
            store
                .ui_setting(crate::watchlist::DIRECT_ADD_USER)
                .await
                .as_deref(),
            Some(ADMIN)
        );
        let secret = store
            .ui_setting(crate::jellyfin_sync::WEBHOOK_SECRET)
            .await
            .unwrap();
        assert_eq!(secret.len(), 64);
        assert!(store.ui_setting(SETUP_DRAFT).await.is_none());
        assert_eq!(store.setup_finished_at().await, Some(1000));
    }

    // Notes ruling 10
    #[tokio::test]
    async fn an_imdb_id_fills_a_title_record_that_has_none_and_starts_one_that_the_refresh_fills() {
        let store = Store::in_memory();
        // Movie 1 has a record without an IMDB id, movie 2 a record with one, movie 3 no record.
        put_title(&store, MediaType::Movie, 1, None, None).await;
        put_title(&store, MediaType::Movie, 2, None, None).await;
        let mut two = store.get_title(MediaType::Movie, 2).await.unwrap();
        two.imdb_id = Some("tt-kept".into());
        store.put_title(MediaType::Movie, 2, two).await.unwrap();
        for (id, imdb) in [(1, "tt1"), (2, "tt2"), (3, "tt3")] {
            store
                .put_wanted(wanted_movie("jo-trakt", id, false, Some(imdb)))
                .await
                .unwrap();
        }
        confirm(&store, &draft(vec![admin()]), &SetupWatch::new(), 1000)
            .await
            .unwrap();
        let imdb = |rec: Option<TitleRecord>| rec.and_then(|r| r.imdb_id);
        assert_eq!(
            imdb(store.get_title(MediaType::Movie, 1).await).as_deref(),
            Some("tt1")
        );
        assert_eq!(
            imdb(store.get_title(MediaType::Movie, 2).await).as_deref(),
            Some("tt-kept")
        );
        let three = store.get_title(MediaType::Movie, 3).await.unwrap();
        assert_eq!(
            (three.imdb_id.as_deref(), three.fetched_at),
            (Some("tt3"), 0)
        );
        assert_eq!(
            store
                .get_title(MediaType::Movie, 1)
                .await
                .unwrap()
                .fetched_at,
            5,
            "the rest of an existing record is kept"
        );
    }

    #[tokio::test]
    async fn library_rows_show_each_title_with_its_suggestion_and_the_admins_choice() {
        let store = Store::in_memory();
        own(&store, MediaType::Movie, 1).await;
        own(&store, MediaType::Movie, 2).await;
        put_title(&store, MediaType::Movie, 1, None, None).await;
        let mut draft = draft(vec![admin()]);
        draft.rows.insert(key(MediaType::Movie, 2), row(&[], false));
        let rows = library_rows(&store, &draft, &SetupWatch::new())
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        let one = rows.iter().find(|r| r.tmdb_id == 1).unwrap();
        assert_eq!(
            (one.title.as_str(), one.year.as_deref()),
            ("Title 1", Some("2010"))
        );
        assert_eq!(one.choice, row(&[ADMIN], false));
        // A title with no record is named as the library identified it.
        let two = rows.iter().find(|r| r.tmdb_id == 2).unwrap();
        assert_eq!(
            (two.title.as_str(), two.year.as_deref()),
            ("Owned 2", Some("2001"))
        );
        assert_eq!(two.suggestion.known, Known::NobodyStarted);
        assert_eq!(two.choice, row(&[], false));
    }

    /// A title nobody is partway through, that some users have finished, is suggested for the
    /// lists of every user who finished it, in draft order, and for no one else's: not the
    /// admin's, who has not watched it. A title nobody has started still goes to the admin.
    #[tokio::test]
    async fn a_title_some_users_finished_is_suggested_for_the_lists_of_those_who_finished_it() {
        let store = Store::in_memory();
        for id in [1, 2, 3] {
            own(&store, MediaType::Movie, id).await;
        }
        let d = draft(vec![
            admin(),
            user("u1", "Jo"),
            user("u2", "Kim"),
            user("u3", "Lee"),
        ]);
        let mut watch = SetupWatch::new();
        for (who, id) in [("u2", 1), ("u1", 1), ("u2", 2)] {
            add_watch(
                &mut watch,
                who,
                (MediaType::Movie, id),
                vec![played(0, 0, Some(10))],
            );
        }
        let rows = library_rows(&store, &d, &watch).await.unwrap();
        let suggested = |id: u64| {
            let r = rows.iter().find(|r| r.tmdb_id == id).unwrap();
            (
                r.suggestion.known,
                r.suggestion.lists.clone(),
                r.choice.clone(),
            )
        };
        assert_eq!(
            suggested(1),
            (
                Known::AllFinished,
                ids(&["u1", "u2"]),
                row(&["u1", "u2"], false)
            )
        );
        assert_eq!(
            suggested(2),
            (Known::AllFinished, ids(&["u2"]), row(&["u2"], false))
        );
        assert_eq!(
            suggested(3),
            (Known::NobodyStarted, ids(&[ADMIN]), row(&[ADMIN], false))
        );
    }

    // ── the watch reading ────────────────────────────────────────────────────

    /// A fake Jellyfin: `jf-sam` has played movie 5 at 2026-01-01 and is partway through movie 6;
    /// every other user has nothing. With `fail`, the item listing answers 404.
    async fn jellyfin(fail: bool) -> Loopback {
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            if fail {
                return Reply::json(404, "{}");
            }
            if target.contains("includeItemTypes=Series") {
                return Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#);
            }
            if !target.contains("userId=jf-sam") {
                return Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#);
            }
            Reply::json(
                200,
                r#"{"Items":[
                    {"Id":"i5","Type":"Movie","ProviderIds":{"Tmdb":"5"},
                     "UserData":{"Played":true,"PlaybackPositionTicks":0,"LastPlayedDate":"2026-01-01T00:00:00Z"}},
                    {"Id":"i6","Type":"Movie","ProviderIds":{"Tmdb":"6"},
                     "UserData":{"Played":false,"PlaybackPositionTicks":6000000000}},
                    {"Id":"i7","Type":"Movie","ProviderIds":{"Tmdb":"7"},
                     "UserData":{"Played":false,"PlaybackPositionTicks":0}}
                ],"TotalRecordCount":3}"#,
            )
        })
        .await
    }

    fn client(server: &Loopback) -> JellyfinClient {
        JellyfinClient::new(server.base.clone(), "k".into(), "/media".into()).unwrap()
    }

    #[tokio::test]
    async fn the_watch_reading_holds_what_jellyfin_reports_and_the_mapped_trakt_rows() {
        let server = jellyfin(false).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![sam, user("u1", "Jo")]);
        d.trakt_map.insert("jo-trakt".into(), Some("u1".into()));
        let wanted = vec![
            wanted_movie("jo-trakt", 8, true, None),
            wanted_movie("other", 9, true, None),
        ];
        let watch = read_watch(Some(&client(&server)), &d, &wanted, 1000)
            .await
            .unwrap();
        let sam = &watch[ADMIN];
        assert_eq!(
            sam[&(MediaType::Movie, 5)].items,
            vec![played(0, 0, Some(1_767_225_600))]
        );
        assert_eq!(sam[&(MediaType::Movie, 6)].items[0].position_secs, 600);
        assert!(
            !sam.contains_key(&(MediaType::Movie, 7)),
            "an unplayed item is no state"
        );
        assert_eq!(
            watch["u1"][&(MediaType::Movie, 8)].items,
            vec![played(0, 0, None)]
        );
        assert!(!watch
            .values()
            .any(|w| w.contains_key(&(MediaType::Movie, 9))));
        // Only linked users are read.
        let asked: Vec<String> = server.heads();
        assert!(asked.iter().all(|h| !h.contains("userId=u1")), "{asked:?}");
    }

    // Notes ruling 5
    #[tokio::test]
    async fn a_failed_jellyfin_read_fails_the_whole_reading() {
        let server = jellyfin(true).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let d = draft(vec![sam.clone()]);
        assert!(read_watch(Some(&client(&server)), &d, &[], 1000)
            .await
            .is_err());
        // A linked user and no Jellyfin configured fails too.
        assert!(read_watch(None, &d, &[], 1000).await.is_err());
        // Nobody linked needs no Jellyfin.
        let d = draft(vec![admin()]);
        assert!(read_watch(None, &d, &[], 1000).await.unwrap().is_empty());
    }

    /// A draft at the confirmation, as a save of the connections screen leaves it just before a
    /// change it marked: Sam linked to `jf-sam` on `srv-a`, Jo linked only, Kim with a password
    /// only, a row for movie 1 and the finished titles screen sent.
    fn marked(changing: Changing) -> SetupDraft {
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut jo = user("b1b1b1b1b1b1b1b1", "Jo");
        jo.password_hash = None;
        jo.jellyfin = Some(("jf-jo".into(), "jo".into()));
        let mut d = draft(vec![sam, jo, user("c2c2c2c2c2c2c2c2", "Kim")]);
        d.rows
            .insert(key(MediaType::Movie, 1), row(&[ADMIN], false));
        d.finished_submitted = true;
        d.jellyfin_server = Some("srv-a".into());
        d.changing = changing;
        d
    }

    /// Finding 2 of Task 10's review: a draft whose save was cut short while it switched the
    /// debrid account drops its answers about the old library and goes back to the library step;
    /// one cut short while it changed the Jellyfin server takes every link away, with the user who
    /// had nothing else, and goes back to the users step, saying so there. Both, both. Either way
    /// the mark is cleared, and a draft with no mark is left as it is.
    #[test]
    fn a_draft_a_save_left_marked_finishes_the_change_it_marked() {
        let account = Changing {
            account: true,
            server: false,
        };
        let mut d = marked(account);
        assert!(d.finish_interrupted());
        assert_eq!(d.changing, Changing::default());
        assert!(d.rows.is_empty() && !d.finished_submitted);
        assert_eq!(d.step, SetupStep::Library);
        assert_eq!(d.users.len(), 3, "the links are the old server's still");
        assert!(d.users[0].jellyfin.is_some());

        let server = Changing {
            account: false,
            server: true,
        };
        let mut d = marked(server);
        assert!(d.finish_interrupted());
        assert_eq!(d.changing, Changing::default());
        let names: Vec<&str> = d.users.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["Sam", "Kim"]);
        assert!(d.users.iter().all(|u| u.jellyfin.is_none()));
        assert_eq!(d.step, SetupStep::Users);
        assert!(d.links_taken && !d.finished_submitted);
        assert_eq!(d.jellyfin_server, None);
        assert_eq!(
            d.rows.get(&key(MediaType::Movie, 1)),
            Some(&row(&[ADMIN], false)),
            "the rows are the account's, which stays"
        );

        let mut d = marked(Changing {
            account: true,
            server: true,
        });
        assert!(d.finish_interrupted());
        assert!(d.rows.is_empty() && d.users.iter().all(|u| u.jellyfin.is_none()));
        assert_eq!(d.step, SetupStep::Users);

        let untouched = marked(Changing::default());
        let mut d = untouched.clone();
        assert!(!d.finish_interrupted());
        assert_eq!(d, untouched);
    }

    /// Finding 2 of Task 10's review: at the start of the process no save is in flight, so a draft
    /// stored with a mark is finished and stored again with the mark cleared; a draft with none,
    /// and a database with no draft, are left as they are.
    #[tokio::test]
    async fn the_start_of_the_process_finishes_a_change_a_stop_cut_short() {
        let store = Store::in_memory();
        finish_interrupted_change(&store).await;
        assert_eq!(store.ui_setting(SETUP_DRAFT).await, None);

        let untouched = marked(Changing::default());
        store
            .set_ui_setting(SETUP_DRAFT, serde_json::to_string(&untouched).unwrap())
            .await
            .unwrap();
        let before = store.raw_ui_setting_row(SETUP_DRAFT);
        finish_interrupted_change(&store).await;
        assert_eq!(store.raw_ui_setting_row(SETUP_DRAFT), before);

        let cut_short = marked(Changing {
            account: true,
            server: false,
        });
        store
            .set_ui_setting(SETUP_DRAFT, serde_json::to_string(&cut_short).unwrap())
            .await
            .unwrap();
        finish_interrupted_change(&store).await;
        let stored: SetupDraft =
            serde_json::from_str(&store.ui_setting(SETUP_DRAFT).await.unwrap()).unwrap();
        assert_eq!(stored.changing, Changing::default());
        assert!(stored.rows.is_empty());
        assert_eq!(stored.step, SetupStep::Library);
    }
}
