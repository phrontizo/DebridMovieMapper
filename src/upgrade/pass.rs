//! The pass: which titles it visits and in what order, what it may still add and swap, and the
//! questions it asks before each add.

use super::checks::audio_unchecked_in_group;
use super::copies::{being_read, copy_in, keeps_a_file_of, weighed};
use super::episodes::try_upgrade_show;
use super::films::try_upgrade_movie;
use super::language_backfill::LanguageBackfill;
use super::memory::{
    has_failed, note_what_failed, unanswered_key, with_memo, UnansweredKey, FAILED, TURNS,
};
use super::picks::decided_if_read;
use super::UpgradeSkip;
use crate::app_state::AppState;
use crate::languages::Standing;
use crate::now_unix_secs as now_secs;
use crate::points;
use crate::release;
use crate::scraper::MediaKind;
use crate::selection::{served_quality, SETTLING};
use crate::short_hash;
use crate::store::{movie_slot, OwnedStatus};
use crate::tmdb_client::TitleDetails;
use crate::torrents::{FileRecord, TitleCopy, TorrentRecord};
use crate::vfs::MediaType;
use std::future::Future;
use std::time::Duration;
use tracing::{debug, info, warn};

/// How many releases one pass adopts, whatever for, a pack or a gathered season counting as one
/// (rule 28 of the points design). The rest wait for the next pass, so a changed setting or a
/// library read for the first time is worked off over days. An admin's pick is no part of the pass.
pub(super) const SWAPS_PER_PASS: usize = 20;

/// How many releases one pass stages, adopted or not (ruling 1 of the points plan). A release that
/// fails its check is deleted again, so [`SWAPS_PER_PASS`] alone would leave the adds unbounded: a
/// title tries its ranked releases until one passes.
pub(super) const ADDS_PER_PASS: usize = 3 * SWAPS_PER_PASS;

/// How many of the [`ADDS_PER_PASS`] may go to releases that failed before ([`FAILED`], ruling 97 of
/// the points plan).
pub(super) const RETRIES_PER_PASS: usize = 20;

/// Why a title waits for the next pass once the pass has made all its swaps or adds.
pub(super) const ENOUGH_REPLACED: &str =
    "the pass has replaced as many copies, or staged as many releases, as it may";

/// One title queued for an upgrade pass ([`run_upgrade_once_with`]): its owned hashes (`hashes`,
/// sorted), split into those `present` (in the pass's provider listing, or `Pending`) and those
/// `absent` from it, plus its representative owned record, and how the fetch of its languages ended
/// ([`LanguageBackfill::run`]).
struct PassTitle {
    tmdb_id: u64,
    media_type: MediaType,
    hashes: Vec<String>,
    present: Vec<String>,
    absent: Vec<String>,
    rec: TitleCopy,
    languages: Result<(), UpgradeSkip>,
}

/// One upgrade pass: the shared state, and the configuration the pass read when it started. It
/// reads as the [`AppState`] it wraps (`Deref`), except that `config` is that snapshot, so every
/// step of the pass, and every helper it calls, sees one configuration from start to end.
///
/// `app.config` therefore means two things in this file: on an `UpgradePass` it is the pass's
/// snapshot (`Arc<Config>`), and on an `AppState` it is the handle (`ConfigHandle`). A helper that
/// takes an `&UpgradePass` cannot reach the handle by mistake: a field read such as
/// `app.config.upgrade` on the handle does not compile, and the handle's `get` is not called here.
pub(super) struct UpgradePass<'a> {
    app: &'a AppState,
    pub(super) config: std::sync::Arc<crate::config::Config>,
    /// The provider listing the pass takes before it visits a title, which a visit reads when it
    /// asks before staging whether dedup would undo the swap ([`foresee`]). Empty before
    /// then, as for a handler a test drives without a pass.
    pub(super) listing: std::sync::OnceLock<Vec<crate::rd_client::Torrent>>,
    /// What an admin decided: the turned-away releases, the live pick marks and the picks still
    /// open, read by the first step of the pass that needs them and kept for the rest of it
    /// ([`decided`]). A read that fails is not kept, so the next step reads again.
    pub(super) decided: tokio::sync::OnceCell<crate::selection::DecidedTables>,
    /// Set when a read of [`decided`] has failed, so the steps that go on without it
    /// ([`decided_if_read`]) neither read again nor warn again.
    pub(super) decided_failed: std::sync::atomic::AtomicBool,
    /// How many releases the pass has adopted ([`SWAPS_PER_PASS`]).
    pub(super) swaps: std::sync::atomic::AtomicUsize,
    /// How many releases the pass has staged, adopted or not ([`ADDS_PER_PASS`]).
    adds: std::sync::atomic::AtomicUsize,
    /// The debrid service took one of those adds.
    pub(super) took_an_add: std::sync::atomic::AtomicBool,
    /// The releases the pass staged for a title that have not passed there, but for those something
    /// else than the release stopped ([`UpgradePass::was_not_at_fault`]): what [`note_what_failed`]
    /// notes. True for one that failed for itself in an earlier add of the pass: something else that
    /// stops it later does not undo that.
    pub(super) not_passed: std::sync::Mutex<std::collections::HashMap<UnansweredKey, bool>>,
    /// Those among them whose add was answered with a 403.
    pub(super) forbidden: std::sync::Mutex<std::collections::HashSet<UnansweredKey>>,
    /// The files of a ruled-out kind, by lowercased hash and path, whose last search found nothing
    /// that could take their place, in this pass or, while they wait, before it ([`log_never`]).
    nothing_replaces: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// The torrents, by lowercased hash, that a pack may replace once it has its turn ([`Turns`]).
    /// [`log_never`] leaves their files out.
    waiting_for_a_pack: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The releases whose check gave no answer in this pass, as [`UNANSWERED`] counts them: once a
    /// pass ([`note_unanswered`]).
    pub(super) unanswered: std::sync::Mutex<std::collections::HashSet<UnansweredKey>>,
    /// It is the upgrade pass and not a pick's, so a check that gives no answer counts.
    pub(super) counts_unanswered: bool,
    /// The releases, by lowercased hash, that a passing fault at the debrid service kept from being
    /// judged in the visit of the title being visited: nobody can tell whether they are ready
    /// ([`NOT_KNOWN_CACHED`]), or they list no files yet ([`NO_FILES_YET`]). The visit stages none of
    /// them again and notes no search as one that found nothing ([`note_searched`]); the next pass
    /// tries both again.
    faulted: std::sync::Mutex<std::collections::HashSet<String>>,
    /// A search of the show being visited failed, or one of its episodes was given up before every
    /// release found for it was asked for, so its releases keep their turn ([`Turns`], ruling 146 of
    /// the points plan). What ends the visit of a film so defers the film.
    cut_short: std::sync::atomic::AtomicBool,
    /// A search of the show being visited was answered ([`Turns::were_cut_short`]).
    answered: std::sync::atomic::AtomicBool,
    /// The cached file lists were read once in this pass, so [`may_stage`] does not read them again.
    infos_readable: std::sync::atomic::AtomicBool,
    /// The slots whose pick gave way to a better copy in this pass ([`give_to_a_better_copy`]).
    pub(super) given: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The show being visited, with the translations in force its searches and readings go by
    /// ([`UpgradePass::numberings_of`]).
    show_numberings: std::sync::Mutex<Option<(u64, std::sync::Arc<crate::numbering::Numberings>)>>,
    /// The show being visited, with the readings the checks of its staged packs go by
    /// ([`UpgradePass::readings_of`]).
    show_readings: std::sync::Mutex<Option<(u64, std::sync::Arc<crate::languages::Readings>)>>,
}

impl<'a> UpgradePass<'a> {
    /// A pass over `app` under the configuration it holds now.
    pub(super) fn new(app: &'a AppState) -> Self {
        Self {
            counts_unanswered: true,
            ..Self::with_config(app, app.config.get())
        }
    }

    /// A pass over `app` under `config`, the configuration a run of the pick job started with.
    pub(super) fn with_config(
        app: &'a AppState,
        config: std::sync::Arc<crate::config::Config>,
    ) -> Self {
        Self {
            app,
            config,
            listing: std::sync::OnceLock::new(),
            decided: tokio::sync::OnceCell::new(),
            decided_failed: std::sync::atomic::AtomicBool::new(false),
            swaps: std::sync::atomic::AtomicUsize::new(0),
            adds: std::sync::atomic::AtomicUsize::new(0),
            took_an_add: std::sync::atomic::AtomicBool::new(false),
            not_passed: std::sync::Mutex::new(std::collections::HashMap::new()),
            forbidden: std::sync::Mutex::new(std::collections::HashSet::new()),
            nothing_replaces: std::sync::Mutex::new(std::collections::HashSet::new()),
            waiting_for_a_pack: std::sync::Mutex::new(std::collections::HashSet::new()),
            unanswered: std::sync::Mutex::new(std::collections::HashSet::new()),
            counts_unanswered: false,
            faulted: std::sync::Mutex::new(std::collections::HashSet::new()),
            cut_short: std::sync::atomic::AtomicBool::new(false),
            answered: std::sync::atomic::AtomicBool::new(false),
            infos_readable: std::sync::atomic::AtomicBool::new(false),
            given: std::sync::Mutex::new(std::collections::HashSet::new()),
            show_numberings: std::sync::Mutex::new(None),
            show_readings: std::sync::Mutex::new(None),
        }
    }

    /// Whether the pass may still replace a copy: it has adopted fewer than [`SWAPS_PER_PASS`]
    /// releases and staged fewer than [`ADDS_PER_PASS`]. Asked before each search, so that none is
    /// made for a release that could not be taken.
    pub(super) fn swaps_left(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.swaps.load(Relaxed) < SWAPS_PER_PASS && self.adds.load(Relaxed) < ADDS_PER_PASS
    }

    /// Count the release `hash`, about to be staged for the title `kind` `tmdb_id`. Nothing is
    /// counted once the pass has staged as many as it may ([`ADDS_PER_PASS`]): the title then waits
    /// for the next pass, as at [`SWAPS_PER_PASS`]. Nor is anything for a release that failed before
    /// and has no place among the [`RETRIES_PER_PASS`] ([`Turns`]). That one is passed over for the
    /// visit, which then notes no search as one that found nothing ([`UpgradePass::faulted`]), and
    /// the title's next release is tried. Asked right after [`may_stage`].
    pub(super) fn may_add(&self, kind: MediaKind, tmdb_id: u64, hash: &str) -> MayAdd {
        use std::sync::atomic::Ordering::Relaxed;
        // A pass visits one title at a time, so nothing counts between the load and the add.
        if self.adds.load(Relaxed) >= ADDS_PER_PASS {
            return MayAdd::NoMore;
        }
        let key = unanswered_key(kind, tmdb_id, hash);
        if has_failed(self, &key) && !with_memo(&TURNS, self, |turns| turns.takes(&key)) {
            debug!(
                "upgrade: tmdb {tmdb_id} {} failed before, and the {RETRIES_PER_PASS} places for such releases are taken; it waits for its turn",
                short_hash(hash)
            );
            self.note_fault(hash);
            return MayAdd::NotThisOne;
        }
        self.adds.fetch_add(1, Relaxed);
        MayAdd::Yes
    }

    /// Note that the release `hash` passed its check for the title being visited, and is worth the
    /// swap: it no longer counts as one that failed ([`FAILED`]).
    pub(super) fn passed(&self, kind: MediaKind, tmdb_id: u64, hash: &str) {
        let key = unanswered_key(kind, tmdb_id, hash);
        lock(&self.not_passed).remove(&key);
        if self.counts_unanswered {
            with_memo(&FAILED, self, |m| m.remove(&key));
        }
    }

    /// Note that the release `hash`, which passed, was dropped before its swap after all, since that
    /// would not have lasted ([`SwapSkip::Undone`]).
    pub(super) fn was_undone(&self, kind: MediaKind, tmdb_id: u64, hash: &str) {
        lock(&self.not_passed).insert(unanswered_key(kind, tmdb_id, hash), true);
    }

    /// Note that something other than the release `hash` kept it from passing this time: TMDB, the
    /// store, the account or the line, or that nothing was added at all.
    pub(super) fn was_not_at_fault(&self, kind: MediaKind, tmdb_id: u64, hash: &str) {
        let key = unanswered_key(kind, tmdb_id, hash);
        lock(&self.not_passed).retain(|noted, failed_before| *noted != key || *failed_before);
    }

    /// Count a release adopted, as its slots are written. One staged and dropped is not counted.
    pub(super) fn count_swap(&self) {
        self.swaps
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// [`UpgradePass::faulted`], for a moment's read or write.
    fn faults(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        lock(&self.faulted)
    }

    /// Note that a passing fault kept the release `hash` from being judged.
    pub(super) fn note_fault(&self, hash: &str) {
        self.faults().insert(hash.to_ascii_lowercase());
    }

    /// Whether one did in the visit of this title.
    pub(super) fn faulted_here(&self, hash: &str) -> bool {
        self.faults().contains(&hash.to_ascii_lowercase())
    }

    /// Whether one kept any release from being judged in the visit of this title.
    pub(super) fn any_faulted(&self) -> bool {
        !self.faults().is_empty()
    }

    /// Whether the pick of `slot` gave way to a better copy in this pass
    /// ([`give_to_a_better_copy`]).
    pub(super) fn was_given(&self, slot: &str) -> bool {
        lock(&self.given).contains(slot)
    }

    /// Note that nothing was found that could take the place of the file `path` of the torrent
    /// `hash`, which is of a ruled-out kind ([`log_never`]).
    pub(super) fn note_nothing_replaces(&self, hash: &str, path: &str) {
        lock(&self.nothing_replaces).insert((hash.to_ascii_lowercase(), path.to_string()));
    }

    /// Whether one of the releases `found` by a search could not be judged in the visit of this
    /// title ([`UpgradePass::faulted`]), as one that waits for its turn. It may be the one that
    /// would have done, so such a search does not show that nothing replaces the file.
    pub(super) fn left_unjudged(&self, found: &[release::RawCandidate]) -> bool {
        found.iter().any(|cand| self.faulted_here(&cand.info_hash))
    }

    /// Note that a pack which may take the place of the torrents `hashes` waits for its turn.
    pub(super) fn waits_for_a_pack(&self, hashes: &[String]) {
        let hashes = hashes.iter().map(|hash| hash.to_ascii_lowercase());
        lock(&self.waiting_for_a_pack).extend(hashes);
    }

    /// The translations in force that the visit of the show `show` searches and reads by: read
    /// at the visit's first ask, before its first search, and kept until another show is visited.
    /// A release is then read in the numbering it was found by, even when another translation of
    /// the show comes into force while the visit runs ([`UpgradePass::numbers_moved`]).
    pub(super) fn numberings_of(&self, show: u64) -> std::sync::Arc<crate::numbering::Numberings> {
        let mut held = lock(&self.show_numberings);
        match &*held {
            Some((visited, numberings)) if *visited == show => numberings.clone(),
            _ => {
                let numberings = self.app.store.numberings();
                *held = Some((show, numberings.clone()));
                numberings
            }
        }
    }

    /// The readings the checks of staged packs in the visit of the show `show` go by
    /// ([`check_staged_pack`]): the table is read at the visit's first check and kept until
    /// another show is visited. A table that cannot be read holds no reading (rule 11 of the
    /// unread-files design), and each file is then read.
    pub(super) async fn readings_of(
        &self,
        show: u64,
    ) -> std::sync::Arc<crate::languages::Readings> {
        if let Some((visited, readings)) = &*lock(&self.show_readings) {
            if *visited == show {
                return readings.clone();
            }
        }
        let read = self.app.store.try_all_readings().await.unwrap_or_default();
        let readings = std::sync::Arc::new(read);
        *lock(&self.show_readings) = Some((show, readings.clone()));
        readings
    }

    /// Note that the show being visited is not looked at to the end ([`UpgradePass::cut_short`]).
    pub(super) fn cuts_short(&self) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        self.cut_short.store(true, relaxed);
    }

    /// Note that a search of the show being visited was answered.
    pub(super) fn was_answered(&self) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        self.answered.store(true, relaxed);
    }

    /// Whether a release of the show `show` that failed before has a place in this pass and was not
    /// asked for yet ([`Turns`]).
    pub(super) fn has_a_place(&self, show: u64) -> bool {
        let of_the_show = |key: &UnansweredKey| !key.0 && key.1 == show;
        with_memo(&TURNS, self, |turns| turns.has_a_place(of_the_show))
    }

    /// Start the visit of the show `show`: its numbering is read now, before any search.
    pub(super) fn visit_show(&self, show: u64) {
        let numberings = self.app.store.numberings();
        *lock(&self.show_numberings) = Some((show, numberings));
    }

    /// The IMDb id to search the show `show` by: the one its translation in force was read under,
    /// when the visit's numbering has one, else `found`, the id its copies give. The search then
    /// translates an episode by the translation its releases are read by.
    pub(super) fn search_id_of(&self, show: u64, found: &str) -> String {
        self.numberings_of(show)
            .imdb_id_of(show)
            .unwrap_or(found)
            .to_string()
    }

    /// Whether what is in force for the show `show`, or for a search by `imdb_id`, is no longer
    /// what the visit read: a search made since may have been translated otherwise than the
    /// visit reads, so what it found is not staged and the show waits for the next pass.
    pub(super) fn numbers_moved(&self, show: u64, imdb_id: &str) -> bool {
        let visited = self.numberings_of(show);
        let now = self.app.store.numberings();
        now.of(show) != visited.of(show) || now.by_imdb(imdb_id) != visited.by_imdb(imdb_id)
    }
}

/// What [`UpgradePass::may_add`] says of a release about to be staged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MayAdd {
    Yes,
    /// It failed before, and has no place among those the pass tries again: try the next one.
    NotThisOne,
    /// The pass has staged as many releases as it may: stop.
    NoMore,
}

/// `set`, for a moment's read or write.
pub(super) fn lock<T>(set: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    set.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Why a show's visit stops when its translation in force changed during a search
/// ([`UpgradePass::numbers_moved`]).
pub(super) const NUMBERS_MOVED: &str = "the show's episode numbering changed while it was searched";

impl std::ops::Deref for UpgradePass<'_> {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        self.app
    }
}

/// Run one upgrade tick over `app`: re-score a budgeted batch of owned titles. For MOVIES, stage any
/// cached meaningful upgrade and — unless a player is reading a copy the swap changes — swap
/// selection + prune the old torrent.
/// For SHOWS, layered passes: replacement of a pack whose every copy has the wrong sound,
/// per-singleton-episode upgrade, upgrade of episodes served from a multi-episode pack, or of the
/// pack whole, then full-season consolidation of scattered per-episode torrents into a cached pack.
/// Each title (movie or show) is one budget unit. Titles go by [`Attention`], those holding a file
/// with the wrong sound first, each group least-recently-checked first; by default
/// (`UPGRADE_BUDGET_PER_TICK` unset) every title is visited, and a budget caps the pass as
/// [`upgrade_batch`] describes. Until first-start setup is finished the pass returns at once, and
/// so it does while no provider or no TMDB key is set (`Connections::ready_to_run`) and in the day
/// after a language setting or the points changed.
pub async fn run_upgrade_once(app: &AppState) {
    run_upgrade_once_with(
        app,
        |tmdb_id, media_type| app.tmdb_client.details(tmdb_id, media_type),
        |tmdb_id| async move {
            let today = chrono::Utc::now().date_naive();
            crate::tasks::aired_episodes(&app.tmdb_client, tmdb_id, today).await
        },
    )
    .await
}

/// Why the upgrade pass leaves a title alone for what the lists say of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeftAlone {
    /// The title is on no list and leaving, and is removed once its delay is over.
    Leaving,
    /// Nobody lists the title, and it is in the library only because it came along inside
    /// torrents DMM fetched for other titles (rule 27).
    OnlyCameAlong,
}

/// Whether the upgrade pass leaves the title `key` alone for the lists, read as `on_a_list` and
/// `leaving` ([`crate::keeping::listed_and_leaving`]), over the records that hold it. A copy's page
/// asks it too, so that it promises no replacement the pass will not look for (ruling AD of the
/// unread-files plan).
pub(crate) fn left_alone_for_the_lists(
    on_a_list: &std::collections::HashSet<crate::keeping::TitleKey>,
    leaving: &std::collections::HashMap<crate::keeping::TitleKey, u64>,
    records: &[(String, TorrentRecord)],
    key: &crate::keeping::TitleKey,
) -> Option<LeftAlone> {
    if leaving.contains_key(key) {
        return Some(LeftAlone::Leaving);
    }
    (!on_a_list.contains(key) && crate::keeping::only_came_along(records, key))
        .then_some(LeftAlone::OnlyCameAlong)
}

/// What [`Self::may_replace`] is asked over: the library as the upgrade pass reads it, for the
/// Settings page, which says how many copies of a kind an admin rules out the pass may replace
/// (ruling 66 of the points plan). It asks what the pass itself asks of a title and of a slot.
pub(crate) struct RuledOutCopies<'a> {
    pub on_a_list: &'a std::collections::HashSet<crate::keeping::TitleKey>,
    pub leaving: &'a std::collections::HashMap<crate::keeping::TitleKey, u64>,
    pub corrections: &'a crate::corrections::AllCorrections,
    pub decided: &'a crate::selection::DecidedTables,
    /// The records that hold each title.
    by_title: std::collections::HashMap<crate::keeping::TitleKey, Vec<(String, TorrentRecord)>>,
    /// The records an admin keeps a file of, by lowercased hash.
    kept: std::collections::HashMap<String, TorrentRecord>,
    /// The hash each slot names.
    slots: std::collections::HashMap<String, String>,
    /// The torrents in the account, by lowercased hash.
    present: std::collections::HashSet<String>,
}

impl<'a> RuledOutCopies<'a> {
    /// `slots` holds the hash each slot names, and `present` the lowercased hash of each torrent in
    /// the account.
    pub(crate) fn of(
        records: &[(String, TorrentRecord)],
        (on_a_list, leaving): (
            &'a std::collections::HashSet<crate::keeping::TitleKey>,
            &'a std::collections::HashMap<crate::keeping::TitleKey, u64>,
        ),
        corrections: &'a crate::corrections::AllCorrections,
        decided: &'a crate::selection::DecidedTables,
        (slots, present): (
            std::collections::HashMap<String, String>,
            std::collections::HashSet<String>,
        ),
    ) -> Self {
        let mut by_title: std::collections::HashMap<_, Vec<_>> = Default::default();
        for (hash, rec) in records {
            for key in rec.title_keys() {
                let held = by_title.entry(key).or_default();
                held.push((hash.clone(), rec.clone()));
            }
        }
        let kept = records
            .iter()
            .filter(|(hash, _)| decided.judged.holds_a_kept_file(hash))
            .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec.clone()))
            .collect();
        RuledOutCopies {
            on_a_list,
            leaving,
            corrections,
            decided,
            by_title,
            kept,
            slots,
            present,
        }
    }

    /// Whether the pass may put a release in place of `file`, a file of a ruled-out kind in the
    /// torrent `hash` with the record `rec`, for one of its slots. It leaves a set DMM could not
    /// split, a title it leaves alone for the lists ([`left_alone_for_the_lists`]), a slot that
    /// names another copy in the account ([`may_serve_the_slot`]), and a film or an episode an admin
    /// keeps a file of. A copy that goes as a duplicate is the caller's to leave out.
    pub(crate) fn may_replace(
        &self,
        hash: &str,
        rec: &TorrentRecord,
        file: &crate::torrents::FileRecord,
    ) -> bool {
        if crate::keeping::is_unsplit_set(rec, self.corrections.of(hash)) {
            return false;
        }
        let kept = |tmdb_id: u64, episode: Option<(u32, u32)>| match episode {
            Some(episode) => keeps_a_file_of(self.decided, &self.kept, tmdb_id, episode),
            None => self.kept.iter().any(|(hash, rec)| {
                let slot = movie_slot(tmdb_id);
                rec.film_copy(tmdb_id).is_some_and(|film| {
                    self.decided.judged.standing(hash, &film.path, &slot) == Standing::Kept
                })
            }),
        };
        let may_serve = |slot: &String| {
            let names = self.slots.get(slot).map(String::as_str);
            may_serve_the_slot(hash, names, |other| {
                self.present.contains(&other.to_ascii_lowercase())
            })
        };
        crate::languages::slots_of(&file.placement)
            .iter()
            .filter_map(|slot| Some((slot, crate::selection::parse_slot(slot)?)))
            .any(|(slot, key)| {
                let media_type = if key.is_movie {
                    MediaType::Movie
                } else {
                    MediaType::Show
                };
                let title = (media_type, key.tmdb);
                let holding = self.by_title.get(&title).map_or(&[][..], Vec::as_slice);
                left_alone_for_the_lists(self.on_a_list, self.leaving, holding, &title).is_none()
                    && may_serve(slot)
                    && !kept(key.tmdb, key.episode)
            })
    }
}

/// [`run_upgrade_once`] with its two TMDB lookups injected, so tests drive them offline: the
/// `details` fetch (used only by the per-title language backfill, [`LanguageBackfill`]) and a
/// show's aired `(season, episode)` set and whether the lookup was complete (used only by
/// consolidation, [`try_consolidate_show`]).
pub(super) async fn run_upgrade_once_with<F, Fut, A, AFut>(
    app: &AppState,
    fetch_details: F,
    fetch_aired: A,
) where
    F: Fn(u64, MediaType) -> Fut,
    Fut: Future<Output = Result<TitleDetails, reqwest::Error>>,
    A: Fn(u64) -> AFut,
    AFut: Future<Output = crate::tasks::AiredEpisodes>,
{
    // The pass's configuration, read once: every step below reads it through `app.config`, so a
    // change made while the pass runs applies from the next pass.
    let pass = UpgradePass::new(app);
    let app = &pass;
    // The scheduler runs no pass while the engine is off; this covers a change that turned it off
    // between the scheduler's look and this pass's read.
    if !app.config.upgrade.enabled() {
        debug!("upgrade: the upgrade engine is off; skipping the pass");
        return;
    }
    // Every step needs the provider, and the language backfill and consolidation need TMDB.
    if !app.connections.ready_to_run() {
        return;
    }
    // A swap deletes the copies it replaces, so nothing is upgraded until an admin has finished
    // first-start setup.
    if app.store.setup_finished_at().await.is_none() {
        debug!("upgrade: first-start setup is not finished; skipping the pass");
        return;
    }
    // Held to the pass's end, so no switch to another debrid account comes between its listing and
    // its swaps and prunes; while one waits, the pass stops at its next title.
    let _run = app.run_gate.run().await;
    let budget = app.config.upgrade.budget_per_tick.map(|b| b as usize);
    let idle_window = Duration::from_secs(app.config.upgrade.idle_secs);

    // Re-derive the quality of copies that have NONE from their file names (the persisted
    // listings), whatever their origin and whether or not their files are read, BEFORE ranking
    // anything. A copy without a quality is unknown — the lowest — and is upgraded as such, so a
    // copy whose file name shows a high resolution needs its quality first. The
    // same backfill heals a copy added directly whose recorded quality leaves a resolution or
    // source tier untagged that its file names now tag, so a 2160p copy an older parser recorded
    // at resolution 0 isn't replaced as unknown-lowest.
    // The scan loop's account-mirror pass does the same each scan; this covers an upgrade tick that
    // runs before it (e.g. at start-up). It writes nothing when nothing is missing or untagged.
    // Only a record whose torrent's file names are unknown, or list no video file, stays `None`
    // here (and is then unknown-lowest); the scan loop's mirror pass drops a record added directly
    // of the latter kind (files unread, no episodes, no quality) and records it again once its
    // files are back.
    {
        let records = app.store.all_torrents().await;
        let cached = app.store.load_all_infos().await;
        let infos: Vec<&crate::rd_client::TorrentInfo> = cached.values().collect();
        let backfilled =
            crate::tasks::backfill_owned_quality(&app.store, &records, &infos, &|| move_waits(app))
                .await;
        if backfilled.stopped {
            info!("upgrade: {MOVE_WAITS}; ending the pass here");
            return;
        }
    }

    // Within the start-up grace every swap would defer (no read history yet), so don't scrape
    // anything. The scheduler waits the grace out before the first pass, so this is a guard.
    if !app
        .read_activity
        .startup_grace_remaining(idle_window)
        .is_zero()
    {
        debug!("upgrade: start-up grace still running; deferring the pass (cursors unchanged)");
        return;
    }
    // In the day after a language setting or the points changed nothing is replaced (rule 14 of the
    // unread-files design, rule 27 of the points design), and a release staged then would only be
    // dropped again before its swap.
    match app.store.settling(now_secs()).await {
        Ok(true) => {
            debug!("upgrade: {SETTLING}; skipping the pass (cursors unchanged)");
            return;
        }
        Ok(false) => {}
        Err(e) => {
            warn!("upgrade: {SETTLING_UNREAD} ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    }
    // One provider listing for the pass: only owned copies still in the account count as a title's
    // copies. A record outlives its torrent (the user deleted it, or its cache lapsed) until the
    // mirror reaper or the lifecycle drops it, and upgrading such a title would add a release back
    // to an account the copy was removed from. Without a trustworthy listing (a failure, or a
    // suspect wholesale-empty one) nothing can be told apart, so the pass does nothing. It is taken
    // before the queue is built, so budget slots, the attention order and the visit count cover
    // only titles with a copy left. (Each swap checks presence again against its own listing, for a
    // copy deleted while the pass runs: see `apply_upgrade`.)
    let listing = match app.provider.get_torrents().await {
        Ok(listing) => listing,
        Err(e) => {
            warn!("upgrade: provider listing failed ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    if crate::tasks::listing_is_suspect(&app.store, &listing).await {
        warn!(
            "upgrade: provider listing is empty while torrents are known; skipping the pass (cursors unchanged)"
        );
        return;
    }
    let listing = app.listing.get_or_init(|| listing);
    let listed: std::collections::HashSet<String> = listing
        .iter()
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();

    // Read after the quality backfill above, so a copy it just filled is judged on that quality.
    // The queue is worked out from this one read: each title's copies, its representative copy
    // and whether it only came along. An unread library is not an empty one, so a read that fails
    // ends the pass.
    let records = match app.store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!("upgrade: the torrent records could not be read ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    let by_hash: std::collections::HashMap<String, &TorrentRecord> = records
        .iter()
        .map(|(h, r)| (h.to_ascii_lowercase(), r))
        .collect();
    // A title on no list is leaving, and is removed once its delay is over: nothing of the pass is
    // spent on it. Unread lists may hide such a title, or one that only came along, so the pass
    // then stages nothing.
    let (on_a_list, leaving) = match app.store.list_snapshot().await {
        Ok(lists) => crate::keeping::listed_and_leaving(&lists),
        Err(e) => {
            warn!(
                "upgrade: the lists could not be read ({e}); skipping the pass (cursors unchanged)"
            );
            return;
        }
    };
    // A title whose release a move to another account still asks the new account for is left out,
    // as the reconcile run and the episode monitor leave it out: upgrading the copies that arrived
    // would make the ones still to come redundant.
    let moving = match crate::account_move::waiting_titles(&app.store).await {
        Ok(moving) => moving,
        Err(e) => {
            warn!("upgrade: the state of the account move could not be read ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    // A show whose new translation waits to come into force is left out, as the episode monitor
    // leaves it: its copies are about to be placed by the new numbers (`renumber::Refresher::
    // place_again`), so a release searched and read by the numbers in force now would be read
    // otherwise once it came into force. Unread rows could hide such a show, so the pass then
    // stages nothing.
    let numbers_waiting = match shows_whose_numbers_wait(app).await {
        Ok(shows) => shows,
        Err(e) => {
            warn!("upgrade: the episode numberings could not be read ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    // The copies the records give, grouped by title (one per title a torrent holds).
    let groups = crate::tasks::group_owned(&crate::torrents::copies(&records));
    let mut titles = Vec::with_capacity(groups.len());
    for ((mt, tmdb_id), g) in &groups {
        let key = (mt.clone(), *tmdb_id);
        // Left out before the queue, so a leaving title takes no budget slot, and its cursor is
        // left as it was, so it is visited soon once it is back on a list. Rule 27: a title in the
        // library only because it came along inside torrents DMM fetched for other titles gets
        // nothing upgraded while nobody lists it, and is left out the same way.
        match left_alone_for_the_lists(&on_a_list, &leaving, &records, &key) {
            Some(LeftAlone::Leaving) => {
                debug!("upgrade: tmdb {tmdb_id} is on no list and leaving; not upgrading it");
                continue;
            }
            Some(LeftAlone::OnlyCameAlong) => {
                debug!("upgrade: tmdb {tmdb_id} only came along with other titles and nobody lists it; not upgrading it");
                continue;
            }
            None => {}
        }
        if moving.contains(&key) {
            debug!("upgrade: tmdb {tmdb_id} has a release that a move still waits for; not upgrading it");
            continue;
        }
        if *mt == MediaType::Show && numbers_waiting.contains(tmdb_id) {
            debug!("upgrade: tmdb {tmdb_id} waits until its new episode numbers are in force; not upgrading it");
            continue;
        }
        let kind = MediaKind::from(mt);
        // Eligibility is gated on ONE representative record's status — the lexicographically-first
        // hash in the group (`g.hashes` is sorted) — NOT on every record in the group. This is a
        // coarse, order-dependent heuristic: for a show whose episodes are a mix of Pending and
        // Verified, whether the title is considered THIS tick depends on which hash happens to sort
        // first. That's acceptable because it self-corrects across ticks — the per-handler logic
        // re-reads each record's own state (the movie path baselines on every owned copy via
        // `best_owned_quality`; the consolidation path re-reads each episode record), and a season
        // whose representative isn't settled yet simply gets reconsidered on a later tick once it
        // lands Verified. The representative also seeds the movie path's request metadata, so it is
        // the torrent read as a copy of THIS title: a set's first title may be another film.
        let Some(hash) = g.hashes.first().cloned() else {
            continue;
        };
        let Some(rec) = by_hash.get(&hash).and_then(|r| r.copy_of(kind, *tmdb_id)) else {
            continue;
        };
        if rec.status != OwnedStatus::Verified {
            continue; // representative record not settled yet → reconsider next tick
        }
        // The title's copies are those in this pass's listing, plus a `Pending` one (an acquisition
        // `observe` owns, which a lagging listing may not show yet; the handlers wait for it to
        // settle). A title with none is stamped and left out of the queue, before any scrape or
        // TMDB call, so it takes no budget slot. For a title with some copies present and some
        // absent, the handlers baseline, swap and prune among the present ones only: an absent
        // record is left to the mirror reaper and the reconciler (which re-acquires a wanted title
        // whose copy lapsed), and its hash is never staged again (`rank_changes` and the
        // pack-candidate loops skip every owned hash).
        let (present, absent): (Vec<String>, Vec<String>) =
            g.hashes.iter().cloned().partition(|h| {
                let h = h.to_ascii_lowercase();
                listed.contains(&h)
                    || by_hash
                        .get(&h)
                        .is_some_and(|r| r.status == OwnedStatus::Pending)
            });
        if present.is_empty() {
            debug!(
                "upgrade: tmdb {} has no owned copy in the provider account; not upgrading it",
                tmdb_id
            );
            app.store
                .set_upgrade_checked(&g.media_type, *tmdb_id, now_secs())
                .await
                .ok();
            continue;
        }
        titles.push(PassTitle {
            tmdb_id: *tmdb_id,
            media_type: g.media_type.clone(),
            hashes: g.hashes.clone(),
            present,
            absent,
            rec,
            languages: Ok(()),
        });
    }
    // Legacy and mirror records predate `spoken_languages`. A file is judged against the languages
    // of its title, so those of every title that lacks them are fetched, once, before the pass reads
    // what each file counts as ([`decided`]); the staging probes then accept a title's spoken
    // languages under AUDIO_LANGUAGE=original too. A transient TMDB failure defers the title's visit
    // instead of judging and probing it with the original-only rule.
    let mut backfill = LanguageBackfill::new(fetch_details);
    for title in &mut titles {
        if app.run_gate.switch_waiting() {
            info!("upgrade: a move to another debrid account is waiting; ending the pass here");
            return;
        }
        title.languages = backfill
            .run(
                app,
                title.tmdb_id,
                &title.media_type,
                &title.hashes,
                &mut title.rec,
            )
            .await;
    }
    // Titles needing attention go first, then the least-recently-checked.
    let weighed_by = decided_if_read(app).await;
    let slots: Option<std::collections::HashMap<String, crate::store::SelectionEntry>> =
        (app.store.try_all_selection().await)
            .ok()
            .map(|slots| slots.into_iter().collect());
    let mut queue = Vec::with_capacity(titles.len());
    for title in titles {
        let last = app
            .store
            .get_upgrade_checked(&title.media_type, title.tmdb_id)
            .await;
        // Only a copy still in the account can be replaced, so only those make a title one that
        // needs attention: a gone copy of unknown quality must not take an attention slot. Read now,
        // with the languages just fetched.
        let kind = MediaKind::from(&title.media_type);
        let mut attention = Attention::None;
        for h in &title.present {
            let Some(rec) = app.store.get_torrent(h.clone()).await else {
                continue;
            };
            let serving = (slots.as_ref(), title.present.as_slice());
            let asks = attention_of(app, weighed_by, serving, (h, &rec), kind, title.tmdb_id);
            attention = attention.min(asks.unwrap_or(Attention::None));
        }
        queue.push((last, attention, (attention, title)));
    }
    let queued = queue.len();
    let waiting = |wanted: Attention| queue.iter().filter(|(_, a, _)| *a == wanted).count();
    let wrong_sound = waiting(Attention::WrongSound);
    let ruled_out = waiting(Attention::RuledOut);
    let attention = wrong_sound + ruled_out + waiting(Attention::Unchecked);
    let batch = upgrade_batch(queue, budget);
    let visiting = batch.len();
    // The places for releases that failed before go to those whose titles are visited now (ruling
    // 147 of the points plan). One whose title left the library waits no longer.
    let in_library = |key: &UnansweredKey| {
        let media_type = if key.0 {
            MediaType::Movie
        } else {
            MediaType::Show
        };
        groups.contains_key(&(media_type, key.1))
    };
    let visits: std::collections::HashSet<(bool, u64)> = batch
        .iter()
        .map(|(_, title)| (title.media_type == MediaType::Movie, title.tmdb_id))
        .collect();
    with_memo(&TURNS, app, |turns| {
        turns.start(
            RETRIES_PER_PASS,
            |key| in_library(key) && has_failed(app, key),
            |key| visits.contains(&(key.0, key.1)),
        );
    });
    // The titles visited to the end: a release of one of them that has a place and was not asked
    // for gives it up.
    let mut looked_at = std::collections::HashSet::new();
    // Those visited but for a search that failed or an episode given up, with one search answered.
    let mut cut_short = std::collections::HashSet::new();
    info!(
        "upgrade: visiting {} of {} title(s); {} of the {} holding a copy with the wrong sound ({}), of a ruled-out kind ({}), or of unknown or unchecked quality, go first",
        visiting,
        queued,
        batch.iter().filter(|(a, _)| *a != Attention::None).count(),
        attention,
        wrong_sound,
        ruled_out
    );

    for (visited, (_, title)) in batch.into_iter().enumerate() {
        if app.run_gate.switch_waiting() {
            info!("upgrade: a move to another debrid account is waiting; ending the pass here");
            break;
        }
        // Rule 28 of the points design. The titles left keep their cursors, so they were checked
        // longest ago and come first among their like the next time.
        if !app.swaps_left() {
            info!(
                "upgrade: {ENOUGH_REPLACED}; ending the pass here, with {} of the {visiting} title(s) left for the next one",
                visiting - visited
            );
            break;
        }
        let PassTitle {
            tmdb_id,
            media_type,
            hashes,
            present,
            absent,
            rec,
            languages,
        } = title;
        app.faults().clear();
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        app.cut_short.store(false, relaxed);
        app.answered.store(false, relaxed);
        // Skip a title a player is reading, BEFORE stamping the cursor (and before scraping): its
        // swap would only defer, and stamping `upgrade_checked` for it would push it to the back of
        // the queue. The pass carries on with the next title. Only this title's copies count, so a
        // stream of another title, or Jellyfin probing a file an earlier swap this pass added, holds
        // nothing else back. The handlers re-check the exact torrents each swap changes right
        // before it, for a read that starts mid-title.
        if being_read(app, &hashes, idle_window).await {
            debug!(
                "upgrade: tmdb {} has a copy being read; skipping it this pass (cursor unchanged)",
                tmdb_id
            );
            continue;
        }
        let outcome = match languages {
            Err(skip) => Err(skip),
            // Still no language to check a candidate's audio against (TMDB refused the backfill
            // for this id, or its write failed): under AUDIO_LANGUAGE=original every staging probe
            // would pass any audio, so nothing is staged. `NoChange` stamps the cursor (the title
            // isn't parked at the head of the queue), and the next visit backfills again.
            Ok(()) if audio_unchecked_in_group(app, &present, &rec).await => Err(
                UpgradeSkip::NoChange("title languages unknown; audio can't be checked".into()),
            ),
            Ok(()) => match media_type {
                MediaType::Movie => {
                    try_upgrade_movie(app, tmdb_id, &present, &rec, idle_window).await
                }
                MediaType::Show => {
                    try_upgrade_show(app, tmdb_id, &present, &absent, idle_window, &fetch_aired)
                        .await
                }
            },
        };
        if matches!(outcome, Ok(()) | Err(UpgradeSkip::NoChange(_))) {
            let title = (media_type == MediaType::Movie, tmdb_id);
            if !app.cut_short.load(relaxed) {
                looked_at.insert(title);
            } else if app.answered.load(relaxed) {
                cut_short.insert(title);
            }
        }
        match outcome {
            // Evaluated to completion (success or a genuine no-upgrade): advance the cursor.
            Ok(()) => {
                app.store
                    .set_upgrade_checked(&media_type, tmdb_id, now_secs())
                    .await
                    .ok();
            }
            Err(UpgradeSkip::NoChange(reason)) => {
                // "no meaningful upgrade" is the normal outcome for most titles, so this is a debug
                // detail, not a warning — keeps the default-level log clean.
                debug!("upgrade: tmdb {} skipped: {}", tmdb_id, reason);
                app.store
                    .set_upgrade_checked(&media_type, tmdb_id, now_secs())
                    .await
                    .ok();
            }
            // NOT evaluated (a copy it would change is being read / provider unavailable): leave the
            // cursor unstamped so this title is reconsidered next tick rather than skipped for a
            // full wrap.
            Err(UpgradeSkip::Deferred(reason)) => {
                debug!(
                    "upgrade: tmdb {} deferred: {} (cursor unchanged)",
                    tmdb_id, reason
                );
            }
            // The provider queued (and the client deleted) a staging add: every later title's add
            // would be queued too, so end the pass, this title's cursor unstamped like a deferral.
            // A waiting switch stops the pass the same way, at the site that saw it.
            Err(UpgradeSkip::Busy(_)) if move_waits(app) => {
                info!(
                    "upgrade: {MOVE_WAITS}; ending the pass at tmdb {tmdb_id} (cursor unchanged)"
                );
                break;
            }
            Err(UpgradeSkip::Busy(reason)) => {
                // Nor does a pass go on once a language setting or the points have changed
                // ([`may_stage`]).
                if app.store.settling(now_secs()).await.unwrap_or(false) {
                    info!(
                        "upgrade: {SETTLING}; ending the pass at tmdb {tmdb_id} (cursor unchanged)"
                    );
                } else {
                    warn!(
                        "upgrade: the provider is busy ({}); ending the pass at tmdb {} (cursor unchanged)",
                        reason, tmdb_id
                    );
                }
                break;
            }
        }
    }
    with_memo(&TURNS, app, |turns| {
        turns.were_cut_short(|key| cut_short.contains(&(key.0, key.1)));
        turns.end(|key| looked_at.contains(&(key.0, key.1)));
    });
    note_what_failed(app);
    log_never(app);
}

/// Say once a pass how many copies of a ruled-out kind have nothing to replace them, among the
/// titles it visited: the last search for each found nothing that could take its place, and it stays
/// until one does (rule 22 of the points design). A copy that a release may replace once it has its
/// turn ([`Turns`]) is not among them.
fn log_never(app: &UpgradePass<'_>) {
    let waiting = lock(&app.waiting_for_a_pack);
    let nothing_replaces = lock(&app.nothing_replaces);
    let copies = nothing_replaces.iter();
    let copies = copies.filter(|(hash, _)| !waiting.contains(hash)).count();
    if copies > 0 {
        info!(
            "upgrade: {copies} copies of a kind an admin ruled out have nothing to replace them; they stay until a release turns up"
        );
    }
}

/// Whether a title holds a settled (`Verified`) copy the upgrade pass should look at first: one with
/// no recorded quality, an unknown quality ([`points::is_unknown_quality`]: an untagged resolution
/// or source tier), or tracks that could not be checked (`unverified`). These are the copies the
/// pass replaces with any known, checked release of as many points, so waiting a full rotation of
/// the library for them leaves a bad copy in place for no reason. A `Pending` copy is `observe`'s.
fn needs_attention<'a>(records: impl IntoIterator<Item = &'a TitleCopy>) -> bool {
    records
        .into_iter()
        .filter(|r| r.status == OwnedStatus::Verified)
        .any(|r| match &r.quality {
            None => true,
            Some(q) => q.unverified || points::is_unknown_quality(q),
        })
}

/// How soon a pass visits a title (rule 25 of the unread-files design, rule 28 of the points
/// design), in visiting order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Attention {
    /// It holds a file with the wrong sound.
    WrongSound,
    /// It holds a file of a ruled-out kind that the pass may replace.
    RuledOut,
    /// It holds a file that was read and is unchecked, or a copy [`needs_attention`] names.
    Unchecked,
    None,
}

/// Whether a slot that names the hash `names` may be served by the torrent `hash`: it names that
/// torrent, names no copy in the account, or does not exist. The pass looks for a replacement of a
/// file for such a slot alone, as [`pack_episodes`] sorts them.
pub(super) fn may_serve_the_slot(
    hash: &str,
    names: Option<&str>,
    present: impl Fn(&str) -> bool,
) -> bool {
    names.is_none_or(|names| names.eq_ignore_ascii_case(hash) || !present(names))
}

/// How soon the copy of the title `kind` `tmdb_id` in `rec`, the record of the torrent `hash`, asks
/// for a visit. Every file placed on the title counts, not only the one the copy takes its quality
/// from, but a file with the wrong sound only for a slot it may still serve, as the file the torrent
/// serves the episode from ([`crate::selection::episode_file`]) and as [`pack_episodes`]
/// asks it: one that names the torrent, names no copy in the account (`present`, the title's
/// torrents there), or does not exist. `slots` is the `selection` table, `None` when it could not
/// be read, and then every such file counts. A file of a ruled-out kind counts for such a slot too,
/// unless an admin keeps it or it still has to be read. `None` when the torrent has no settled copy
/// of the title.
fn attention_of(
    app: &UpgradePass<'_>,
    decided: Option<&crate::selection::DecidedTables>,
    (slots, present): (
        Option<&std::collections::HashMap<String, crate::store::SelectionEntry>>,
        &[String],
    ),
    (hash, rec): (&str, &TorrentRecord),
    kind: MediaKind,
    tmdb_id: u64,
) -> Option<Attention> {
    let rec = weighed(app, decided, hash, rec, kind, tmdb_id);
    let copy = copy_in(&rec, kind, tmdb_id).filter(|c| c.status == OwnedStatus::Verified)?;
    let title = crate::torrents::TitleRef { kind, tmdb_id };
    let files = || {
        let files = rec.read_files().iter();
        files.filter(|f| f.placement.title() == Some(title))
    };
    let may_serve = |slot: &String| {
        slots.is_none_or(|slots| {
            let names = slots.get(slot).map(|entry| entry.hash.as_str());
            may_serve_the_slot(hash, names, |other| {
                present.iter().any(|h| h.eq_ignore_ascii_case(other))
            })
        })
    };
    let prefs = &app.config.acquisition.prefs;
    // Of the files a torrent holds of one episode, only the one it serves it from.
    let serves: std::collections::HashMap<String, String> = match (kind, decided) {
        (MediaKind::Series, Some(decided)) => {
            crate::selection::episode_files(&decided.judged, hash, &rec, tmdb_id, None, prefs)
                .into_iter()
                .map(|((season, episode), serving)| {
                    let slot = crate::store::episode_slot(tmdb_id, season, episode);
                    (slot, serving.file.path.clone())
                })
                .collect()
        }
        _ => Default::default(),
    };
    let may_serve = |f: &FileRecord, slot: &String| {
        serves.get(slot).is_none_or(|p| *p == f.path) && may_serve(slot)
    };
    let wrong_sound = |f: &FileRecord| {
        decided.is_some_and(|decided| {
            crate::languages::slots_of(&f.placement).iter().any(|slot| {
                may_serve(f, slot)
                    && decided.judged.standing(hash, &f.path, slot) == Standing::WrongSound
            })
        })
    };
    let ruled_out = |f: &FileRecord| {
        let quality = served_quality(f.quality.as_ref(), &f.path);
        quality.is_some_and(|q| points::is_ruled_out(&q, prefs))
            && crate::languages::slots_of(&f.placement).iter().any(|slot| {
                may_serve(f, slot)
                    && decided.is_some_and(|decided| {
                        decided.judged.standing(hash, &f.path, slot) != Standing::Kept
                    })
            })
    };
    let unchecked = |f: &FileRecord| f.quality.as_ref().is_some_and(|q| q.unverified);
    Some(if files().any(wrong_sound) {
        Attention::WrongSound
    } else if files().any(ruled_out) {
        Attention::RuledOut
    } else if files().any(unchecked) || needs_attention([&copy]) {
        Attention::Unchecked
    } else {
        Attention::None
    })
}

/// This pass's titles, in visiting order, from `queue` = `(last_checked, attention, title)`: by
/// [`Attention`], then least-recently-checked first (ties keep the queue's order). With no budget,
/// or one covering the queue, every title is visited. A smaller budget gives half of itself (rounded
/// down) to the titles that need attention, those with the wrong sound first, and the rest to the
/// remaining titles checked least recently, attention or not — so attention titles that never find
/// a better copy can't crowd the others out of a capped pass.
fn upgrade_batch<T>(mut queue: Vec<(u64, Attention, T)>, budget: Option<usize>) -> Vec<T> {
    let budget = budget.unwrap_or(usize::MAX);
    queue.sort_by_key(|(last, attention, _)| (*attention, *last)); // stable
    if budget < queue.len() {
        let needing = queue.partition_point(|(_, a, _)| *a != Attention::None);
        let mut rest = queue.split_off(needing.min(budget / 2));
        rest.sort_by_key(|(last, ..)| *last);
        rest.truncate(budget - queue.len());
        queue.extend(rest);
        queue.sort_by_key(|(last, attention, _)| (*attention, *last));
    }
    queue.into_iter().map(|(.., t)| t).collect()
}

/// Why a site of the pass stops once a switch to another debrid account waits for the run gate.
pub(super) const MOVE_WAITS: &str = "a move to another debrid account is waiting";

/// Whether a switch to another debrid account waits for the run gate (decision 2 of the account
/// move). Each site that loops over candidates, episodes, packs or seasons asks before its next one,
/// and then stops the pass as a busy provider does ([`UpgradeSkip::Busy`]), the title's cursor
/// unstamped: what it had in hand is settled and recorded, and the rest waits for the next pass.
pub(super) fn move_waits(app: &AppState) -> bool {
    app.run_gate.switch_waiting()
}

/// Why the pass stages nothing while it cannot tell whether [`SETTLING`] holds.
const SETTLING_UNREAD: &str =
    "when a language setting or the points last changed could not be read";

/// Asked by every site of the pass right before it stages a release, so that none is added, checked
/// and deleted only because its swap could not be made. In the day after a language setting or the
/// points changed (rule 14 of the unread-files design, rule 27 of the points design) the pass stops
/// as at a busy provider. While the cached file lists cannot be read the title is deferred, since a
/// swap is judged by them ([`undone_by_dedup`]). Once they have been read in a pass they are not
/// read again for this question: the swap reads them anyway. An admin's pick does not ask
/// ([`stage_pick`]).
pub(super) async fn may_stage(app: &UpgradePass<'_>) -> Result<(), UpgradeSkip> {
    use std::sync::atomic::Ordering::Relaxed;
    let settling = app.store.settling(now_secs()).await;
    if settling.map_err(|e| UpgradeSkip::Deferred(format!("{SETTLING_UNREAD} ({e})")))? {
        return Err(UpgradeSkip::Busy(SETTLING.into()));
    }
    if app.infos_readable.load(Relaxed) {
        return Ok(());
    }
    match app.store.try_all_infos().await {
        Ok(_) => {
            app.infos_readable.store(true, Relaxed);
            Ok(())
        }
        Err(e) => {
            warn!("upgrade: the cached file lists could not be read ({e}); nothing is staged until they can be");
            Err(UpgradeSkip::Deferred(
                "the cached file lists could not be read".into(),
            ))
        }
    }
}

/// The shows, by TMDB id, whose `numbering` row has a read that is not in force yet: their copies
/// are about to be placed by the new numbers.
pub(super) async fn shows_whose_numbers_wait(
    app: &AppState,
) -> Result<std::collections::HashSet<u64>, crate::error::AppError> {
    Ok(app
        .store
        .numbering_rows()
        .await?
        .into_iter()
        .filter(|(_, row)| row.read != row.in_force)
        .map(|(show, _)| show)
        .collect())
}

#[cfg(test)]
mod tests;
