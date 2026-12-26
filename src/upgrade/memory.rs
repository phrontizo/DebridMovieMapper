//! What the engine remembers of releases between passes, for as long as the process runs.

use super::checks::PackFiles;
use super::copies::ReadFiles;
use super::pass::{lock, UpgradePass};
use crate::acquire::FoundFor;
use crate::app_state::AppState;
use crate::now_unix_secs as now_secs;
use crate::points;
use crate::release;
use crate::scraper::MediaKind;
use crate::short_hash;
use tracing::info;

/// Consolidation candidates that staged and turned out unusable as a pack for a season
/// (multi-season, or missing one of its aired episodes), as `(tmdb_id, season, lowercased hash)`. A
/// torrent's files never change and a season's aired set only grows, so such a candidate is skipped
/// without staging for the rest of the process's life (staging it again would only repeat the add +
/// poll + delete on every visit). In memory only: kept out of the
/// acquisition blacklist, which would also keep the pack from being acquired for one of its
/// episodes. Only consolidation reads it: a pack it cannot use may still replace a pack whole
/// ([`replace_pack`]). Scoped to one `AppState` (by its
/// `engine`; a `Weak` keeps the address from being reused), so separate states never share
/// entries.
static NOT_SEASON_PACKS: std::sync::Mutex<PackMemo> = std::sync::Mutex::new(Vec::new());

/// Packs with a file a swap would put in a slot whose tracks cannot be parsed
/// ([`check_staged_pack`], ruling AA of the unread-files plan), as `(tmdb_id, season, lowercased
/// hash)`. Their files never change, so neither consolidation nor a pack's replacement stages one
/// again for the season until a restart. In memory only, and scoped as [`NOT_SEASON_PACKS`] is.
static UNREADABLE_PACKS: std::sync::Mutex<PackMemo> = std::sync::Mutex::new(Vec::new());

/// Packs a consolidation deleted because a file of theirs is worth less than their name said, as
/// `(tmdb_id, season, lowercased hash)`, each with the points it was judged by (rule 17 of the
/// points design). A search ranks a pack by one of its files, which can be another than that one, so
/// without this it would be staged again on every visit. Under other points it is a candidate
/// again. The owned copies can get worse meanwhile (an episode `observe` reaps, or a user deletes,
/// fetched again at what is cached), and a pack dropped for a file below the old copy then waits
/// for a restart: a consolidation is put off, and no copy is lost. In memory only, and scoped as
/// [`NOT_SEASON_PACKS`] is.
static LESSER_PACKS: std::sync::Mutex<Memo<LesserPacks>> = std::sync::Mutex::new(Vec::new());

/// What [`LESSER_PACKS`] holds for one `AppState`.
type LesserPacks = std::collections::HashMap<(u64, u32, String), points::Points>;

/// What the packs [`replace_pack`] staged and did not swap in were found to hold, by `(tmdb_id,
/// season, lowercased hash)`. A pack's files never change, so one that lacks an episode, or whose
/// file falls short of its name, is judged by this from then on, against whatever the pack it would
/// replace serves on that day, and not staged again to find the same. In memory only, and scoped as
/// [`NOT_SEASON_PACKS`] is.
static PACKS_FOUND: std::sync::Mutex<Memo<PacksFound>> = std::sync::Mutex::new(Vec::new());

/// What [`PACKS_FOUND`] holds for one `AppState`.
type PacksFound = std::collections::HashMap<(u64, u32, String), PackFound>;

/// What a pack staged for one season of a show holds.
#[derive(Debug, Clone)]
pub(super) struct PackFound {
    /// The season's episodes it supplies. Empty for a pack of several seasons, which replaces none.
    pub(super) episodes: std::collections::HashSet<u32>,
    /// The file it would have put in the slot of an episode, by its names or as it was read.
    pub(super) files: std::collections::HashMap<u32, crate::languages::FoundFile>,
}

/// A memory of packs per `AppState` ([`NOT_SEASON_PACKS`], [`UNREADABLE_PACKS`]).
type PackMemo = Memo<std::collections::HashSet<(u64, u32, String)>>;

/// A memory per `AppState`, kept for the process's life.
type Memo<T> = Vec<(std::sync::Weak<crate::acquire::AcquisitionEngine>, T)>;

/// A title, as `(is a film, TMDB id)`, and a release's lowercased hash: what [`UNANSWERED`] counts
/// by.
pub(super) type UnansweredKey = (bool, u64, String);

/// On how many passes a release gave no answer for a title, as [`UnansweredKey`]s: a read of its file
/// failed transiently, its add or the first lookup after it failed at the debrid service, or a
/// passing fault kept it from being judged ([`stage_for_the_pass`], ruling 61 of the points plan). A
/// check that never answers would end the title's visit on every pass, so the releases below it
/// would never be tried, and each such release would use up an add of every pass. An answer ends the
/// count ([`note_answered`]).
/// From [`UNANSWERED_PASSES`] on, the upgrade pass passes it over for the title (ruling AL of the
/// unread-files plan) for a week after the last of them, and the count then starts from nothing, as
/// one does that never got so far a week after its last pass (ruling 62). Older entries are dropped
/// at each note. Scoped as [`NOT_SEASON_PACKS`] is. A pick neither counts nor asks: an admin chose
/// that release.
pub(super) static UNANSWERED: std::sync::Mutex<
    Memo<std::collections::HashMap<UnansweredKey, Unanswered>>,
> = std::sync::Mutex::new(Vec::new());

/// What [`UNANSWERED`] holds of a release.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Unanswered {
    /// On how many passes it gave no answer.
    passes: u32,
    /// When it last gave none.
    pub(super) last: u64,
}

/// After how many passes on which a release gave no answer [`UNANSWERED`] passes it over.
const UNANSWERED_PASSES: u32 = 3;

/// When a release staged for a title turned out to be of no use, and for what ([`NoUse`]): it was
/// not ready, its tracks cannot be read, or it has no file for what was wanted. The pass deletes
/// such a release without blacklisting it, and it would stage it again the next time: 60 of them
/// would use up the adds of every pass ([`ADDS_PER_PASS`]), and the titles behind them would never
/// be reached. So the pass passes it over for that use of the title for a week (rulings 51 and 55
/// of the points plan). Older entries are dropped at each note. Scoped as [`NOT_SEASON_PACKS`] is.
/// A fetch and a pick neither note nor ask. What a release staged as a pack was found to hold is
/// kept elsewhere ([`PACKS_FOUND`], [`NOT_SEASON_PACKS`], [`LESSER_PACKS`]).
pub(super) static OF_NO_USE: std::sync::Mutex<
    Memo<std::collections::HashMap<(UnansweredKey, NoUse), u64>>,
> = std::sync::Mutex::new(Vec::new());

/// When a release the upgrade pass staged for a title last failed there, whatever for: it did not
/// pass its check, was worth less than its name, or was dropped before its swap. [`OF_NO_USE`] and
/// [`UNANSWERED`] pass a release over for a week, and then every such release is due again at once.
/// So for [`FAILS_FOR`] after it last failed, or until it passes, a release is one of the
/// [`RETRIES_PER_PASS`] a pass tries, and the rest of the adds are left for the others (ruling 97 of
/// the points plan). It is noted at the end of a pass in which the debrid service took an add
/// ([`note_what_failed`]). Older entries are dropped at each note. Scoped as [`NOT_SEASON_PACKS`] is.
/// A pick neither notes nor asks.
pub(super) static FAILED: std::sync::Mutex<Memo<std::collections::HashMap<UnansweredKey, u64>>> =
    std::sync::Mutex::new(Vec::new());

/// For how many seconds after it last failed a release counts as one that failed ([`FAILED`]).
const FAILS_FOR: u64 = 30 * 86_400;

/// How the releases that failed before share the places a pass has for them ([`RETRIES_PER_PASS`]):
/// one that finds no place joins a queue, and those that have waited longest have the places of the
/// next pass (ruling 134 of the points plan). Without it the places went to whichever were visited
/// first, which are nearly the same on every pass, and a good release behind them waited until its
/// entry in [`FAILED`] lapsed.
#[derive(Debug)]
pub(super) struct Turns<K> {
    /// Those that wait, the one that has waited longest first.
    queue: std::collections::VecDeque<K>,
    /// Those of the queue that have a place in this pass and have not asked for it yet.
    reserved: std::collections::HashSet<K>,
    /// Those of the queue whose place was kept once already though they did not ask for it, because
    /// the visit of their title was cut short ([`Self::were_cut_short`]).
    kept: std::collections::HashSet<K>,
    /// How many places of this pass are left for the others.
    free: usize,
}

impl<K> Default for Turns<K> {
    fn default() -> Self {
        Turns {
            queue: Default::default(),
            reserved: Default::default(),
            kept: Default::default(),
            free: 0,
        }
    }
}

impl<K: Clone + Eq + std::hash::Hash> Turns<K> {
    /// Start a pass with so many `places`. Whoever does not `count` any more leaves the queue. The
    /// first of those whose title the pass `visits` have a place each, and the others wait where
    /// they are.
    pub(super) fn start(
        &mut self,
        places: usize,
        counts: impl Fn(&K) -> bool,
        visits: impl Fn(&K) -> bool,
    ) {
        self.kept.retain(&counts);
        self.queue.retain(counts);
        let visited = self.queue.iter().filter(|key| visits(key));
        self.reserved = visited.take(places).cloned().collect();
        self.free = places - self.reserved.len();
    }

    /// Whether `key`, which is about to be tried, has a place: its own, and it leaves the queue, or
    /// one of those left for the others. With neither it is not tried, and joins the queue at the
    /// back unless it waits there already.
    pub(super) fn takes(&mut self, key: &K) -> bool {
        if self.reserved.remove(key) {
            self.leave(key);
            return true;
        }
        if self.free > 0 {
            self.free -= 1;
            return true;
        }
        if !self.queue.contains(key) {
            self.queue.push_back(key.clone());
        }
        false
    }

    /// Before the pass ends: `cut_short` says whose title was visited, but with a search that failed
    /// or an episode given up. One of those that had a place and did not ask for it keeps it once,
    /// and the second time it leaves the queue. Its release may no longer be offered at all, and a
    /// show is searched whole while it has a place, so it would be so on every pass on which one of
    /// its searches failed. A visit none of whose searches was answered is no such visit: it costs
    /// few searches, and says nothing of what is offered.
    pub(super) fn were_cut_short(&mut self, cut_short: impl Fn(&K) -> bool) {
        let unasked: Vec<K> = (self.reserved.iter())
            .filter(|key| cut_short(key))
            .cloned()
            .collect();
        for key in unasked {
            if !self.kept.insert(key.clone()) {
                self.reserved.remove(&key);
                self.leave(&key);
            }
        }
    }

    /// End the pass. One that had a place and did not ask for it leaves the queue when the pass
    /// `looked_at` its title to the end, since no search offers it any more, or it is passed over
    /// for another reason. One whose title the pass did not get to, or not to the end of, keeps its
    /// turn, unless [`Self::were_cut_short`] took it.
    pub(super) fn end(&mut self, looked_at: impl Fn(&K) -> bool) {
        for key in std::mem::take(&mut self.reserved) {
            if looked_at(&key) {
                self.leave(&key);
            }
        }
    }

    /// Whether one of those `of` a title has a place of its own that it has not asked for yet.
    pub(super) fn has_a_place(&self, of: impl Fn(&K) -> bool) -> bool {
        self.reserved.iter().any(of)
    }

    fn leave(&mut self, key: &K) {
        self.queue.retain(|waits| waits != key);
        self.kept.remove(key);
    }
}

/// The [`Turns`] of the releases in [`FAILED`], which last from pass to pass. Scoped as
/// [`NOT_SEASON_PACKS`] is.
pub(super) static TURNS: std::sync::Mutex<Memo<Turns<UnansweredKey>>> =
    std::sync::Mutex::new(Vec::new());

/// What a release in [`OF_NO_USE`] is of no use for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum NoUse {
    /// For the title at all: it was not ready, its tracks cannot be read, or it has no file for the
    /// film.
    Title,
    /// As the single of any episode of the show: it holds several, or none. It may be a good pack.
    Single,
    /// As the single of this episode, of which it has no file: it holds another one, whose single it
    /// may be.
    Episode((u32, u32)),
}

/// When a search last found nothing for a file that has no reading to note it on, such as an AVI,
/// by the torrent's lowercased hash and the file's path (ruling 52 of the points plan,
/// [`due_a_search`]). A row among the readings would say that the file was read. Entries of over a
/// week say nothing more and are dropped at each note. Scoped as [`NOT_SEASON_PACKS`] is, so a
/// restart costs one search more.
pub(super) static SEARCHED_UNREAD: std::sync::Mutex<
    Memo<std::collections::HashMap<(String, String), u64>>,
> = std::sync::Mutex::new(Vec::new());

/// Whether what was noted at `at` still holds: for a week ([`OF_NO_USE`], [`SEARCHED_UNREAD`],
/// [`UNANSWERED`]).
fn within_the_week(at: u64) -> bool {
    crate::languages::within_the_week(at, now_secs())
}

/// Put `key` in `map` with the time it is now, and drop the entries of over a week.
pub(super) fn note_for_a_week<K: Eq + std::hash::Hash>(
    map: &mut std::collections::HashMap<K, u64>,
    key: K,
) {
    map.retain(|_, at| within_the_week(*at));
    map.insert(key, now_secs());
}

/// Run `f` on this `AppState`'s entry of `memo`, dropping the entries of states that are gone.
pub(super) fn with_memo<T: Default, R>(
    memo: &std::sync::Mutex<Memo<T>>,
    app: &AppState,
    f: impl FnOnce(&mut T) -> R,
) -> R {
    let mut memo = lock(memo);
    memo.retain(|(w, _)| w.strong_count() > 0);
    let me = std::sync::Arc::as_ptr(&app.engine);
    let i = match memo.iter().position(|(w, _)| std::ptr::eq(w.as_ptr(), me)) {
        Some(i) => i,
        None => {
            memo.push((std::sync::Arc::downgrade(&app.engine), T::default()));
            memo.len() - 1
        }
    };
    f(&mut memo[i].1)
}

/// Whether `hash` already staged as unusable for `season` ([`NOT_SEASON_PACKS`]).
pub(super) fn known_not_a_season_pack(
    app: &AppState,
    tmdb_id: u64,
    season: u32,
    hash: &str,
) -> bool {
    with_memo(&NOT_SEASON_PACKS, app, |m| {
        m.contains(&(tmdb_id, season, hash.to_ascii_lowercase()))
    })
}

/// Remember that `hash` is unusable as a pack for `season` ([`NOT_SEASON_PACKS`]).
pub(super) fn remember_not_a_season_pack(app: &AppState, tmdb_id: u64, season: u32, hash: &str) {
    with_memo(&NOT_SEASON_PACKS, app, |m| {
        m.insert((tmdb_id, season, hash.to_ascii_lowercase()));
    });
}

/// Whether `pack`, a key of [`LESSER_PACKS`], was deleted for a file worth less than its name said
/// under the points of this pass.
pub(super) fn known_lesser_pack(app: &UpgradePass<'_>, (show, season, hash): PackKey) -> bool {
    let key = (show, season, hash.to_ascii_lowercase());
    with_memo(&LESSER_PACKS, app, |m| {
        m.get(&key) == Some(&app.config.acquisition.prefs.points)
    })
}

/// Remember that `pack` was deleted for such a file ([`LESSER_PACKS`]).
pub(super) fn remember_lesser_pack(app: &UpgradePass<'_>, (show, season, hash): PackKey) {
    let key = (show, season, hash.to_ascii_lowercase());
    let points = app.config.acquisition.prefs.points.clone();
    with_memo(&LESSER_PACKS, app, |m| m.insert(key, points));
}

/// What `pack` was found to hold when [`replace_pack`] dropped it ([`PACKS_FOUND`]).
pub(super) fn pack_found_before(
    app: &AppState,
    (show, season, hash): PackKey,
) -> Option<PackFound> {
    let key = (show, season, hash.to_ascii_lowercase());
    with_memo(&PACKS_FOUND, app, |m| m.get(&key).cloned())
}

/// Remember what `pack` was `found` to hold ([`PACKS_FOUND`]).
pub(super) fn remember_pack_found(app: &AppState, (show, season, hash): PackKey, found: PackFound) {
    let key = (show, season, hash.to_ascii_lowercase());
    with_memo(&PACKS_FOUND, app, |m| m.insert(key, found));
}

/// The releases of `found`, by lowercased hash, that [`replace_pack`] staged for `season` of `show`
/// and found to be no single: a pack whose name does not say so, which the per-episode phases would
/// stage once more to find the same.
pub(super) fn found_to_be_packs(
    app: &AppState,
    (show, season): (u64, u32),
    found: &[release::RawCandidate],
) -> Vec<String> {
    let hashes = found.iter().map(|c| c.info_hash.to_ascii_lowercase());
    hashes
        .filter(|hash| {
            pack_found_before(app, (show, season, hash)).is_some_and(|f| f.episodes.len() != 1)
        })
        .collect()
}

/// A pack for one season of a show: the show's TMDB id, the season and the pack's hash.
type PackKey<'a> = (u64, u32, &'a str);

/// What is stored of the files of the pack `hash` once [`check_staged_pack`] has read them. `None`
/// when a file the swap puts in a slot is still to be read, because its reading could not be
/// written or read back: that says nothing of the pack, so it is dropped and not remembered.
pub(super) async fn read_of_pack(
    app: &UpgradePass<'_>,
    hash: &str,
    files: &PackFiles,
) -> Option<ReadFiles> {
    let (read, _) = app.store.try_languages_of(hash).await.ok()?;
    let points = &app.config.acquisition.prefs.points;
    let is_read = |path: &String| {
        let reading = read.get(path).and_then(Option::as_ref);
        reading.is_some_and(|reading| reading.judges_a_staged_file(path, points))
    };
    let every_slot = files.in_slots.iter().all(|(_, path)| is_read(path));
    every_slot.then_some(read)
}

/// Whether `hash` was deleted for `season` for a file whose tracks cannot be parsed
/// ([`UNREADABLE_PACKS`]).
pub(super) fn known_unreadable_pack(app: &AppState, tmdb_id: u64, season: u32, hash: &str) -> bool {
    with_memo(&UNREADABLE_PACKS, app, |m| {
        m.contains(&(tmdb_id, season, hash.to_ascii_lowercase()))
    })
}

/// Remember that `hash` was deleted for `season` for a file whose tracks cannot be parsed
/// ([`UNREADABLE_PACKS`]).
pub(super) fn remember_unreadable_pack(app: &AppState, tmdb_id: u64, season: u32, hash: &str) {
    with_memo(&UNREADABLE_PACKS, app, |m| {
        m.insert((tmdb_id, season, hash.to_ascii_lowercase()));
    });
}

/// The key of the release `hash` for the title `kind` `tmdb_id` in [`UNANSWERED`].
pub(super) fn unanswered_key(kind: MediaKind, tmdb_id: u64, hash: &str) -> UnansweredKey {
    (kind == MediaKind::Movie, tmdb_id, hash.to_ascii_lowercase())
}

/// Whether the check of `hash` for the title `kind` `tmdb_id` gave no answer on
/// [`UNANSWERED_PASSES`] passes, so the pass passes it over ([`UNANSWERED`]).
fn never_answers(app: &AppState, kind: MediaKind, tmdb_id: u64, hash: &str) -> bool {
    let key = unanswered_key(kind, tmdb_id, hash);
    with_memo(&UNANSWERED, app, |m| {
        m.get(&key)
            .is_some_and(|noted| noted.passes >= UNANSWERED_PASSES && within_the_week(noted.last))
    })
}

/// Whether the release `hash` was of no use to the title `kind` `tmdb_id` for `what` within the last
/// week ([`OF_NO_USE`]).
fn was_of_no_use(app: &AppState, kind: MediaKind, tmdb_id: u64, hash: &str, what: NoUse) -> bool {
    let key = (unanswered_key(kind, tmdb_id, hash), what);
    let at = with_memo(&OF_NO_USE, app, |m| m.get(&key).copied());
    at.is_some_and(within_the_week)
}

/// Whether the pass stages the release `hash` for nothing of the title `kind` `tmdb_id` for now: its
/// check never answers ([`never_answers`]), it was of no use lately ([`was_of_no_use`]), or a fault
/// kept it from being judged earlier in this visit ([`UpgradePass::faulted`]). Asked by
/// [`rank_changes`] for films and episodes, and by each site that stages a pack.
pub(super) fn passed_over_for_now(
    app: &UpgradePass<'_>,
    kind: MediaKind,
    tmdb_id: u64,
    hash: &str,
) -> bool {
    never_answers(app, kind, tmdb_id, hash)
        || was_of_no_use(app, kind, tmdb_id, hash, NoUse::Title)
        || app.faulted_here(hash)
}

/// Whether the release `hash` turned out within the last week to be no single of the show `tmdb_id`,
/// or none of `episode` ([`OF_NO_USE`]).
pub(super) fn was_no_single_of(
    app: &AppState,
    tmdb_id: u64,
    hash: &str,
    episode: (u32, u32),
) -> bool {
    let was = |what| was_of_no_use(app, MediaKind::Series, tmdb_id, hash, what);
    was(NoUse::Single) || was(NoUse::Episode(episode))
}

/// Note that the release `hash`, staged for the title `kind` `tmdb_id`, was of no use for `what`
/// ([`OF_NO_USE`]). A pick's pass notes nothing.
pub(super) fn note_of_no_use(
    app: &UpgradePass<'_>,
    kind: MediaKind,
    tmdb_id: u64,
    hash: &str,
    what: NoUse,
) {
    if app.counts_unanswered {
        let key = (unanswered_key(kind, tmdb_id, hash), what);
        with_memo(&OF_NO_USE, app, |m| note_for_a_week(m, key));
    }
}

/// Whether `info` lists files and none of them is a video, so no lookup will show one.
pub(super) fn lists_no_video(info: &crate::rd_client::TorrentInfo) -> bool {
    let is_video = |f: &crate::rd_client::TorrentFile| crate::vfs::is_video_file(&f.path);
    !info.files.is_empty() && !info.files.iter().any(is_video)
}

/// Asked of a release `hash` that could not be staged in place of a copy of a ruled-out kind: when
/// the debrid service refused its add with a 403, it is not asked for again for a week for what it
/// was found for, `found_for` of `title`. Such a copy is replaced by any allowed release, so the
/// first refused one would be asked for on every pass. Whether the refusal is about the release or
/// about the account, nobody can tell ([`note_what_failed`]).
pub(super) fn note_a_refusal(
    app: &UpgradePass<'_>,
    title: &crate::keeping::TitleKey,
    found_for: &FoundFor,
    hash: &str,
) {
    let key = unanswered_key(MediaKind::from(&title.0), title.1, hash);
    if lock(&app.forbidden).contains(&key) {
        (app.engine).note_undone_upgrade(title, found_for.clone(), hash);
    }
}

/// End the count of [`UNANSWERED`] for the release `hash` and the title `kind` `tmdb_id`: its check
/// gave an answer. A pick's pass ends none.
pub(super) fn note_answered(app: &UpgradePass<'_>, kind: MediaKind, tmdb_id: u64, hash: &str) {
    if app.counts_unanswered {
        let key = unanswered_key(kind, tmdb_id, hash);
        with_memo(&UNANSWERED, app, |m| m.remove(&key));
    }
}

/// Count that the release `hash` gave no answer for the title `kind` `tmdb_id` in this pass, once a
/// pass ([`UNANSWERED`]). A pick's pass counts nothing.
pub(super) fn note_unanswered(app: &UpgradePass<'_>, kind: MediaKind, tmdb_id: u64, hash: &str) {
    let key = unanswered_key(kind, tmdb_id, hash);
    if !app.counts_unanswered {
        return;
    }
    let mut seen = lock(&app.unanswered);
    if !seen.insert(key.clone()) {
        return;
    }
    let passes = with_memo(&UNANSWERED, app, |m| {
        m.retain(|_, noted| within_the_week(noted.last));
        let noted = m.entry(key).or_default();
        noted.passes += 1;
        noted.last = now_secs();
        noted.passes
    });
    if passes == UNANSWERED_PASSES {
        info!(
            "upgrade: {kind:?} tmdb {tmdb_id} {} gave no answer on {passes} passes; it is passed over and the releases below it are tried for a week",
            short_hash(hash)
        );
    }
}

/// Whether the release of `key` failed for its title within the last [`FAILS_FOR`] and has not passed
/// since ([`FAILED`]).
pub(super) fn has_failed(app: &AppState, key: &UnansweredKey) -> bool {
    let at = with_memo(&FAILED, app, |m| m.get(key).copied());
    at.is_some_and(still_fails)
}

/// Whether a release that last failed at `at` still counts as one that failed.
fn still_fails(at: u64) -> bool {
    now_secs().saturating_sub(at) < FAILS_FOR
}

/// At the end of a pass, note the releases it staged that did not pass ([`FAILED`]), and count a 403
/// to an add as a release that gave no answer ([`UNANSWERED`]). Neither is done for a pass in which
/// the debrid service took no add at all: that is about the account or the moment, and says nothing
/// of a release (ruling 98 of the points plan).
pub(super) fn note_what_failed(app: &UpgradePass<'_>) {
    let relaxed = std::sync::atomic::Ordering::Relaxed;
    if !app.counts_unanswered || !app.took_an_add.load(relaxed) {
        return;
    }
    for (is_film, tmdb_id, hash) in std::mem::take(&mut *lock(&app.forbidden)) {
        let kind = if is_film {
            MediaKind::Movie
        } else {
            MediaKind::Series
        };
        note_unanswered(app, kind, tmdb_id, &hash);
    }
    let failed = std::mem::take(&mut *lock(&app.not_passed));
    with_memo(&FAILED, app, |m| {
        m.retain(|_, at| still_fails(*at));
        m.extend(failed.into_keys().map(|key| (key, now_secs())));
    });
}

#[cfg(test)]
mod tests;
