//! The Settings page's points: the six tables of the kinds, their save, and the screen that says
//! what a change does to the copies in the library before it is saved. The rule numbers are those of
//! the design `docs/superpowers/specs/2026-12-21-points-design.md`.
//!
//! The screen keeps nothing on the server. Its form carries the values it asks about, the
//! fingerprint of the points they change ([`DRAWN`]), and the other settings its counts were made
//! under ([`Under`]), so a save another admin made meanwhile is seen when it is confirmed.

use super::{
    carries_no_fingerprint, drawn_stale, is_ticked, not_saved, refused, saved, Group, GroupRefusal,
    SETTINGS,
};
use crate::app_state::{AppState, SettingsNotChanged};
use crate::config::{Config, QualityPrefs};
use crate::corrections::AllCorrections;
use crate::error::AppError;
use crate::keeping::TitleKey;
use crate::languages::{slots_of, Judged};
use crate::points::{
    kind_words, revalued, AKind, Channels, Codec, Picture, Points, Rank, Resolution, Sound, Source,
    KIND_FIELDS,
};
use crate::rd_client::{Torrent, TorrentInfo};
use crate::scraper::MediaKind;
use crate::selection::{
    episode_files, files_a_slot_can_name, plan_slots, served_quality, DecidedTables, EpisodeFile,
};
use crate::settings::{points_from_form, QualitySettings, Settings, UpgradeSettings};
use crate::store::{episode_of_slot, movie_slot, OwnedStatus, SelectionEntry};
use crate::tasks::{needed_torrents, plan_dedup, serving_torrents};
use crate::torrents::{FileRecord, Files, Placement, TorrentRecord};
use crate::ui::html::{layout, Nav};
use crate::ui::http::{page, redirect, Form};
use crate::ui::Ctx;
use crate::upgrade::RuledOutCopies;
use dav_server::body::Body;
use hyper::{Response, StatusCode};
use maud::{html, Markup};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tracing::{info, warn};

/// The field of the step (`settings::points_from_form`).
pub(super) const STEP: &str = "points_step";

/// The hidden field that holds the group's fingerprint as the form was drawn.
pub(super) const DRAWN: &str = "points_drawn";

/// The hidden field that says the form comes from the screen that asks.
const CONFIRMED: &str = "confirmed";

/// The hidden field that holds what the screen's counts were made under ([`Under`]).
const COUNTED_UNDER: &str = "counted_under";

/// Under the group's heading.
pub(super) const LEAD: &str =
    "DMM adds up the points of a release's resolution, source, codec, picture, \
     sound and channels. It takes a release that is ready before one that is not, and then the one \
     with the most points. The upgrade engine replaces a copy in the library when a ready release scores \
     enough more. The languages and what an admin chose for a title come before the points.";
/// Above the tables, for the ticks (rule 34).
const NEVER_HINT: &str = "Never fetch this kind. A title that has no other release keeps the copy \
     it has, or stays without one until another release appears.";
/// Beside the resolutions (rules 22 and 26).
const RESOLUTION_HINT: &str = "A resolution on Never is not fetched, and the upgrade engine \
     replaces the copies DMM has of it.";
/// Beside AV1 (rule 34).
const AV1_HINT: &str = "Many players cannot play it.";
/// Beside the two kinds of Dolby Vision.
const DOLBY_VISION_HINT: &str = "With an HDR10 picture, a player without Dolby Vision shows that \
     picture instead. Without one, the colours come out wrong on such a player.";

/// Above the table of the sound, for that and the one of the channels (rule 38).
const SOUND_HINT: &str = "DMM counts one sound track of a file: of those in a language you want, \
     the one with the most points for its sound and its channels together. A file with none in \
     such a language counts by one that states no language, or else by any.";

/// The heading of the screen that asks, and its title.
const ASKS: &str = "Change the points?";
/// In place of the counts when a table could not be read.
const NOT_COUNTED: &str = "DMM could not count the copies this changes.";
/// Under the counts: what one copy and one title are in them.
const COUNTED_AS: &str =
    "Each file of a film or an episode counts as a copy here, and each film or \
     episode as a title.";
/// After it, where the screen counts duplicates.
const A_DUPLICATE_IS: &str = " A duplicate is a whole release, which can be a season.";
/// When releases can beat copies that kept their points (ruling 65).
const MORE_WIN: &str = "DMM can replace copies in the library with releases that now score more.";
/// While the upgrade engine is on.
const REPLACES: &str = "How many copies DMM replaces depends on what it finds for each title: at \
     most 20 a run.";
/// While it is off.
const REPLACES_NOTHING: &str = "The upgrade engine is off, so no copy is replaced.";
/// Rule 27.
const FOR_A_DAY: &str =
    "Nothing in the library changes for a day, so you can put the numbers back \
     until then.";

// ---- The tables ----

/// What the group's fields show for `points`, by field name, as the form sends them.
pub(super) fn form_values(points: &Points) -> Vec<(&'static str, String)> {
    let mut points = points.clone();
    let mut values = vec![(STEP, points.step.to_string())];
    for field in &KIND_FIELDS {
        let kind = *(field.of)(&mut points);
        values.push((field.points, kind.points.to_string()));
        if kind.never {
            values.push((field.never, "on".to_string()));
        }
    }
    values
}

/// The six tables of the kinds, a row for each with its number and its tick, under the sentence
/// of the ticks. `values` and `error` give what a field holds and what is wrong with it.
pub(super) fn tables<'e>(
    values: &dyn Fn(&str) -> Option<String>,
    error: &dyn Fn(&str) -> Option<&'e str>,
) -> Markup {
    let defaults: HashMap<&str, String> = form_values(&Points::default()).into_iter().collect();
    let rows = [
        (
            "Resolution",
            Resolution::ALL.map(AKind::Resolution).to_vec(),
        ),
        ("Source", Source::ALL.map(AKind::Source).to_vec()),
        ("Codec", Codec::ALL.map(AKind::Codec).to_vec()),
        ("Picture", Picture::ALL.map(AKind::Picture).to_vec()),
        ("Sound", Sound::ALL.map(AKind::Sound).to_vec()),
        ("Channels", Channels::ALL.map(AKind::Channels).to_vec()),
    ];
    // Both go through the kinds in the order of the page.
    let mut fields = KIND_FIELDS.iter();
    html! {
        p.hint id="never-hint" { (NEVER_HINT) }
        @for (heading, kinds) in rows {
            @let id = format!("points-{}", heading.to_lowercase());
            @let of_the_sound = matches!(kinds[0], AKind::Sound(_) | AKind::Channels(_));
            @if matches!(kinds[0], AKind::Sound(_)) {
                p.hint id=(SOUND_HINT_ID) { (SOUND_HINT) }
            }
            table.list.points aria-labelledby=(id)
                aria-describedby=(if of_the_sound { "never-hint sound-hint" } else { "never-hint" }) {
                thead {
                    tr {
                        th scope="col" id=(id) { (heading) }
                        th scope="col" { "Points" }
                        th scope="col" { "Never" }
                    }
                }
                tbody {
                    @for (kind, field) in kinds.into_iter().zip(fields.by_ref()) {
                        @let hint = hint_id(kind);
                        @let wrong = [field.points, field.never].map(|name| (name, error(name)));
                        @let described = |wrong: Option<&str>, name: &str| super::described_by(&[
                            &hint.map(str::to_string),
                            &wrong.map(|_| format!("{name}-error")),
                        ]);
                        tr {
                            th scope="row" {
                                label for=(field.points) {
                                    (kind_words(kind)) " "
                                    span.dim { "(default " (defaults[field.points]) ")" }
                                }
                            }
                            // A phone's number pad may have no minus, so none is asked for.
                            td {
                                input type="text" id=(field.points) name=(field.points)
                                    value=(values(field.points).unwrap_or_default())
                                    aria-describedby=[described(wrong[0].1, field.points)]
                                    aria-invalid=[wrong[0].1.map(|_| "true")];
                            }
                            td {
                                label.cell {
                                    input type="checkbox" id=(field.never) name=(field.never)
                                        value="on" checked[is_ticked(values(field.never).as_deref())]
                                        aria-label=(format!("Never: {}", kind_words(kind)))
                                        aria-describedby=[described(wrong[1].1, field.never)]
                                        aria-invalid=[wrong[1].1.map(|_| "true")];
                                }
                            }
                        }
                        @for (name, message) in wrong {
                            @if let Some(message) = message {
                                tr.under {
                                    td colspan="3" {
                                        p.problem id=(format!("{name}-error")) { (message) }
                                    }
                                }
                            }
                        }
                        @if let Some((id, hint)) = hint_after(kind) {
                            tr.under { td colspan="3" { p.hint id=(id) { (hint) } } }
                        }
                    }
                }
            }
        }
    }
}

const RESOLUTION_HINT_ID: &str = "resolution-hint";
const AV1_HINT_ID: &str = "av1-hint";
const DOLBY_VISION_HINT_ID: &str = "dolby-vision-hint";
const SOUND_HINT_ID: &str = "sound-hint";

/// The id of the sentence that is said of `kind`.
fn hint_id(kind: AKind) -> Option<&'static str> {
    match kind {
        AKind::Resolution(_) => Some(RESOLUTION_HINT_ID),
        AKind::Codec(Codec::Av1) => Some(AV1_HINT_ID),
        AKind::Picture(Picture::DolbyVisionWithHdr10 | Picture::DolbyVisionOnly) => {
            Some(DOLBY_VISION_HINT_ID)
        }
        _ => None,
    }
}

/// The sentence that stands under the row of `kind`, with its id. One said of several rows, as the
/// resolutions' and Dolby Vision's are, stands under the last of them.
fn hint_after(kind: AKind) -> Option<(&'static str, &'static str)> {
    match kind {
        AKind::Resolution(Resolution::P480) => Some((RESOLUTION_HINT_ID, RESOLUTION_HINT)),
        AKind::Codec(Codec::Av1) => Some((AV1_HINT_ID, AV1_HINT)),
        AKind::Picture(Picture::DolbyVisionOnly) => Some((DOLBY_VISION_HINT_ID, DOLBY_VISION_HINT)),
        _ => None,
    }
}

// ---- What a change does ----

/// What a change of the points does to the copies in the library (rule 29). A copy is a file of a
/// film or of an episode, and a title here is a film or one episode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Preview {
    /// The copies of a kind the new points rule out and the old ones did not.
    ruled_out: usize,
    /// How many of those the upgrade engine may replace; 0 while it is off.
    replaceable: usize,
    /// One of those goes as a duplicate, now or once the files are read, so they are not all left as
    /// they are.
    one_goes: bool,
    /// The copies that lose points.
    lose: usize,
    /// The copies that gain points.
    gain: usize,
    /// The upgrade engine is on, and releases can beat copies that kept their points
    /// ([`Points::lets_more_win`]).
    more_win: bool,
    /// The titles that will be played from another copy than now. This and the next are all that
    /// the new points do, with what an earlier change still waits to do (ruling 63).
    served_from_another: usize,
    /// The torrents dedup removes; 0 while it removes none.
    duplicates: usize,
    /// The copies whose file waits to be read for its picture, or for its sound while the new points
    /// make a difference there (rules 19 and 40). What a copy is worth is told by its names until
    /// then, and it moves no title and makes no duplicate, so the two counts above leave it out.
    by_name_only: usize,
    /// How many of those wait for their sound alone.
    for_the_sound: usize,
    /// How many of those wait for no more than whether their DD+ is Atmos.
    for_atmos: usize,
    /// How many of the files not read yet can turn out to be of a kind the new points put on "Never",
    /// though their names do not say so. A file whose names do is ruled out already.
    can_be_ruled_out: usize,
    /// How many of those give all their films and episodes to other copies the library has then, so
    /// that nothing is fetched in their place, and how many films and episodes that is.
    give_way: usize,
    titles_given: usize,
    /// How many of the rest the upgrade engine may replace then; 0 while it is off.
    can_be_replaced: usize,
    /// One of the others can go as a duplicate, so they are not all left as they are.
    one_can_go: bool,
    /// How many more titles can be played from another copy once those files are read, if each is
    /// what its names say (ruling 64).
    more_titles: usize,
    /// How many more duplicates can go then.
    more_duplicates: usize,
}

impl Preview {
    /// Whether the new points move or delete anything, now or once every file is read.
    fn does_something(&self) -> bool {
        let titles = self.served_from_another + self.more_titles;
        titles + self.duplicates + self.more_duplicates > 0
    }

    /// Whether the screen gives a number of copies, titles or duplicates.
    fn counts_something(&self) -> bool {
        self.changes_a_copy() || self.does_something() || self.by_name_only > 0
    }

    /// Whether the change alters what a copy is worth, by which the upgrade engine replaces copies.
    fn changes_a_copy(&self) -> bool {
        self.ruled_out + self.lose + self.gain > 0
    }
}

/// What the scan's passes would do to the library as it is.
#[derive(Clone)]
struct Planned {
    /// Each slot the repoint writes that changes what a title is played from, with the hash and the
    /// file it would name: one it moves, and one it makes for a film, which is always on another
    /// copy than the one played.
    slots: BTreeSet<(String, String, String)>,
    /// The slots it makes for episodes, each with its hash. An episode with no slot is listed once
    /// for each of its copies, so it is played from no other copy for having one.
    first_slots: Vec<(String, String)>,
    /// The hashes of the torrents that are duplicates, whether or not dedup removes them.
    redundant: BTreeSet<String>,
}

impl Planned {
    /// Whether it does something that `other` does not.
    fn does_more_than(&self, other: &Planned, remove_duplicates: bool) -> bool {
        !self.slots.is_subset(&other.slots)
            || (remove_duplicates && !self.redundant.is_subset(&other.redundant))
    }
}

/// What the counts are made from, beside the torrent records: what the scan's own passes read
/// before they move a slot or remove a duplicate, as it stands once the day of hold after this
/// change is over.
#[derive(Clone)]
struct Library {
    selection: Vec<(String, SelectionEntry)>,
    /// The cached listings the library is served from.
    infos: Vec<TorrentInfo>,
    corrections: AllCorrections,
    on_a_list: HashSet<TitleKey>,
    leaving: HashMap<TitleKey, u64>,
    kept: HashSet<TitleKey>,
    /// A day of hold runs now, so the stored points have not done all they do.
    holding: bool,
    tables: DecidedTables,
    /// The same with every unread file taken at its names (`languages::Judged::once_read`).
    once_read: DecidedTables,
    remove_duplicates: bool,
    engine_on: bool,
}

impl Library {
    /// The records and the library as `config` judges it. Any table that cannot be read fails it.
    async fn read(
        app: &AppState,
        config: &Config,
    ) -> Result<(Vec<(String, TorrentRecord)>, Library), AppError> {
        let store = &app.store;
        let records = store.try_all_torrents().await?;
        let lists = store.list_snapshot().await?;
        let corrections = store.try_all_corrections().await?;
        // Nor does the scan move a slot onto a copy whose files the debrid service has lost, or count
        // one as serving anything.
        let mut hidden = app.repair_manager.hidden_torrent_ids().await;
        hidden.extend(app.engine.unfinished().lost_ids());
        let infos: Vec<TorrentInfo> = store.try_all_infos().await?.into_values().collect();
        let infos = crate::selection::servable_torrents(&infos, &hidden, &corrections.unreadable)
            .into_iter()
            .cloned()
            .collect();
        let (on_a_list, leaving) = crate::keeping::listed_and_leaving(&lists);
        let delay = config.watchlist.removal_delay_secs;
        let then = after_the_hold();
        let library = Library {
            selection: store.try_all_selection().await?,
            infos,
            kept: crate::keeping::kept_titles(&records, &on_a_list, &leaving, then, delay),
            on_a_list,
            leaving,
            corrections,
            holding: store.settling(crate::now_unix_secs()).await?,
            tables: DecidedTables::default(),
            once_read: DecidedTables::default(),
            remove_duplicates: false,
            engine_on: false,
        };
        let library = library.judged_under(app, &records, config).await?;
        Ok((records, library))
    }

    /// The same library as `config` judges it. The points of `config` play no part: [`affected`]
    /// judges it under those it is asked about.
    async fn judged_under(
        self,
        app: &AppState,
        records: &[(String, TorrentRecord)],
        config: &Config,
    ) -> Result<Library, AppError> {
        let prefs = &config.acquisition.prefs;
        let mut tables = DecidedTables::read(&app.store, records, prefs, after_the_hold()).await?;
        // A change noted by a clock that ran ahead can hold longer than a day.
        tables.settling = false;
        let once_read = DecidedTables {
            judged: tables.judged.clone().once_read(),
            ..tables.clone()
        };
        Ok(Library {
            tables,
            once_read,
            remove_duplicates: config.dedup_remove_duplicates,
            engine_on: config.upgrade.enabled(),
            ..self
        })
    }

    /// What the scan plans under `prefs` and `tables`.
    fn plan(
        &self,
        records: &[(String, TorrentRecord)],
        tables: &DecidedTables,
        prefs: &QualityPrefs,
    ) -> Planned {
        let present: Vec<&TorrentInfo> = self.infos.iter().collect();
        let (made, moved) = plan_slots(records, &self.selection, &present, prefs, tables);
        let (of_episodes, of_films): (Vec<_>, Vec<_>) =
            (made.into_iter()).partition(|made| episode_of_slot(&made.slot).is_some());
        let slots = (of_films.into_iter().map(|c| (c.slot, c.to)))
            .chain(moved.into_iter().map(|r| (r.slot, r.to)))
            .map(|(slot, to)| (slot, to.hash, to.file_path))
            .collect();
        let first_slots = (of_episodes.into_iter())
            .map(|made| (made.slot, made.to.hash))
            .collect();

        // The scan caches the listing of a downloaded torrent alone.
        let listing: Vec<Torrent> = (self.infos.iter())
            .map(|info| Torrent {
                id: info.id.clone(),
                hash: info.hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .collect();
        let serving = serving_torrents(&listing, &HashSet::new(), &self.infos);
        let decided = tables.decided();
        let planned = plan_dedup(
            records,
            &self.kept,
            &self.selection,
            &serving,
            prefs,
            &self.corrections,
            decided,
        );
        let mut redundant: HashSet<String> = planned.remove.into_iter().collect();
        let needed = needed_torrents(records, &self.kept, &redundant, &serving, prefs, decided);
        redundant.retain(|hash| !needed.contains(hash));
        Planned {
            slots,
            first_slots,
            redundant: redundant.into_iter().collect(),
        }
    }

    /// The hash each slot names once the scan has made the changes `planned`.
    fn slots_after(&self, planned: &Planned) -> HashMap<String, String> {
        (self.selection.iter())
            .map(|(slot, entry)| (slot.clone(), entry.hash.clone()))
            .chain((planned.slots.iter()).map(|(slot, hash, _)| (slot.clone(), hash.clone())))
            .chain(planned.first_slots.iter().cloned())
            .collect()
    }

    /// The torrents in the account, by lowercased hash.
    fn present(&self) -> HashSet<String> {
        (self.infos.iter())
            .map(|info| info.hash.to_ascii_lowercase())
            .collect()
    }

    /// What a person sees of `planned`: the slots of the titles that change copy, and the hashes of
    /// the duplicates that go.
    fn seen(
        &self,
        records: &[(String, TorrentRecord)],
        planned: Planned,
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let going = if self.remove_duplicates {
            planned.redundant
        } else {
            BTreeSet::new()
        };
        let mut titles = self.played_from(records, &going);
        titles.extend(planned.slots.into_iter().map(|(slot, ..)| slot));
        (titles, going)
    }

    /// The slots of the films and episodes that are played from one of the torrents `hashes` now.
    fn played_from(
        &self,
        records: &[(String, TorrentRecord)],
        hashes: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let slots: BTreeMap<&str, &SelectionEntry> = (self.selection.iter())
            .map(|(slot, entry)| (slot.as_str(), entry))
            .collect();
        let mut played: BTreeSet<String> = (slots.iter())
            .filter(|(_, entry)| hashes.contains(&entry.hash.to_ascii_lowercase()))
            .map(|(slot, _)| slot.to_string())
            .collect();
        let present: Vec<&TorrentInfo> = self.infos.iter().collect();
        let going = records.iter().filter(|(hash, _)| hashes.contains(hash));
        let without_a_slot: HashSet<u64> = going
            .flat_map(|(_, rec)| &rec.titles)
            .filter(|title| title.kind == MediaKind::Movie)
            .map(|title| title.tmdb_id)
            .filter(|id| !slots.contains_key(movie_slot(*id).as_str()))
            .collect();
        let shown =
            crate::selection::films_shown_without_a_slot(records, &present, &without_a_slot);
        let from_these = shown.iter().filter(|(_, hash)| hashes.contains(*hash));
        played.extend(from_these.map(|(id, _)| movie_slot(*id)));
        played
    }
}

/// When the day of hold after a change made now is over (rule 27).
fn after_the_hold() -> u64 {
    crate::now_unix_secs().saturating_add(crate::languages::SETTLE_SECS)
}

/// What a change of the points does, each copy, title and torrent by name, so that two answers can
/// be compared.
#[derive(Debug, Default)]
struct Affected {
    counts: Preview,
    /// Whether the admin is asked about the change.
    asks: bool,
    /// The slots of the titles that will be played from another copy, now or once every file is
    /// read.
    titles: BTreeSet<String>,
    /// The hashes of the duplicates that go, now or then.
    duplicates: BTreeSet<String>,
    /// The ruled-out copies the upgrade engine may replace, by hash and path.
    replaceable: BTreeSet<(String, String)>,
}

impl Affected {
    /// Whether it does something `other` does not, both judged on one library and `other` under
    /// settings with the upgrade engine as `engine_was_on` says.
    fn reaches_more_than(&self, other: &Affected, engine_on: bool, engine_was_on: bool) -> bool {
        let by_the_engine = self.counts.changes_a_copy()
            || self.counts.more_win
            || self.counts.can_be_ruled_out > 0;
        !self.titles.is_subset(&other.titles)
            || !self.duplicates.is_subset(&other.duplicates)
            || !self.replaceable.is_subset(&other.replaceable)
            || (engine_on && !engine_was_on && by_the_engine)
    }
}

/// Rule 29: what a change from the points of `old` to those of `new` does to `records`. The two
/// differ in their points alone.
///
/// The admin is asked when a copy changes, when the new points move or delete something the old
/// ones do not, when releases can now beat the library (ruling 65), and in a day of hold whenever
/// the new points move or delete anything (ruling 63). Names do not say every kind, so the admin is
/// also asked when a file a slot can name can turn out to be of a kind the new points put on
/// "Never", once it is read for that kind; and, while a file is not read for its sound, when the new
/// points first tell the kinds of the sound or of the channels apart, or DD+ and DD+ Atmos while a
/// file is not read for which of the two it has.
fn affected(
    records: &[(String, TorrentRecord)],
    library: &Library,
    old: &QualityPrefs,
    new: &QualityPrefs,
) -> Affected {
    let mut counts = Preview::default();
    let mut copies = 0;
    let mut ruled_out: Vec<(&str, &TorrentRecord, FileRecord)> = Vec::new();
    // Those the names do not tell, each with a kind it can turn out to be of.
    let mut not_told: Vec<(&str, &TorrentRecord, FileRecord, AKind)> = Vec::new();
    // The points say which sound track of a file counts, and whether a file waits to be read for
    // its sound, so the library is judged under each of the two.
    let under = |tables: &DecidedTables, prefs: &QualityPrefs| {
        let mut tables = tables.clone();
        tables.judged = tables.judged.under(&prefs.points);
        tables
    };
    let [tables, tables_then] = [old, new].map(|prefs| under(&library.tables, prefs));
    let once_read_then = under(&library.once_read, new);
    let never_sound = old.points.rules_out_another_sound(&new.points);
    let never_video = old.points.rules_out_another_kind_of_video(&new.points);
    let never_dd_plus = old.points.rules_out_another_dd_plus(&new.points);
    let settled =
        (records.iter()).filter(|(_, rec)| rec.counts() && rec.status == OwnedStatus::Verified);
    for (hash, rec) in settled {
        let [was, is] = [&tables, &tables_then].map(|tables| tables.judged.as_judged(hash, rec));
        let of_the_file = |file: &FileRecord| served_quality(file.quality.as_ref(), &file.path);
        for played in copies_in(&tables.judged, hash, &was, old) {
            copies += 1;
            let file = played.file;
            let quality = of_the_file(file);
            let same_file = |other: &&FileRecord| other.path == file.path;
            let quality_then = is.read_files().iter().find(same_file).and_then(of_the_file);
            let change = revalued(
                (quality.as_ref(), &old.points),
                (quality_then.as_ref(), &new.points),
            );
            // A copy counts once, by what matters most to a person.
            if change.ruled_out {
                ruled_out.push((hash, rec, file.clone()));
            } else {
                counts.lose += usize::from(change.points == Ordering::Less);
                counts.gain += usize::from(change.points == Ordering::Greater);
            }
        }
        for file in unread_files(&tables_then.judged, hash, &is, new) {
            counts.by_name_only += 1;
            let for_the_sound = tables_then
                .judged
                .waits_for_its_sound_alone(hash, &file.path);
            counts.for_the_sound += usize::from(for_the_sound);
            let for_atmos = tables_then.judged.waits_for_atmos_alone(hash, &file.path);
            counts.for_atmos += usize::from(for_atmos);
            // A file says its size, its codec and its picture with the rest, so one that waits for
            // its sound alone has said those. One that waits for whether its DD+ is Atmos has said all else.
            let never = if for_atmos {
                never_dd_plus
            } else {
                never_sound.or(never_video.filter(|_| !for_the_sound))
            };
            let quality = of_the_file(file);
            let by_name = (quality.as_ref(), &new.points);
            if let Some(never) = never.filter(|_| !revalued(by_name, by_name).on_never) {
                not_told.push((hash, rec, file.clone(), never));
            }
        }
    }
    counts.ruled_out = ruled_out.len();
    counts.more_win = library.engine_on && copies > 0 && old.points.lets_more_win(&new.points);
    counts.can_be_ruled_out = not_told.len();
    // A file that waits for more than whether its DD+ is Atmos has not been read for its sound.
    let sound_is_open = (counts.by_name_only > counts.for_atmos
        && old.points.starts_to_weigh_the_sound(&new.points))
        || (counts.for_atmos > 0 && !old.points.atmos_matters());

    let plan = |tables: &DecidedTables, tables_then: &DecidedTables| {
        let old = library.plan(records, tables, old);
        let new = library.plan(records, tables_then, new);
        (new.does_more_than(&old, library.remove_duplicates), new)
    };
    let (more_now, now) = plan(&tables, &tables_then);
    // With every file read there is no later to tell apart.
    let (more_then, once_read) = if counts.by_name_only == 0 {
        (more_now, now.clone())
    } else {
        plan(&under(&library.once_read, old), &once_read_then)
    };

    // A duplicate goes, or stays beside the copy that serves, and nothing is fetched in its place.
    let redundant: HashSet<&String> = now.redundant.union(&once_read.redundant).collect();
    let is_redundant = |hash: &str| redundant.contains(&hash.to_ascii_lowercase());
    let goes = |hash: &str| library.remove_duplicates && is_redundant(hash);
    counts.one_goes = ruled_out.iter().any(|(hash, ..)| goes(hash));
    let mut replaceable = BTreeSet::new();
    if !(ruled_out.is_empty() && not_told.is_empty()) {
        let engine = RuledOutCopies::of(
            records,
            (&library.on_a_list, &library.leaving),
            &library.corrections,
            &once_read_then,
            (library.slots_after(&once_read), library.present()),
        );
        let may_replace = |hash: &str, rec: &TorrentRecord, file: &FileRecord| {
            library.engine_on && !is_redundant(hash) && engine.may_replace(hash, rec, file)
        };
        for (hash, rec, file) in &ruled_out {
            if may_replace(hash, rec, file) {
                replaceable.insert((hash.to_string(), file.path.clone()));
            }
        }
        let mut others = OtherCopies::of(records, library, once_read_then.clone());
        let mut given: BTreeSet<String> = BTreeSet::new();
        for (hash, rec, file, never) in &not_told {
            let slots = slots_of(&file.placement);
            let to_others = others.play_then(hash, file, &slots, *never, new);
            if to_others.len() == slots.len() {
                counts.give_way += 1;
                given.extend(to_others);
            } else if may_replace(hash, rec, file) {
                counts.can_be_replaced += 1;
            } else {
                counts.one_can_go |= goes(hash);
            }
        }
        counts.titles_given = given.len();
    }
    counts.replaceable = replaceable.len();

    let (mut titles, mut duplicates) = library.seen(records, now);
    counts.served_from_another = titles.len();
    counts.duplicates = duplicates.len();
    let (later_titles, later_duplicates) = library.seen(records, once_read);
    titles.extend(later_titles);
    duplicates.extend(later_duplicates);
    counts.more_titles = titles.len() - counts.served_from_another;
    counts.more_duplicates = duplicates.len() - counts.duplicates;
    let asks = counts.changes_a_copy()
        || counts.more_win
        || sound_is_open
        || counts.can_be_ruled_out > 0
        || more_now
        || more_then
        || (library.holding && counts.does_something());
    Affected {
        counts,
        asks,
        titles,
        duplicates,
        replaceable,
    }
}

/// The files of the torrent `hash`, whose record `rec` is as `judged` weighs it, that a slot of a film
/// or an episode can name and that are still to be read, each once.
fn unread_files<'a>(
    judged: &Judged,
    hash: &str,
    rec: &'a TorrentRecord,
    prefs: &QualityPrefs,
) -> Vec<&'a FileRecord> {
    let mut files: BTreeMap<&str, &FileRecord> = BTreeMap::new();
    for title in &rec.titles {
        let of_it: Vec<(&FileRecord, bool)> = match title.kind {
            MediaKind::Movie => (rec.film_copy(title.tmdb_id).into_iter())
                .map(|file| {
                    let quality = served_quality(file.quality.as_ref(), &file.path);
                    (file, Rank::due(quality.as_ref()))
                })
                .collect(),
            MediaKind::Series => files_a_slot_can_name(judged, hash, rec, title.tmdb_id, prefs),
        };
        let unread = of_it.into_iter().filter(|(_, due)| *due);
        files.extend(unread.map(|(file, _)| (file.path.as_str(), file)));
    }
    files.into_values().collect()
}

/// Which other copies the library plays once a file turns out to be of a kind on "Never".
struct OtherCopies<'a> {
    /// The records, each without its files.
    bare: Vec<(String, TorrentRecord)>,
    /// The files placed on a film or an episode, by its slot, each with the place of its record.
    holders: HashMap<String, Vec<(usize, &'a FileRecord)>>,
    /// The hash and the file each slot names.
    selection: HashMap<&'a str, &'a SelectionEntry>,
    /// The torrents the library is served from, by lowercased hash.
    present: HashMap<String, &'a TorrentInfo>,
    /// What the files count as once each is read.
    tables: DecidedTables,
}

impl<'a> OtherCopies<'a> {
    fn of(
        records: &'a [(String, TorrentRecord)],
        library: &'a Library,
        tables: DecidedTables,
    ) -> OtherCopies<'a> {
        let mut holders: HashMap<String, Vec<(usize, &FileRecord)>> = HashMap::new();
        let mut bare = Vec::new();
        for (at, (hash, rec)) in records.iter().enumerate() {
            let mut without_files = rec.clone();
            if rec.files_read() {
                without_files.files = Files::Read(Vec::new());
            }
            bare.push((hash.to_ascii_lowercase(), without_files));
            for file in rec.read_files() {
                for slot in slots_of(&file.placement) {
                    holders.entry(slot).or_default().push((at, file));
                }
            }
        }
        let selection = library.selection.iter();
        let present = library.infos.iter();
        OtherCopies {
            bare,
            holders,
            selection: selection.map(|(slot, to)| (slot.as_str(), to)).collect(),
            present: (present.map(|info| (info.hash.to_ascii_lowercase(), info))).collect(),
            tables,
        }
    }

    /// The slots among `slots`, those of `file` in the torrent `hash`, that the scan has another
    /// file play once this one turns out to be of the kind `never`. It is the scan's own planner
    /// that says so, so a copy it would not play for its languages, or for what an admin decided, is
    /// none. It is asked of the files placed on these slots alone, or a pack of a long show would be
    /// gone through once for each of its files.
    fn play_then(
        &mut self,
        hash: &str,
        file: &FileRecord,
        slots: &[String],
        never: AKind,
        prefs: &QualityPrefs,
    ) -> Vec<String> {
        let hash = &hash.to_ascii_lowercase();
        // By the record's place, and then by path, so a file of several of the slots is there once.
        let mut held: BTreeMap<usize, BTreeMap<&str, &FileRecord>> = BTreeMap::new();
        for (at, of_it) in slots
            .iter()
            .filter_map(|slot| self.holders.get(slot))
            .flatten()
        {
            if self.present.contains_key(&self.bare[*at].0) {
                held.entry(*at).or_default().insert(&of_it.path, of_it);
            }
        }
        let copies: Vec<(String, TorrentRecord)> = (held.into_iter())
            .map(|(at, files)| {
                let (hash, mut rec) = self.bare[at].clone();
                rec.files = Files::Read(files.into_values().cloned().collect());
                (hash, rec)
            })
            .collect();
        let present: Vec<&TorrentInfo> = (copies.iter())
            .filter_map(|(hash, _)| self.present.get(hash).copied())
            .collect();
        // A slot that names a copy the library cannot be served from is as good as none.
        let named: Vec<(String, SelectionEntry)> = (slots.iter())
            .filter_map(|slot| Some((slot.clone(), (*self.selection.get(slot.as_str())?).clone())))
            .filter(|(_, to)| self.present.contains_key(&to.hash.to_ascii_lowercase()))
            .collect();
        self.tables.judged.take_as(hash, &file.path, Some(never));
        let (made, moved) = plan_slots(&copies, &named, &present, prefs, &self.tables);
        self.tables.judged.take_as(hash, &file.path, None);

        let mut plays: HashMap<String, SelectionEntry> = named.into_iter().collect();
        plays.extend(made.into_iter().map(|made| (made.slot, made.to)));
        plays.extend(moved.into_iter().map(|moved| (moved.slot, moved.to)));
        let film = match file.placement {
            Placement::Film { tmdb_id } => Some(tmdb_id),
            _ => None,
        };
        let without_a_slot: HashSet<u64> = film.into_iter().collect();
        let serves = self.present.contains_key(hash);
        let shown =
            crate::selection::films_shown_without_a_slot(&copies, &present, &without_a_slot);
        let another = |slot: &&String| match (plays.get(slot.as_str()), film) {
            (Some(to), Some(_)) => !to.hash.eq_ignore_ascii_case(hash),
            (Some(to), None) => !to.hash.eq_ignore_ascii_case(hash) || to.file_path != file.path,
            (None, Some(film)) => {
                (shown.get(&film)).is_some_and(|by| !by.eq_ignore_ascii_case(hash))
            }
            // The planner gives a slot to an episode several copies can serve. With none, the one
            // copy plays it, which is this one unless its files are lost.
            (None, None) => copies.iter().any(|(_, rec)| {
                let mut files = rec.read_files().iter();
                !serves && files.any(|f| slots_of(&f.placement).contains(slot))
            }),
        };
        slots.iter().filter(another).cloned().collect()
    }
}

/// The files of the torrent `hash`, whose record `rec` is as `judged` weighs it, that a film or an
/// episode is played from under `prefs`, each once.
fn copies_in<'a>(
    judged: &Judged,
    hash: &str,
    rec: &'a TorrentRecord,
    prefs: &QualityPrefs,
) -> Vec<EpisodeFile<'a>> {
    let mut files: BTreeMap<&str, EpisodeFile> = BTreeMap::new();
    for title in &rec.titles {
        let tmdb_id = title.tmdb_id;
        let played: Vec<EpisodeFile> = match title.kind {
            MediaKind::Movie => (rec.film_copy(tmdb_id).map(EpisodeFile::alone))
                .into_iter()
                .collect(),
            MediaKind::Series => episode_files(judged, hash, rec, tmdb_id, None, prefs)
                .into_values()
                .collect(),
        };
        files.extend(played.into_iter().map(|p| (p.file.path.as_str(), p)));
    }
    files.into_values().collect()
}

/// The settings beside the points that the counts and the sentences of the screen depend on, as
/// they were when it was drawn. Neither group holds a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Under {
    quality: QualitySettings,
    upgrades: UpgradeSettings,
}

impl Under {
    fn of(s: &Settings) -> Under {
        Under {
            quality: s.quality.clone(),
            upgrades: s.upgrades.clone(),
        }
    }

    /// `s` as it would be with these settings.
    fn put_in(&self, s: &Settings) -> Settings {
        Settings {
            quality: self.quality.clone(),
            upgrades: self.upgrades.clone(),
            ..s.clone()
        }
    }
}

/// What the change from the record `stored` to `points` does, and whether the admin must be asked:
/// as [`affected`] says, or, when a screen counted under `shown` was confirmed, when the settings
/// stored since do something that they did not do then.
async fn count(
    app: &AppState,
    stored: &Settings,
    points: &Points,
    shown: Option<&Under>,
) -> Result<(Preview, bool), AppError> {
    let config = stored.to_config(&app.env);
    let (records, library) = Library::read(app, &config).await?;
    let before = match shown {
        None => None,
        Some(under) => {
            let config = under.put_in(stored).to_config(&app.env);
            let library = library.clone().judged_under(app, &records, &config).await?;
            Some((library, config))
        }
    };
    let new = points.clone();
    // The planners go through the whole library four times and more, which would hold up the
    // streams that share these threads.
    let counted = tokio::task::spawn_blocking(move || {
        let of = |library: &Library, config: &Config| {
            let old = &config.acquisition.prefs;
            let new = QualityPrefs {
                points: new.clone(),
                ..old.clone()
            };
            affected(&records, library, old, &new)
        };
        let now = of(&library, &config);
        let asks = match &before {
            None => now.asks,
            Some((then_library, then_config)) => {
                let then = of(then_library, then_config);
                now.reaches_more_than(&then, library.engine_on, then_library.engine_on)
            }
        };
        (now.counts, asks)
    });
    counted
        .await
        .map_err(|e| AppError::Task(format!("counting the copies failed: {e}")))
}

/// The counts above 0, a sentence each. With the upgrade engine off nothing is promised.
fn counts_said(p: &Preview, engine_on: bool) -> Vec<String> {
    // The words for one and for several.
    let of =
        |n: usize, one: &'static str, several: &'static str| if n == 1 { one } else { several };
    let mut said = Vec::new();
    if p.ruled_out > 0 {
        let n = p.ruled_out;
        let mut line = format!(
            "{n} {} of a kind you rule out.",
            of(n, "copy is", "copies are")
        );
        if engine_on && p.replaceable > 0 {
            let which = if p.replaceable == n {
                of(n, "it", "each").to_string()
            } else {
                format!("{} of them", p.replaceable)
            };
            line += &format!(" DMM replaces {which} when it finds a release you allow.");
        } else if engine_on && !p.one_goes {
            // Where one goes as a duplicate, the line on duplicates says so.
            line += of(
                n,
                " DMM leaves it as it is.",
                " DMM leaves them as they are.",
            );
        }
        said.push(line);
    }
    let lose = format!(
        "{} {}",
        p.lose,
        of(p.lose, "copy loses points", "copies lose points")
    );
    match (p.lose, p.gain) {
        (0, 0) => {}
        (_, 0) => said.push(format!("{lose}.")),
        (0, n) => said.push(format!(
            "{n} {} points.",
            of(n, "copy gains", "copies gain")
        )),
        (_, n) => said.push(format!("{lose} and {n} {}.", of(n, "gains", "gain"))),
    }
    if p.more_win {
        said.push(MORE_WIN.to_string());
    }
    if p.served_from_another > 0 {
        let n = p.served_from_another;
        let titles = of(n, "title", "titles");
        said.push(format!(
            "{n} {titles} will be played from another copy the library has."
        ));
    }
    if p.duplicates > 0 {
        let n = p.duplicates;
        let duplicates = of(n, "duplicate", "duplicates");
        said.push(format!("{n} {duplicates} will be deleted."));
    }
    // Rule 19: such a file is neither replaced, moved nor deleted for its points before it is read,
    // so it is in the first counts and not in the last two.
    if p.by_name_only > 0 {
        let (n, for_the_sound, for_atmos) = (p.by_name_only, p.for_the_sound, p.for_atmos);
        let (whose, them) = (of(n, "its", "their"), of(n, "it", "them"));
        let have = of(n, "file has", "files have");
        let names = of(n, "name", "names");
        let mut line = if for_atmos == n {
            let say = of(n, "says", "say");
            format!(
                "{n} {have} not been read for Atmos yet, so {whose} DD+ counts as Atmos only if \
                 {whose} {names} {say} so."
            )
        } else if for_the_sound + for_atmos == n {
            format!(
                "{n} {have} not been read for {whose} sound yet, so {whose} sound is counted by \
                 {whose} {names}."
            )
        } else {
            let are = of(n, "it is", "they are");
            format!("{n} {have} not been read yet, so {are} counted by {whose} {names}.")
        };
        if for_the_sound > 0 && for_the_sound + for_atmos < n {
            line += &format!(" For {for_the_sound} of them only the sound is still to be read.");
        }
        if for_atmos > 0 && for_atmos < n {
            line += &format!(" For {for_atmos} of them only Atmos is still to be read.");
        }
        line += &format!(
            " Until DMM reads {them}, nothing in the library is replaced or deleted for {whose} \
             points."
        );
        line += &can_be_found(p, engine_on);
        let (titles, duplicates) = (p.more_titles, p.more_duplicates);
        let played = format!(
            "up to {titles} more {} can be played from another copy",
            of(titles, "title", "titles")
        );
        let gone = format!(
            "up to {duplicates} more {}",
            of(duplicates, "duplicate", "duplicates")
        );
        let more = match (titles, duplicates) {
            (0, 0) => None,
            (_, 0) => Some(played),
            (0, _) => Some(format!("{gone} can be deleted")),
            _ => Some(format!("{played} and {gone} deleted")),
        };
        if let Some(more) = more {
            line += &format!(" Once DMM has read {them}, {more}.");
        }
        said.push(line);
    }
    said
}

/// What the sentence on the files still to be read goes on to say of those that can turn out to be of
/// a kind the new points rule out, though their names do not say so, and of what DMM does then.
/// Empty when there are none.
fn can_be_found(p: &Preview, engine_on: bool) -> String {
    let n = p.can_be_ruled_out;
    if n == 0 {
        return String::new();
    }
    // The first line of the screen counts those the names tell.
    let found = match (p.by_name_only, n, p.ruled_out) {
        (1, ..) => "that it is of a kind you rule out",
        (_, 1, 0) => "a copy of a kind you rule out among them",
        (_, 1, _) => "one more copy of a kind you rule out among them",
        (_, _, 0) => "copies of a kind you rule out among them",
        _ => "more copies of a kind you rule out among them",
    };
    let those = if n == 1 { "it" } else { "those" };
    let mut does = Vec::new();
    if engine_on && p.can_be_replaced > 0 {
        let which = if p.can_be_replaced == n {
            those.to_string()
        } else {
            format!("up to {} of those", p.can_be_replaced)
        };
        does.push(format!(
            "replaces {which} when it finds a release you allow"
        ));
    }
    if p.give_way > 0 {
        let their = if n == 1 { "its" } else { "their" };
        let titles = if p.give_way < n {
            format!("up to {} of their titles", p.titles_given)
        } else if p.titles_given == 1 {
            format!("{their} title")
        } else {
            format!("{their} titles")
        };
        let from = if p.titles_given == 1 {
            "another copy"
        } else {
            "other copies"
        };
        does.push(format!("plays {titles} from {from} the library has"));
    }
    if engine_on && does.is_empty() && !p.one_can_go {
        let are = if n == 1 { "it is" } else { "they are" };
        does.push(format!("leaves {those} as {are}"));
    }
    let does = match &does[..] {
        [] => String::new(),
        [one] => format!(", and {one}"),
        [one, other, ..] => format!(", {one}, and {other}"),
    };
    format!(" DMM can then find {found}{does}.")
}

// ---- The save ----

/// `POST /ui/settings/points`: put the points of `form` in the record. A change that reaches copies
/// in the library is answered with the screen that asks (rule 29), whose form comes back here with
/// [`CONFIRMED`] set. It is then saved, unless the settings another admin stored meanwhile reach
/// more copies than the screen said.
///
/// A form with a number DMM does not take, one drawn before another save of the points and one with
/// no fingerprint are refused as any group's are. Points that are stored already are saved no second
/// time, so a form sent twice does nothing the second time.
pub(super) async fn save(ctx: &Ctx, form: &Form) -> Response<Body> {
    let group = Group::Points;
    let app = &ctx.app;
    let points = match points_from_form(&|name| form.get(name).map(str::to_string)) {
        Ok(points) => points,
        Err(errors) => return refused(ctx, group, form, GroupRefusal::Fields(errors)).await,
    };
    let drawn = form.get(DRAWN);
    if carries_no_fingerprint(drawn) {
        return refused(ctx, group, form, GroupRefusal::Unmarked).await;
    }
    let confirmed = is_ticked(form.get(CONFIRMED));
    // A confirmed form that does not say what it was counted under is asked about like any other.
    let shown: Option<Under> = (form.get(COUNTED_UNDER))
        .filter(|_| confirmed)
        .and_then(|sent| serde_json::from_str(sent).ok());
    loop {
        let stored = match crate::settings::load(&app.store).await {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                let e = AppError::SettingsRecord("the database holds no settings record".into());
                return not_saved(ctx, group, &e);
            }
            Err(e) => return not_saved(ctx, group, &e),
        };
        if stored.points.as_ref() == Some(&points) {
            if confirmed {
                return redirect(&format!("{SETTINGS}?saved={}", group.slug()));
            }
            return refused(ctx, group, form, GroupRefusal::Unchanged).await;
        }
        if drawn_stale(group, drawn, &stored) {
            return refused(ctx, group, form, GroupRefusal::Stale).await;
        }
        let under = Under::of(&stored);
        if shown.as_ref() != Some(&under) {
            let counted = match count(app, &stored, &points, shown.as_ref()).await {
                Ok((_, false)) => None,
                Ok((counts, true)) => Some(Some(counts)),
                Err(e) => {
                    warn!("The copies a change of the points reaches could not be counted: {e}");
                    Some(None)
                }
            };
            if let Some(counts) = counted {
                info!(
                    "User {} is asked to confirm a change of the points",
                    ctx.user.id
                );
                return asks(ctx, &points, drawn, &under, counts);
            }
        }
        // Another save can land before the lock is taken: what was judged is then judged again.
        let new = points.clone();
        let judged = (stored.points, under);
        let result = app.change_settings(move |s| {
            if (s.points.clone(), Under::of(s)) != judged {
                return Err(());
            }
            s.points = Some(new);
            Ok(())
        });
        match result.await {
            Ok(()) => return saved(ctx, group),
            Err(SettingsNotChanged::Refused(())) => continue,
            Err(SettingsNotChanged::Failed(e)) => return not_saved(ctx, group, &e),
        }
    }
}

/// The screen that asks before `points` are saved: the `counts`, `None` when they could not be
/// made, what holds whatever they are, and a form that sends the same points again, with the
/// fingerprint `drawn` and what the counts were made `under`. Nothing has been saved.
fn asks(
    ctx: &Ctx,
    points: &Points,
    drawn: Option<&str>,
    under: &Under,
    counts: Option<Preview>,
) -> Response<Body> {
    let engine_on = under.upgrades.upgrade_interval_secs != 0;
    let said = counts.map(|counts| counts_said(&counts, engine_on));
    let mut fields = form_values(points);
    fields.push((DRAWN, drawn.unwrap_or_default().to_string()));
    // Two groups of plain values always encode, and without them the screen would only ask again.
    let under = serde_json::to_string(under).unwrap_or_default();
    fields.push((COUNTED_UNDER, under));
    fields.push((CONFIRMED, "1".to_string()));
    page(
        StatusCode::OK,
        layout(
            ASKS,
            Some(&ctx.user),
            Nav::Settings,
            html! {
                div.settings {
                    h1 { (ASKS) }
                    @match &said {
                        Some(said) => {
                            ul.move-points {
                                @for sentence in said {
                                    li { (sentence) }
                                }
                            }
                            @if counts.is_some_and(|c| c.counts_something()) {
                                p.hint {
                                    (COUNTED_AS)
                                    @if counts.is_some_and(|c| c.duplicates + c.more_duplicates > 0) {
                                        (A_DUPLICATE_IS)
                                    }
                                }
                            }
                        }
                        None => p.problem role="alert" { (NOT_COUNTED) },
                    }
                    p { @if engine_on { (REPLACES) } @else { (REPLACES_NOTHING) } }
                    p { (FOR_A_DAY) }
                    form method="post" action=(format!("{SETTINGS}/{}", Group::Points.slug()))
                        data-busy="Saving…" {
                        @for (name, value) in &fields {
                            input type="hidden" name=(name) value=(value);
                        }
                        button.primary type="submit" { "Save" }
                    }
                    p.alone { a href=(SETTINGS) { "Back to the settings" } }
                }
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::super::{STALE_FORM, UNMARKED_FORM};
    use super::*;
    use crate::config::MaxResolution;
    use crate::languages::fixtures::{in_english, mkv};
    use crate::points::Kind;
    use crate::probe::{Probed, Video};
    use crate::rd_client::TorrentFile;
    use crate::release::QualitySummary;
    use crate::settings::SETTINGS_KEY;
    use crate::torrents::fixtures::{added_directly, episode_file, film, film_file, show};
    use crate::torrents::HeldTitle;
    use crate::ui::html::wording::readable;
    use crate::ui::test_support::*;
    use crate::users::Role;
    use std::sync::Arc;

    const ACTION: &str = "/ui/settings/points";

    /// One copy the tests put in the library, of a file named `name`.
    #[derive(Clone, Copy)]
    struct Held<'a> {
        hash: &'a str,
        name: &'a str,
        resolution: u16,
        source: Source,
        bytes: u64,
        /// The codec DMM read from the file, or `None` for a file it has not read for its picture.
        read: Option<Codec>,
    }

    const COPY: Held = Held {
        hash: "a1",
        name: "Film.1080p.BluRay.x264.mkv",
        resolution: 1080,
        source: Source::BluRay,
        bytes: 9_000_000_000,
        read: Some(Codec::H264),
    };

    /// The other copy of a film beside [`COPY`]: HEVC, from a WEB release, and smaller. It has
    /// fewer points than [`COPY`] until HEVC gets 31 or more.
    const HEVC: Held = Held {
        hash: "b1",
        name: "Film.1080p.WEB-DL.x265.mkv",
        source: Source::Web,
        bytes: 4_000_000_000,
        read: Some(Codec::Hevc),
        ..COPY
    };

    /// Put the torrent `held` in the library, added at the debrid service, with `title` in one file
    /// that `place` makes of its path and size.
    async fn put(
        f: &Fixture,
        held: Held<'_>,
        title: HeldTitle,
        place: impl Fn(&str, u64) -> FileRecord,
    ) {
        let path = format!("/{}/{}", held.hash, held.name);
        let file = FileRecord {
            quality: Some(QualitySummary {
                cached: true,
                source_tier: held.source.tier(),
                resolution: held.resolution,
                ..Default::default()
            }),
            ..place(&path, held.bytes)
        };
        let record = added_directly(vec![in_english(title)], vec![file]);
        let info = TorrentInfo {
            id: format!("id-{}", held.hash),
            hash: held.hash.into(),
            filename: held.name.into(),
            status: "downloaded".into(),
            bytes: held.bytes,
            files: vec![TorrentFile {
                id: 1,
                path: path.clone(),
                bytes: held.bytes,
                selected: 1,
            }],
            ..Default::default()
        };
        let store = &f.store;
        store.put_torrent(held.hash.into(), record).await.unwrap();
        store
            .put_infos(vec![(info.id.clone(), info)])
            .await
            .unwrap();
        let Some(codec) = held.read else {
            return;
        };
        let probed = Probed {
            tracks: mkv(&["eng"], &["eng"]),
            video: Video {
                codec: Some(codec),
                picture: Some(Picture::Sdr),
                ..Video::default()
            },
        };
        store
            .put_reading(held.hash.into(), path, held.bytes, probed, 1)
            .await
            .unwrap();
    }

    async fn put_film(f: &Fixture, id: u64, held: Held<'_>) {
        let title = film(id, "A Film", "2001");
        put(f, held, title, |path, bytes| film_file(path, bytes, id)).await;
    }

    /// Name the copy `held` of the film `id` in the film's slot.
    async fn serve(f: &Fixture, id: u64, held: Held<'_>) {
        let entry = SelectionEntry {
            hash: held.hash.into(),
            file_path: format!("/{}/{}", held.hash, held.name),
        };
        f.store.put_selection(movie_slot(id), entry).await.unwrap();
    }

    /// The points group's form as the page draws it now, with `changes` made to it. A box is ticked
    /// with `on`.
    async fn form(f: &Fixture, changes: &[(&str, &str)]) -> String {
        let (_, page) = f.get("/ui/settings").await;
        edited(&sent_by(&page, ACTION), changes)
    }

    fn edited(form: &str, changes: &[(&str, &str)]) -> String {
        changes
            .iter()
            .fold(form.to_string(), |form, (name, value)| {
                let mut sent = form_urlencoded::Serializer::new(without(&form, name));
                sent.append_pair(name, value);
                sent.finish()
            })
    }

    async fn send(f: &Fixture, form: &str) -> (StatusCode, String) {
        let resp = f.post(ACTION, form).await;
        if resp.status() == StatusCode::SEE_OTHER {
            return (resp.status(), location(&resp).to_string());
        }
        (resp.status(), body_text(resp).await)
    }

    const SAVED: &str = "/ui/settings?saved=points";

    /// What the confirming screen lists, a sentence a line.
    fn said(screen: &str) -> Vec<String> {
        let list = screen.split("<ul").nth(1).expect("a list");
        let list = &list[..list.find("</ul>").unwrap()];
        list.split("<li>")
            .skip(1)
            .map(|line| line[..line.find("</li>").unwrap()].to_string())
            .collect()
    }

    async fn preview_of(f: &Fixture, change: impl Fn(&mut Points)) -> Preview {
        let config = f.stored().await.to_config(&f.app.env);
        let old = &config.acquisition.prefs;
        let mut new = old.clone();
        change(&mut new.points);
        let (records, library) = Library::read(&f.app, &config).await.unwrap();
        affected(&records, &library, old, &new).counts
    }

    #[tokio::test]
    async fn the_group_shows_the_stored_points() {
        let points = Points {
            p2160: Kind {
                points: -40,
                never: false,
            },
            av1: Kind {
                points: 3,
                never: true,
            },
            step: 45,
            ..Points::default()
        };
        let f = fixture_with(&record().with_points(points)).await;
        let (_, page) = f.get("/ui/settings").await;
        let languages = page.find(">Languages</h2>").unwrap();
        let at = page.find(">Points</h2>").expect("the group");
        assert!(languages < at && at < page.find(">Library</h2>").unwrap());
        let group = &page[at..page.find(">Library</h2>").unwrap()];
        for sentence in [
            "DMM adds up the points of a release's resolution, source, codec, picture, sound and \
             channels. It takes a release that is ready before one that is not, and then the one \
             with the most points. The upgrade engine replaces a copy in the library when a ready \
             release scores enough more. The languages and what an admin chose for a title come \
             before the points.",
            ">DMM counts one sound track of a file: of those in a language you want, the one with \
             the most points for its sound and its channels together. A file with none in such a \
             language counts by one that states no language, or else by any.</p>",
            ">A resolution on Never is not fetched, and the upgrade engine replaces the copies DMM has of it.</p>",
            ">Never fetch this kind. A title that has no other release keeps the copy it has, or stays without one until \
             another release appears.",
            "Many players cannot play it.",
            "With an HDR10 picture, a player without Dolby Vision shows that picture instead. \
             Without one, the colours come out wrong on such a player.",
        ] {
            assert_eq!(group.matches(sentence).count(), 1, "{sentence}");
        }
        for heading in [
            "Resolution",
            "Source",
            "Codec",
            "Picture",
            "Sound",
            "Channels",
        ] {
            assert!(group.contains(&format!(">{heading}</th>")), "{heading}");
        }
        assert_eq!(group.matches("<table").count(), 6);

        let kinds = (Resolution::ALL.map(AKind::Resolution).into_iter())
            .chain(Source::ALL.map(AKind::Source))
            .chain(Codec::ALL.map(AKind::Codec))
            .chain(Picture::ALL.map(AKind::Picture))
            .chain(Sound::ALL.map(AKind::Sound))
            .chain(Channels::ALL.map(AKind::Channels));
        assert_eq!(kinds.clone().count(), KIND_FIELDS.len());
        let mut stored = f.stored().await.points.unwrap();
        for (kind, field) in kinds.zip(&KIND_FIELDS) {
            let words = kind_words(kind);
            let set = *(field.of)(&mut stored);
            let label = format!(r#"<label for="{}">{words} "#, field.points);
            assert!(group.contains(&label), "{words}");
            let number = control(group, field.points);
            assert!(
                number.contains(&format!(r#"value="{}""#, set.points)),
                "{number}"
            );
            let never = control(group, field.never);
            assert_eq!(never.contains(" checked"), set.never, "{never}");
            assert!(
                never.contains(&format!(r#"aria-label="Never: {words}""#)),
                "{never}"
            );
        }
        // The resolutions' sentence, AV1's and Dolby Vision's describe their own fields.
        for name in ["p2160", "p1440", "p1080", "p720", "p576", "p480"] {
            assert!(control(group, &format!("never_{name}")).contains("resolution-hint"));
        }
        assert!(!control(group, "never_remux").contains("resolution-hint"));
        assert!(control(group, "points_av1").contains("av1-hint"));
        for name in ["dolby_vision_with_hdr10", "dolby_vision_only"] {
            assert!(control(group, &format!("points_{name}")).contains("dolby-vision-hint"));
            assert!(control(group, &format!("never_{name}")).contains("dolby-vision-hint"));
        }
        // The sentence on the one sound track stands before the first table it is about, and
        // describes the two tables and none of their fields, which a screen reader would repeat.
        let hint = group.find(r#"id="sound-hint""#).expect("the sentence");
        let table = |name: &str| {
            let labelled = format!(r#"aria-labelledby="points-{name}""#);
            let at = group.find(&labelled).expect("the table");
            (at, group[at..].split('>').next().unwrap())
        };
        assert!(table("picture").0 < hint && hint < table("sound").0);
        for name in ["sound", "channels"] {
            assert!(table(name).1.contains("sound-hint"), "{name}");
        }
        assert!(!table("picture").1.contains("sound-hint"));
        for name in ["truehd_atmos", "another_sound", "seven_one", "mono"] {
            for field in [format!("points_{name}"), format!("never_{name}")] {
                assert!(!control(group, &field).contains("aria-describedby"));
            }
        }
        let step = block(group, "points_step");
        assert!(step.contains("Replace a copy when another scores at least this much more"));
        assert!(step.contains(r#"value="45""#) && step.contains("(default 20)"));
        assert!(group.contains(">Save points</button>"), "{group}");
        assert_page_wording(&page);
    }

    #[tokio::test]
    async fn a_member_is_refused() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let sent = form(&f, &[("points_bluray", "-5")]).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let jo = person(&f.store, "Jo", Role::User).await;
        let token = session(&f.store, &jo).await;
        for form in [sent.clone(), format!("{sent}&confirmed=1")] {
            let resp = f.ui.handle(signed(post(ACTION, &form), &token)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(body_text(resp).await.contains("Admins only"));
            // Nor does a form from another site do anything with the admin's own session.
            let mut foreign = signed(post(ACTION, &form), &f.token);
            foreign = with_header(foreign, "sec-fetch-site", "cross-site");
            let resp = f.ui.handle(foreign).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    #[tokio::test]
    async fn a_refused_number_stands_beside_its_field_and_saves_nothing() {
        let f = fixture().await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let changes = [
            ("points_web", "12.5"),
            ("points_hlg", "10001"),
            ("points_step", "0"),
            ("never_av1", "on"),
            ("confirmed", "1"),
        ];
        let (status, page) = send(&f, &form(&f, &changes).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        for (name, typed, message) in [
            (
                "points_web",
                "12.5",
                "Type a whole number from -10,000 to 10,000.",
            ),
            (
                "points_hlg",
                "10001",
                "Type a whole number from -10,000 to 10,000.",
            ),
            ("points_step", "0", "Type a whole number from 1 to 10,000."),
        ] {
            let field = control(&page, name);
            for mark in [
                format!(r#"value="{typed}""#),
                r#"aria-invalid="true""#.to_string(),
                format!("{name}-error"),
            ] {
                assert!(field.contains(&mark), "{mark}: {field}");
            }
            let said = format!(r#"<p class="problem" id="{name}-error">{message}</p>"#);
            assert!(page.contains(&said), "{name}: {page}");
        }
        // A message stands before the next kind's row.
        let row = &page[page.find(r#"name="points_web""#).unwrap()..];
        let next = row.find(r#"name="points_hdtv""#).unwrap();
        assert!(row.find("points_web-error\">").unwrap() < next);
        // The rest of the form is as it was sent.
        assert!(control(&page, "never_av1").contains(" checked"));
        assert!(!control(&page, "points_bluray").contains("aria-invalid"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    #[tokio::test]
    async fn a_change_that_touches_no_copy_saves_at_once() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        // No copy is from HDTV or in AV1, and the step is no copy's.
        let changes = [
            ("points_hdtv", "-10000"),
            ("never_av1", "on"),
            ("points_step", "50"),
        ];
        assert_eq!(
            send(&f, &form(&f, &changes).await).await,
            (StatusCode::SEE_OTHER, SAVED.to_string())
        );
        let want = Points {
            hdtv: Kind {
                points: -10_000,
                never: false,
            },
            av1: Kind {
                points: 0,
                never: true,
            },
            step: 50,
            ..Points::default()
        };
        assert_eq!(f.stored().await.points, Some(want.clone()));
        assert_eq!(f.app.config.get().acquisition.prefs.points, want);
        assert!(f.store.points_changed_at().await.unwrap().is_some());
        let (_, page) = f.get(SAVED).await;
        assert!(page.contains(
            r#"<p class="notice good" role="status">The points are saved. They apply to what DMM fetches from now, and to the copies in the library in a day.</p>"#
        ));
        // The same form sent again changes nothing, though it was drawn before the save.
        let same = form(&f, &[]).await;
        assert_eq!(send(&f, &same).await.1, "/ui/settings?unchanged=points");
        let (_, page) = f.get("/ui/settings?unchanged=points").await;
        assert!(page.contains("Nothing in the points settings was changed, so nothing was saved."));
    }

    #[tokio::test]
    async fn a_change_that_does_asks_first_and_changes_nothing_yet() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, HEVC).await;
        serve(&f, 1, COPY).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let (status, screen) = send(&f, &form(&f, &[("points_hevc", "100")]).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(screen.contains("<h1>Change the points?</h1>"), "{screen}");
        assert_eq!(
            said(&screen),
            [
                "1 copy gains points.",
                RELEASES,
                "1 title will be played from another copy the library has.",
                "1 duplicate will be deleted.",
            ]
        );
        for sentence in [
            "Each file of a film or an episode counts as a copy here, and each film or episode as a \
             title. A duplicate is a whole release, which can be a season.",
            "How many copies DMM replaces depends on what it finds for each title: at most 20 a run.",
            "Nothing in the library changes for a day, so you can put the numbers back until then.",
        ] {
            assert!(screen.contains(sentence), "{sentence}: {screen}");
        }
        assert_eq!(filled_buttons(&screen), ["Save"]);
        assert!(busy_words(&screen).contains(&(ACTION.to_string(), Some("Saving…".to_string()))));
        assert!(screen.contains(r#"<a href="/ui/settings">Back to the settings</a>"#));
        assert_page_wording(&screen);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.store.points_changed_at().await.unwrap(), None);
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        // A form that says it is confirmed, and not what it was confirmed under, is asked too.
        let forged = form(&f, &[("points_hevc", "100"), ("confirmed", "1")]).await;
        let (status, screen) = send(&f, &forged).await;
        assert_eq!(status, StatusCode::OK);
        assert!(screen.contains("<h1>Change the points?</h1>"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    #[tokio::test]
    async fn confirming_saves_what_was_shown() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let changes = [
            ("points_bluray", "  "),
            ("points_hdr10_plus", "-12"),
            ("points_h264", "7"),
            ("never_dolby_vision_only", "on"),
            ("points_step", "33"),
        ];
        let (status, screen) = send(&f, &form(&f, &changes).await).await;
        assert_eq!(status, StatusCode::OK);
        let confirmed = sent_by(&screen, ACTION);
        assert!(confirmed.contains("confirmed=1"), "{confirmed}");
        assert_eq!(send(&f, &confirmed).await.1, SAVED);
        let mut want = Points {
            step: 33,
            ..Points::default()
        };
        want.hdr10_plus.points = -12;
        want.h264.points = 7;
        want.dolby_vision_only.never = true;
        let stored = f.stored().await;
        assert_eq!(stored.points, Some(want));
        let changed = f.store.points_changed_at().await.unwrap();
        assert!(changed.is_some());
        assert_eq!(
            Settings {
                points: None,
                quality: Default::default(),
                ..stored
            },
            Settings {
                points: None,
                ..record()
            },
            "no other group changed"
        );
        // The same form sent twice saves once, and says so again.
        let row = f.store.raw_ui_setting_row(SETTINGS_KEY);
        assert_eq!(send(&f, &confirmed).await.1, SAVED);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), row);
        assert_eq!(f.store.points_changed_at().await.unwrap(), changed);
    }

    /// Another admin saves between the screen and its confirmation: other points refuse the form,
    /// and any other setting asks again only when it changes more copies than the screen counted.
    #[tokio::test]
    async fn a_save_made_meanwhile_is_neither_undone_nor_hidden() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, HEVC).await;
        serve(&f, 1, COPY).await;
        let screen = |changes: &'static [(&str, &str)]| {
            let f = &f;
            async move { sent_by(&send(f, &form(f, changes).await).await.1, ACTION) }
        };

        let old = screen(&[("points_hevc", "100")]).await;
        let other = screen(&[("points_hevc", "90")]).await;
        assert_eq!(send(&f, &other).await.1, SAVED);
        let row = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let (status, page) = send(&f, &old).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(page.contains(STALE_FORM), "{page}");
        assert!(control(&page, "points_hevc").contains(r#"value="90""#));
        let (status, page) = send(&f, &without(&old, DRAWN)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(page.contains(UNMARKED_FORM), "{page}");
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), row);

        // The other admin turns the removal of duplicates off and the upgrade engine off: fewer
        // copies are touched than the screen said, so it is not shown again.
        let save_upgrades = |engine_on: bool, dedup: bool| {
            let app = f.app.clone();
            async move {
                app.change_settings(move |s| {
                    s.upgrades.upgrade_interval_secs = if engine_on { 86_400 } else { 0 };
                    s.upgrades.dedup_remove_duplicates = dedup;
                    Ok::<(), ()>(())
                })
                .await
                .unwrap();
            }
        };
        let confirmed = screen(&[("points_hevc", "15")]).await;
        save_upgrades(false, false).await;
        assert_eq!(send(&f, &confirmed).await.1, SAVED);

        // Turned on again meanwhile, both delete copies the screen said nothing of.
        for (engine_on, dedup) in [(false, true), (true, false)] {
            save_upgrades(false, false).await;
            let was = f.stored().await.points.unwrap().hevc.points;
            let to = if was == 100 { "15" } else { "100" };
            let shown = send(&f, &form(&f, &[("points_hevc", to)]).await).await.1;
            assert!(!readable(&shown).contains("duplicate"), "{shown}");
            let confirmed = sent_by(&shown, ACTION);
            save_upgrades(engine_on, dedup).await;
            let row = f.store.raw_ui_setting_row(SETTINGS_KEY);
            let (status, again) = send(&f, &confirmed).await;
            assert_eq!(status, StatusCode::OK, "{engine_on} {dedup}");
            assert!(again.contains("<h1>Change the points?</h1>"), "{again}");
            assert_eq!(again.contains("will be deleted"), dedup);
            assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), row);
            assert_eq!(send(&f, &sent_by(&again, ACTION)).await.1, SAVED);
        }
    }

    const RELEASES: &str =
        "DMM can replace copies in the library with releases that now score more.";
    const ONE_TITLE: &str = "1 title will be played from another copy the library has.";
    const ONE_DUPLICATE: &str = "1 duplicate will be deleted.";

    /// What the screen lists when a save of `changes` is asked about, or `None` when it is saved at
    /// once.
    async fn asked(f: &Fixture, changes: &[(&str, &str)]) -> Option<Vec<String>> {
        let (status, answer) = send(f, &form(f, changes).await).await;
        if status == StatusCode::OK {
            return Some(said(&answer));
        }
        assert_eq!(answer, SAVED, "{changes:?}");
        None
    }

    /// The film 1 of a BluRay copy, which serves it, and an HEVC one.
    async fn two_copies(stored: &Settings, hevc: Held<'_>) -> Fixture {
        let f = fixture_with(stored).await;
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, hevc).await;
        serve(&f, 1, COPY).await;
        f
    }

    /// Ruling 63: while a day of hold runs, what the stored points have still to do is said, and a
    /// change that adds nothing to it asks too.
    #[tokio::test]
    async fn what_an_earlier_change_still_waits_to_do_is_said() {
        for (change, says) in [
            (("points_hevc", "90"), Some("1 copy loses points.")),
            (("points_hdtv", "11"), Some(RELEASES)),
            (("points_hdtv", "9"), None),
        ] {
            let f = two_copies(&record(), HEVC).await;
            let first = send(&f, &form(&f, &[("points_hevc", "100")]).await).await.1;
            assert_eq!(send(&f, &sent_by(&first, ACTION)).await.1, SAVED);
            let mut want = Vec::from_iter(says);
            want.extend([ONE_TITLE, ONE_DUPLICATE]);
            let lines = asked(&f, &[change]).await;
            assert_eq!(lines.expect("a question"), want, "{change:?}");
        }

        // The day after the first start of this build is such a hold, and what it waits to delete
        // was never shown. Once the day is over the same change is saved at once.
        for (read, waits) in [
            (HEVC.read, ONE_DUPLICATE),
            (
                None,
                "1 file has not been read yet, so it is counted by its name. Until DMM reads it, \
                 nothing in the library is replaced or deleted for its points. Once DMM has read \
                 it, up to 1 more duplicate can be deleted.",
            ),
        ] {
            let f = two_copies(&record(), Held { read, ..HEVC }).await;
            let now = crate::now_unix_secs().to_string();
            let started = |at: String| f.store.set_ui_setting("points_changed_at", at);
            started(now).await.unwrap();
            let lines = asked(&f, &[("points_hdtv", "9")]).await;
            assert_eq!(lines.expect("a question"), [waits]);
            started("1".into()).await.unwrap();
            assert_eq!(asked(&f, &[("points_hdtv", "9")]).await, None);
        }
    }

    /// Ruling 64: a file nobody has read moves nothing yet, and the screen says how much more can
    /// happen once each has turned out to be what its names say.
    #[tokio::test]
    async fn the_unread_files_say_what_they_can_add() {
        let unread = Held { read: None, ..HEVC };
        let sentence = |ending: &str| {
            format!(
                "1 file has not been read yet, so it is counted by its name. Until DMM reads it, \
                 nothing in the library is replaced or deleted for its points.{ending}"
            )
        };
        let f = two_copies(&record(), unread).await;
        assert_eq!(
            asked(&f, &[("points_hevc", "100")]).await.unwrap(),
            [
                "1 copy gains points.".to_string(),
                RELEASES.to_string(),
                sentence(
                    " Once DMM has read it, up to 1 more title can be played from another copy \
                     and up to 1 more duplicate deleted."
                ),
            ]
        );
        assert_eq!(
            asked(&f, &[("never_hevc", "on")]).await.unwrap(),
            [
                "1 copy is of a kind you rule out.".to_string(),
                sentence(" Once DMM has read it, up to 1 more duplicate can be deleted."),
            ]
        );
        let mut keeps_duplicates = record();
        keeps_duplicates.upgrades.dedup_remove_duplicates = false;
        let f = two_copies(&keeps_duplicates, unread).await;
        assert_eq!(
            asked(&f, &[("points_hevc", "100")]).await.unwrap()[2],
            sentence(" Once DMM has read it, up to 1 more title can be played from another copy.")
        );
        // A film with one copy has none to change to.
        let f = fixture().await;
        put_film(&f, 1, unread).await;
        let lines = asked(&f, &[("points_hevc", "9")]).await.unwrap();
        assert_eq!(lines, ["1 copy loses points.".to_string(), sentence("")]);
    }

    /// Ruling 65: a change can leave every copy its points and still let releases beat them.
    #[tokio::test]
    async fn a_change_that_lets_other_releases_win_asks() {
        let mut stored = Points::default();
        stored.av1.never = true;
        let changes = [
            ("points_step", "1"),
            ("points_av1", "10000"),
            ("points_remux", "5000"),
            ("never_av1", "off"),
        ];
        for change in changes {
            let mut record = record().with_points(stored.clone());
            let f = fixture_with(&record).await;
            assert_eq!(asked(&f, &[change]).await, None, "an empty library");

            let f = fixture_with(&record).await;
            put_film(&f, 1, COPY).await;
            let lines = asked(&f, &[change]).await;
            assert_eq!(lines.expect("a question"), [RELEASES], "{change:?}");

            record.upgrades.upgrade_interval_secs = 0;
            let f = fixture_with(&record).await;
            put_film(&f, 1, COPY).await;
            assert_eq!(asked(&f, &[change]).await, None, "{change:?}, engine off");
        }
    }

    /// Ruling 66: the ruled-out copies are all counted, and only those the upgrade engine may
    /// replace are promised a replacement.
    #[tokio::test]
    async fn a_ruled_out_copy_is_promised_only_what_the_engine_may_do() {
        use crate::vfs::MediaType::Movie;
        const RULED_OUT: &str = "1 copy is of a kind you rule out.";
        const REPLACED: &str = " DMM replaces it when it finds a release you allow.";
        const LEFT: &str = " DMM leaves it as it is.";
        let never_h264 = [("never_h264", "on")];
        let first = |lines: Option<Vec<String>>| lines.expect("a question").remove(0);
        let keep = |f: &Fixture, held: Held<'_>| {
            let path = format!("/{}/{}", held.hash, held.name);
            let keep = crate::languages::fixtures::keep(&[]);
            let store = f.store.clone();
            let hash = held.hash.to_string();
            async move { store.keep_files(hash, vec![(path, keep)]).await.unwrap() }
        };

        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let line = first(asked(&f, &never_h264).await);
        assert_eq!(line, format!("{RULED_OUT}{REPLACED}"));
        keep(&f, COPY).await;
        let line = first(asked(&f, &never_h264).await);
        assert_eq!(line, format!("{RULED_OUT}{LEFT}"), "kept");
        put_film(&f, 2, Held { hash: "a2", ..COPY }).await;
        assert_eq!(
            first(asked(&f, &never_h264).await),
            "2 copies are of a kind you rule out. DMM replaces 1 of them when it finds a release \
             you allow."
        );
        keep(&f, Held { hash: "a2", ..COPY }).await;
        assert_eq!(
            first(asked(&f, &never_h264).await),
            "2 copies are of a kind you rule out. DMM leaves them as they are."
        );

        // A title that is leaving.
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let now = crate::now_unix_secs();
        f.store
            .set_leaving_if_unlisted(vec![(Movie, 1)], now)
            .await
            .unwrap();
        let line = first(asked(&f, &never_h264).await);
        assert_eq!(line, format!("{RULED_OUT}{LEFT}"), "leaving");

        // A set DMM could not split: another film's file stands beside the film.
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let mut set = f.store.get_torrent("a1".into()).await.unwrap();
        if let crate::torrents::Files::Read(files) = &mut set.files {
            files.push(crate::torrents::fixtures::unplaced(
                "/a1/Another.Film.mkv",
                8_000_000_000,
            ));
        }
        assert!(crate::keeping::is_unsplit_set(&set, &[]));
        f.store.put_torrent("a1".into(), set).await.unwrap();
        let line = first(asked(&f, &never_h264).await);
        assert_eq!(line, format!("{RULED_OUT}{LEFT}"), "an unsplit set");

        // A copy of a resolution put on "Never" goes like any other (rule 26), one an older build
        // marked as picked above its highest resolution too.
        let allowed = Points::seeded(true, false, MaxResolution::P2160);
        let allowed = record().with_points(allowed);
        let uhd = Held {
            name: "Film.2160p.BluRay.x264.mkv",
            resolution: 2160,
            ..COPY
        };
        let never_uhd = [("never_p2160", "on")];
        for picked in [false, true] {
            let f = fixture_with(&allowed).await;
            put_film(&f, 1, uhd).await;
            serve(&f, 1, uhd).await;
            if picked {
                let mark = crate::selection::fixtures::mark("a1");
                let row = crate::picking::fixtures::above_the_limit(&mark);
                f.store.put_raw_row("slot_picks", &movie_slot(1), &row);
            }
            let line = first(asked(&f, &never_uhd).await);
            assert_eq!(line, format!("{RULED_OUT}{REPLACED}"), "{picked}");
        }

        // A spare copy goes as a duplicate or stays, and nothing is fetched in its place.
        for (dedup, want) in [
            (true, vec![RULED_OUT.to_string(), ONE_DUPLICATE.to_string()]),
            (false, vec![format!("{RULED_OUT}{LEFT}")]),
        ] {
            let mut stored = record();
            stored.upgrades.dedup_remove_duplicates = dedup;
            let f = two_copies(&stored, HEVC).await;
            serve(&f, 1, HEVC).await;
            assert_eq!(asked(&f, &never_h264).await.unwrap(), want, "{dedup}");
        }
    }

    /// Another admin's save that lands after the counts were made and before this one takes the
    /// lock is neither lost nor hidden.
    #[tokio::test]
    async fn a_save_that_lands_between_the_count_and_the_lock_is_judged_again() {
        for other_points in [false, true] {
            let mut stored = record();
            stored.upgrades.dedup_remove_duplicates = false;
            let f = two_copies(&stored, HEVC).await;
            let screen = send(&f, &form(&f, &[("points_hevc", "100")]).await).await.1;
            let confirmed = signed(post(ACTION, &sent_by(&screen, ACTION)), &f.token);

            let saves = f.app.connections.lock_saves().await;
            let ui = f.ui.clone();
            let sending = tokio::spawn(async move {
                let resp = ui.handle(confirmed).await;
                (resp.status(), body_text(resp).await)
            });
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            assert!(!sending.is_finished(), "it waits for the lock");
            let mut other = f.stored().await;
            other.upgrades.dedup_remove_duplicates = true;
            if other_points {
                other.points.as_mut().unwrap().hevc.points = 20;
            }
            crate::settings::save(&f.store, &other).await.unwrap();
            drop(saves);

            let (status, page) = sending.await.unwrap();
            if other_points {
                assert_eq!(status, StatusCode::CONFLICT);
                assert!(page.contains(STALE_FORM), "{page}");
            } else {
                assert_eq!(status, StatusCode::OK);
                assert!(said(&page).contains(&ONE_DUPLICATE.to_string()), "{page}");
            }
            assert_eq!(f.stored().await, other, "the other save stands");
        }
    }

    /// A copy that joined the library after the screen was drawn asks nothing again.
    #[tokio::test]
    async fn a_copy_that_came_meanwhile_does_not_ask_again() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let screen = send(&f, &form(&f, &[("points_bluray", "50")]).await)
            .await
            .1;
        put_film(&f, 2, Held { hash: "c1", ..COPY }).await;
        f.app
            .change_settings(|s| {
                s.upgrades.upgrade_idle_secs = 600;
                Ok::<(), ()>(())
            })
            .await
            .unwrap();
        assert_eq!(send(&f, &sent_by(&screen, ACTION)).await.1, SAVED);
        assert_eq!(f.stored().await.upgrades.upgrade_idle_secs, 600);
    }

    #[tokio::test]
    async fn the_counts_are_the_planners() {
        let f = fixture().await;
        // Film 1 is served from its BluRay copy, film 2 has two copies and no slot, and film 3 one
        // copy in AV1.
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, HEVC).await;
        serve(&f, 1, COPY).await;
        put_film(&f, 2, Held { hash: "a2", ..COPY }).await;
        put_film(&f, 2, Held { hash: "b2", ..HEVC }).await;
        let av1 = Held {
            hash: "a3",
            name: "Film.1080p.BluRay.AV1.mkv",
            read: Some(Codec::Av1),
            ..COPY
        };
        put_film(&f, 3, av1).await;
        // A file of a show that carries two episodes is one copy.
        let double = Held {
            hash: "a4",
            name: "Show.S01E01E02.1080p.WEB-DL.x265.mkv",
            ..HEVC
        };
        put(&f, double, show(4, "A Show", "2002"), |path, bytes| {
            episode_file(path, bytes, 4, &[(1, 1), (1, 2)])
        })
        .await;

        // Dedup removes both HEVC copies under the points as they are (ruling 63).
        let as_it_is = Preview {
            duplicates: 2,
            ..Preview::default()
        };
        assert_eq!(preview_of(&f, |_| {}).await, as_it_is);
        assert_eq!(
            preview_of(&f, |p| p.step = 30).await,
            as_it_is,
            "the step counts no copy"
        );
        let change = |p: &mut Points| {
            p.hevc.points = 100;
            p.av1.never = true;
            p.av1.points = -5;
        };
        let counted = preview_of(&f, change).await;
        assert_eq!(
            counted,
            Preview {
                ruled_out: 1,
                replaceable: 1,
                gain: 3,
                more_win: true,
                served_from_another: 2,
                duplicates: 2,
                ..Preview::default()
            }
        );

        // The day of hold after a change, of the points or a language, is not what is counted.
        let now = crate::now_unix_secs().to_string();
        for key in ["points_changed_at", "languages_changed_at"] {
            f.store.set_ui_setting(key, now.clone()).await.unwrap();
        }
        assert_eq!(preview_of(&f, change).await, counted);

        // What the repoint then moves is what was counted.
        for key in ["points_changed_at", "languages_changed_at"] {
            f.store.set_ui_setting(key, "1".into()).await.unwrap();
        }
        let mut prefs = f.stored().await.to_config(&f.app.env).acquisition.prefs;
        change(&mut prefs.points);
        let meta = film(1, "A Film", "2001").metadata();
        let shown = crate::tasks::test_support::shown_as_identified(
            (f.store.load_all_infos().await.into_values())
                .map(|info| (info, meta.clone()))
                .collect(),
        );
        let moved = crate::selection::repoint_to_better_copies(
            &f.store,
            &crate::read_activity::ReadActivity::without_startup_grace(),
            std::time::Duration::from_secs(300),
            &Default::default(),
            &shown,
            &prefs,
        )
        .await;
        assert_eq!(moved, counted.served_from_another);
    }

    /// An episode two copies hold and no slot names is listed once for each, and the scan's next pass
    /// gives it a slot on the better one. Nothing it is played from changes by that, so it is not
    /// counted, and a change that does no more is saved at once in a day of hold too. A slot that
    /// moves is counted.
    #[tokio::test]
    async fn an_episode_that_gets_its_first_slot_is_not_played_from_another() {
        let mut keeps_duplicates = record();
        keeps_duplicates.upgrades.dedup_remove_duplicates = false;
        let f = fixture_with(&keeps_duplicates).await;
        for held in [COPY, HEVC] {
            put(&f, held, show(4, "A Show", "2002"), |path, bytes| {
                episode_file(path, bytes, 4, &[(1, 1)])
            })
            .await;
        }
        assert_eq!(preview_of(&f, |_| {}).await, Preview::default());
        let counted = preview_of(&f, |p| p.hevc.points = 100).await;
        assert_eq!((counted.gain, counted.served_from_another), (1, 0));
        let now = crate::now_unix_secs().to_string();
        f.store
            .set_ui_setting("points_changed_at", now)
            .await
            .unwrap();
        assert_eq!(asked(&f, &[("points_hdtv", "9")]).await, None);

        let entry = SelectionEntry {
            hash: COPY.hash.into(),
            file_path: format!("/{}/{}", COPY.hash, COPY.name),
        };
        let slot = crate::store::episode_slot(4, 1, 1);
        f.store.put_selection(slot, entry).await.unwrap();
        let counted = preview_of(&f, |p| p.hevc.points = 100).await;
        assert_eq!(counted.served_from_another, 1);
    }

    /// A pack that holds an episode in two files counts by the one its slot names, and a change that
    /// moves the slot to the other file is counted as a title played from another (ruling 114 of
    /// the points plan).
    #[tokio::test]
    async fn an_episode_a_pack_holds_twice_counts_by_the_file_its_slot_names() {
        let f = fixture_with(&record()).await;
        let on_the_episode = |path: &str, bytes: u64| episode_file(path, bytes, 4, &[(1, 1)]);
        // The two files as two torrents, put together in one.
        for held in [Held { hash: "b1", ..COPY }, HEVC] {
            let held = Held { hash: "b1", ..held };
            put(&f, held, show(4, "A Show", "2002"), on_the_episode).await;
        }
        let path = |held: Held<'_>| format!("/b1/{}", held.name);
        let mut rec = f.store.get_torrent("b1".into()).await.unwrap();
        let crate::torrents::Files::Read(files) = &mut rec.files else {
            panic!("its files are read");
        };
        files.push(FileRecord {
            quality: Some(QualitySummary {
                source_tier: COPY.source.tier(),
                ..files[0].quality.clone().unwrap()
            }),
            ..on_the_episode(&path(COPY), COPY.bytes)
        });
        f.store.put_torrent("b1".into(), rec).await.unwrap();
        let mut info = f.store.get_info("id-b1".into()).await.unwrap();
        info.files.push(TorrentFile {
            id: 2,
            path: path(COPY),
            bytes: COPY.bytes,
            selected: 1,
        });
        let infos = vec![(info.id.clone(), info)];
        f.store.put_infos(infos).await.unwrap();
        let entry = SelectionEntry {
            hash: "b1".into(),
            file_path: path(COPY),
        };
        let slot = crate::store::episode_slot(4, 1, 1);
        f.store.put_selection(slot, entry).await.unwrap();

        let counted = preview_of(&f, |p| p.hevc.points = 100).await;
        let of_the_copies = (counted.gain, counted.lose, counted.by_name_only);
        assert_eq!(
            of_the_copies,
            (0, 0, 0),
            "the BluRay file is the one played"
        );
        assert_eq!(counted.served_from_another, 1);
        assert_eq!(preview_of(&f, |p| p.h264.points = -1).await.lose, 1);
    }

    /// A copy that was ruled out already is not counted again, and outside a day of hold a change
    /// that adds nothing to what the stored points do is saved at once. The titles and duplicates
    /// are all that the new points do (ruling 63).
    #[tokio::test]
    async fn a_change_that_adds_nothing_is_no_question() {
        let mut never_h264 = Points::default();
        never_h264.h264.never = true;
        let f = two_copies(&record().with_points(never_h264), HEVC).await;
        let counted = preview_of(&f, |p| p.bluray.never = true).await;
        let still_to_do = Preview {
            served_from_another: 1,
            duplicates: 1,
            ..Preview::default()
        };
        assert_eq!(counted, still_to_do);
        // Allowed again, the BluRay copy keeps its slot and the other becomes the duplicate.
        let counted = preview_of(&f, |p| p.h264.never = false).await;
        let want = Preview {
            more_win: true,
            duplicates: 1,
            ..Preview::default()
        };
        assert_eq!(counted, want);
        assert_eq!(asked(&f, &[("never_bluray", "on")]).await, None);
    }

    /// Rule 19: a file DMM has not read for its picture is counted by its name, and neither moves a
    /// title nor goes, whatever that name promises.
    #[tokio::test]
    async fn a_file_nobody_has_read_is_counted_by_its_name_and_moves_nothing() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, Held { read: None, ..HEVC }).await;
        serve(&f, 1, COPY).await;
        let raised = preview_of(&f, |p| p.hevc.points = 100).await;
        let by_name = Preview {
            gain: 1,
            more_win: true,
            by_name_only: 1,
            more_titles: 1,
            more_duplicates: 1,
            ..Preview::default()
        };
        assert_eq!(raised, by_name);
        let never = preview_of(&f, |p| p.hevc.never = true).await;
        assert_eq!(
            never,
            Preview {
                ruled_out: 1,
                one_goes: true,
                by_name_only: 1,
                more_duplicates: 1,
                ..Preview::default()
            }
        );
        // An unread file alone asks nothing.
        assert_eq!(
            send(&f, &form(&f, &[("points_hdtv", "9")]).await).await.1,
            SAVED
        );
    }

    /// Rules 38 and 40: the screen judges each file under the new points as they will count it. A
    /// file goes by the track the new points pick, and one that 99f926c read, without its sound,
    /// counts by its names as soon as the new points weigh the sound, and as read before that.
    #[tokio::test]
    async fn a_change_of_the_sound_is_counted_by_the_track_it_picks() {
        let named = Held {
            name: "Film.1080p.BluRay.DTS.5.1.x264.mkv",
            ..COPY
        };
        let f = fixture().await;
        put_film(&f, 1, named).await;
        let path = format!("/{}/{}", named.hash, named.name);
        let video = Video {
            codec: Some(Codec::H264),
            picture: Some(Picture::Sdr),
            ..Video::default()
        };
        let read = async |sounds: &[(Sound, u32)]| {
            let mut tracks = mkv(&["eng"], &["eng"]);
            let track = tracks.remove(0);
            tracks.extend(sounds.iter().map(|(format, channels)| crate::probe::Track {
                format: Some(*format),
                channels: Some(*channels),
                ..track.clone()
            }));
            let (hash, path) = (named.hash.to_string(), path.clone());
            let probed = Probed { tracks, video };
            let stored = f.store.put_reading(hash, path, named.bytes, probed, 2);
            stored.await.unwrap();
        };
        let never_dts = |p: &mut Points| p.dts.never = true;
        read(&[(Sound::Dts, 6), (Sound::Aac, 2)]).await;
        assert_eq!(preview_of(&f, never_dts).await, Preview::default());
        let worse = preview_of(&f, |p| (p.dts.points, p.stereo.points) = (-9, -1)).await;
        assert_eq!((worse.lose, worse.by_name_only), (1, 0));
        read(&[(Sound::Dts, 6)]).await;
        let ruled_out = preview_of(&f, never_dts).await;
        assert_eq!((ruled_out.ruled_out, ruled_out.by_name_only), (1, 0));

        let key = format!("{}|{path}", named.hash);
        let store = &f.store;
        store.put_raw_row("file_languages", &key, BY_99F926C.as_bytes());
        let by_its_name = preview_of(&f, never_dts).await;
        let counted = (by_its_name.ruled_out, by_its_name.by_name_only);
        assert_eq!(counted, (1, 1));
        let other_kind = preview_of(&f, |p| p.bluray.points = 0).await;
        assert_eq!((other_kind.lose, other_kind.by_name_only), (1, 0));
    }

    /// What 99f926c stored of an H.264 file in SDR: its tracks, without what they say of the sound.
    const BY_99F926C: &str = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"eng"},{"kind":"Subtitle","language":"eng"}],"video":{"codec":"H264","picture":"Sdr","width":0,"height":0}}"#;

    /// Rule 29 for the sound: names seldom say mono, so "Never" on it counts no copy while the files
    /// are not read for their sound. The admin is asked then all the same, and told that DMM can
    /// find such copies as it reads the files. So they are when the sound or the channels start to
    /// count, since comparisons then wait for the files.
    #[tokio::test]
    async fn a_sound_no_name_gives_is_asked_about_until_the_files_are_read_for_it() {
        const ONE: &str = "1 file has not been read for its sound yet, so its sound is counted by \
             its name. Until DMM reads it, nothing in the library is replaced or deleted for its \
             points.";
        const FOUND: &str = " DMM can then find that it is of a kind you rule out";
        for engine_on in [true, false] {
            let mut stored = record();
            stored.upgrades.upgrade_interval_secs = u64::from(engine_on) * 86_400;
            let f = fixture_with(&stored).await;
            put_film(&f, 1, COPY).await;
            let key = format!("{}|/{}/{}", COPY.hash, COPY.hash, COPY.name);
            f.store
                .put_raw_row("file_languages", &key, BY_99F926C.as_bytes());
            let found = match engine_on {
                true => {
                    format!("{ONE}{FOUND}, and replaces it when it finds a release you allow.")
                }
                false => format!("{ONE}{FOUND}."),
            };
            for never in ["never_mono", "never_aac"] {
                let said = asked(&f, &[(never, "on")]).await;
                assert_eq!(said, Some(vec![found.clone()]), "{never}, {engine_on}");
            }
            let mut said = asked(&f, &[("points_seven_one", "9")]).await.unwrap();
            assert_eq!(said.pop().as_deref(), Some(ONE), "{engine_on}");

            // Read for its sound, the file says that it is of no such kind.
            put_film(&f, 1, COPY).await;
            assert_eq!(asked(&f, &[("never_mono", "on")]).await, None);
        }
    }

    /// A film's copy that 99f926c read, so not for its sound.
    async fn put_film_unheard(f: &Fixture, id: u64, held: Held<'_>) {
        put_film(f, id, held).await;
        let key = format!("{}|/{}/{}", held.hash, held.hash, held.name);
        f.store
            .put_raw_row("file_languages", &key, BY_99F926C.as_bytes());
    }

    /// A film's copy with DD+ that was read before DMM read whether that is Atmos.
    async fn put_film_before_atmos(f: &Fixture, id: u64, held: Held<'_>) {
        put_film(f, id, held).await;
        let row = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"eng","format":"DdPlus","channels":6},{"kind":"Subtitle","language":"eng"}],"video":{"codec":"H264","picture":"Sdr","width":0,"height":0},"sound_read":true,"commentary_read":true}"#;
        let key = format!("{}|/{}/{}", held.hash, held.hash, held.name);
        f.store.put_raw_row("file_languages", &key, row.as_bytes());
    }

    /// A file of which only whether its DD+ is Atmos is unread has said all else, so it can turn out
    /// to be of no other kind put on "Never". The change that first tells the two apart is asked
    /// about, also where the sound mattered before.
    #[tokio::test]
    async fn a_file_not_read_for_atmos_can_turn_out_to_be_that_and_nothing_else() {
        const ONE: &str = "1 file has not been read for Atmos yet, so its DD+ counts as Atmos only \
             if its name says so. Until DMM reads it, nothing in the library is replaced or deleted \
             for its points.";
        const FOUND: &str = " DMM can then find that it is of a kind you rule out";
        for engine_on in [true, false] {
            let mut points = Points::default();
            points.dts.points = 1;
            let mut stored = record().with_points(points.clone());
            stored.upgrades.upgrade_interval_secs = u64::from(engine_on) * 86_400;
            let f = fixture_with(&stored).await;
            put_film_before_atmos(&f, 1, COPY).await;
            let does = match engine_on {
                true => ", and replaces it when it finds a release you allow.",
                false => ".",
            };
            for never in [
                "never_av1",
                "never_dolby_vision_only",
                "never_mono",
                "never_aac",
            ] {
                assert_eq!(asked(&f, &[(never, "on")]).await, None, "{never}");
            }
            let never_atmos = asked(&f, &[("never_dd_plus_atmos", "on")]).await;
            assert_eq!(never_atmos, Some(vec![format!("{ONE}{FOUND}{does}")]));
            let mut said = asked(&f, &[("points_dd_plus_atmos", "7")]).await.unwrap();
            assert_eq!(said.pop().as_deref(), Some(ONE), "{engine_on}");

            // While the two differ already, another kind on "Never" is none this file can be.
            points.dd_plus_atmos.points = 5;
            stored = stored.with_points(points);
            let f = fixture_with(&stored).await;
            put_film_before_atmos(&f, 1, COPY).await;
            for never in [
                "never_av1",
                "never_dolby_vision_only",
                "never_mono",
                "never_aac",
            ] {
                assert_eq!(asked(&f, &[(never, "on")]).await, None, "{never}");
            }
            let both = [("never_dd_plus_atmos", "on"), ("never_truehd_atmos", "on")];
            let said = asked(&f, &both).await;
            assert_eq!(said, Some(vec![format!("{ONE}{FOUND}{does}")]));
        }
    }

    /// A file counted as a ruled-out copy by its name is not said again among those DMM can find to
    /// be one once it reads them. Beside such a file, the others are "more" copies.
    #[tokio::test]
    async fn a_file_its_name_rules_out_is_said_once() {
        let named = Held {
            name: "Film.1080p.BluRay.DTS.5.1.x264.mkv",
            ..COPY
        };
        let f = fixture().await;
        put_film_unheard(&f, 1, named).await;
        let never_dts = [("never_dts", "on")];
        let ruled_out =
            "1 copy is of a kind you rule out. DMM replaces it when it finds a release you allow.";
        assert_eq!(
            asked(&f, &never_dts).await.expect("a question"),
            [
                ruled_out,
                "1 file has not been read for its sound yet, so its sound is counted by its name. \
                 Until DMM reads it, nothing in the library is replaced or deleted for its points.",
            ]
        );
        put_film_unheard(&f, 2, Held { hash: "a2", ..COPY }).await;
        assert_eq!(
            asked(&f, &never_dts).await.expect("a question"),
            [
                ruled_out,
                "2 files have not been read for their sound yet, so their sound is counted by \
                 their names. Until DMM reads them, nothing in the library is replaced or deleted \
                 for their points. DMM can then find one more copy of a kind you rule out among \
                 them, and replaces it when it finds a release you allow.",
            ]
        );
        put_film_unheard(&f, 3, Held { hash: "a3", ..COPY }).await;
        let said = can_find(&f, &never_dts).await;
        assert_eq!(
            said,
            "DMM can then find more copies of a kind you rule out among them, and replaces those \
             when it finds a release you allow."
        );
    }

    /// The copies DMM can find to be of a ruled-out kind as it reads them are promised only what the
    /// upgrade engine may do, as those the names tell are: a title that is leaving is left.
    #[tokio::test]
    async fn a_copy_that_can_turn_out_ruled_out_is_promised_only_what_the_engine_may_do() {
        let f = fixture().await;
        put_film_unheard(&f, 1, COPY).await;
        let leaving = vec![(crate::vfs::MediaType::Movie, 1)];
        let now = crate::now_unix_secs();
        f.store.set_leaving_if_unlisted(leaving, now).await.unwrap();
        let never_mono = [("never_mono", "on")];
        assert_eq!(
            asked(&f, &never_mono).await.expect("a question"),
            [
                "1 file has not been read for its sound yet, so its sound is counted by its name. \
                 Until DMM reads it, nothing in the library is replaced or deleted for its points. \
                 DMM can then find that it is of a kind you rule out, and leaves it as it is.",
            ]
        );
        for (id, hash) in [(2, "a2"), (3, "a3")] {
            put_film_unheard(&f, id, Held { hash, ..COPY }).await;
        }
        assert_eq!(
            asked(&f, &never_mono).await.expect("a question"),
            [
                "3 files have not been read for their sound yet, so their sound is counted by \
                 their names. Until DMM reads them, nothing in the library is replaced or deleted \
                 for their points. DMM can then find copies of a kind you rule out among them, and \
                 replaces up to 2 of those when it finds a release you allow.",
            ]
        );
    }

    /// "Never" on a resolution, a codec or a picture is asked about as one on a sound is, while files
    /// are not read for it, since a name can be wrong or leave it out. A file read for all but its
    /// sound has said all three.
    #[tokio::test]
    async fn a_codec_or_a_picture_no_name_gives_is_asked_about_until_the_files_are_read() {
        const ONE: &str = "1 file has not been read yet, so it is counted by its name. Until DMM \
             reads it, nothing in the library is replaced or deleted for its points. DMM can then \
             find that it is of a kind you rule out";
        let unread = Held { read: None, ..COPY };
        for engine_on in [true, false] {
            let mut stored = record();
            stored.upgrades.upgrade_interval_secs = u64::from(engine_on) * 86_400;
            let ending = match engine_on {
                true => ", and replaces it when it finds a release you allow.",
                false => ".",
            };
            for never in ["never_av1", "never_dolby_vision_only", "never_p720"] {
                let f = fixture_with(&stored).await;
                put_film(&f, 1, unread).await;
                let said = asked(&f, &[(never, "on")]).await;
                assert_eq!(said, Some(vec![format!("{ONE}{ending}")]), "{never}");

                let f = fixture_with(&stored).await;
                put_film_unheard(&f, 1, COPY).await;
                assert_eq!(asked(&f, &[(never, "on")]).await, None, "{never}");
            }
        }

        // The files that wait for their sound alone are told apart from those not read for this.
        let mut weighs_the_sound = Points::default();
        weighs_the_sound.dts.points = 5;
        let f = fixture_with(&record().with_points(weighs_the_sound)).await;
        put_film(&f, 1, unread).await;
        for (id, hash) in [(2, "a2"), (3, "a3")] {
            put_film_unheard(&f, id, Held { hash, ..COPY }).await;
        }
        let counted = preview_of(&f, |p| p.av1.never = true).await;
        let of_the_files = (counted.by_name_only, counted.for_the_sound);
        assert_eq!((of_the_files, counted.can_be_ruled_out), ((3, 2), 1));
        // Of three files only the one can be it, so the sentence speaks of one.
        assert_eq!(
            asked(&f, &[("never_av1", "on")]).await.expect("a question"),
            [
                "3 files have not been read yet, so they are counted by their names. For 2 of them \
                 only the sound is still to be read. Until DMM reads them, nothing in the library \
                 is replaced or deleted for their points. DMM can then find a copy of a kind you \
                 rule out among them, and replaces it when it finds a release you allow.",
            ]
        );
    }

    /// What the screen says DMM can find of a kind ruled out, and all it says after, when a save of
    /// `changes` is asked about.
    async fn can_find(f: &Fixture, changes: &[(&str, &str)]) -> String {
        let lines = asked(f, changes).await.expect("a question");
        let last = lines.last().expect("a line");
        let start = last.find("DMM can then").expect(last);
        last[start..].to_string()
    }

    /// The torrents `hashes` are listed as finished with their files lost.
    fn lose(f: &Fixture, hashes: &[&str]) {
        let lost: Vec<Torrent> = (hashes.iter())
            .map(|hash| Torrent {
                id: format!("id-{hash}"),
                hash: hash.to_string(),
                status: "downloaded".into(),
                lost: true,
                ..Default::default()
            })
            .collect();
        f.app.engine.unfinished().note_listing(&lost, 1);
    }

    /// The scan moves no slot onto a copy whose files the debrid service has lost, and such a copy
    /// makes no other redundant (`tasks::a_lost_copy_takes_no_slot_and_makes_no_other_redundant`).
    /// So the screen announces neither, whichever of the two copies of a film is the lost one.
    #[tokio::test]
    async fn a_lost_copy_moves_no_title_and_makes_no_duplicate() {
        for (lost, hevc, says) in [
            (HEVC.hash, "100", vec!["1 copy gains points.", RELEASES]),
            (COPY.hash, "9", vec!["1 copy loses points."]),
        ] {
            let f = two_copies(&record(), HEVC).await;
            let of_two = asked(&f, &[("points_hevc", hevc)]).await.unwrap();
            assert!(of_two.contains(&ONE_DUPLICATE.to_string()), "{of_two:?}");
            lose(&f, &[lost]);
            let lines = asked(&f, &[("points_hevc", hevc)]).await;
            assert_eq!(lines.expect("a question"), says, "{lost}");
        }
    }

    /// A copy that turns out to be of a kind on "Never" gives its film to another copy the library
    /// has, when that is an allowed one, and nothing is fetched. The screen says so, for a codec, a
    /// picture and a sound alike, and with the upgrade engine or the duplicates' removal off, and
    /// does not say that the copy is left as it is, since it can go as a duplicate then.
    #[tokio::test]
    async fn a_copy_that_can_turn_out_ruled_out_gives_way_to_another_the_library_has() {
        const ANOTHER: &str = "DMM can then find that it is of a kind you rule out, and plays its \
             title from another copy the library has.";
        const REPLACED: &str = "DMM can then find that it is of a kind you rule out, and replaces \
             it when it finds a release you allow.";
        let unread = Held { read: None, ..COPY };
        for (engine_on, dedup) in [(true, true), (true, false), (false, true)] {
            let mut stored = record();
            stored.upgrades.upgrade_interval_secs = u64::from(engine_on) * 86_400;
            stored.upgrades.dedup_remove_duplicates = dedup;
            for never in ["never_av1", "never_dolby_vision_only", "never_mono"] {
                let f = fixture_with(&stored).await;
                if never == "never_mono" {
                    put_film_unheard(&f, 1, COPY).await;
                } else {
                    put_film(&f, 1, unread).await;
                }
                put_film(&f, 1, HEVC).await;
                serve(&f, 1, COPY).await;
                let said = can_find(&f, &[(never, "on")]).await;
                assert!(
                    said.starts_with(ANOTHER),
                    "{never}, {engine_on}, {dedup}: {said}"
                );
                assert!(!said.contains("replaces"), "{said}");
                assert!(!said.contains("leaves"), "{said}");
            }
        }

        // The other copy is of a kind on "Never" itself, or lost, so it does not serve in its place.
        let mut never_hevc = Points::default();
        never_hevc.hevc.never = true;
        for (stored, lost) in [(record().with_points(never_hevc), false), (record(), true)] {
            let f = fixture_with(&stored).await;
            put_film(&f, 1, unread).await;
            put_film(&f, 1, HEVC).await;
            serve(&f, 1, COPY).await;
            if lost {
                lose(&f, &[HEVC.hash]);
            }
            let said = can_find(&f, &[("never_av1", "on")]).await;
            assert!(said.starts_with(REPLACED), "lost: {lost}: {said}");
        }

        // The unread copy is the lost one, so the library plays the other already.
        let f = fixture().await;
        put_film(&f, 1, unread).await;
        put_film(&f, 1, HEVC).await;
        for held in [
            Held {
                hash: "a4",
                ..unread
            },
            Held { hash: "b4", ..HEVC },
        ] {
            put(&f, held, show(4, "A Show", "2002"), |path, bytes| {
                episode_file(path, bytes, 4, &[(1, 1)])
            })
            .await;
        }
        serve(&f, 1, COPY).await;
        lose(&f, &[COPY.hash, "a4"]);
        let said = can_find(&f, &[("never_av1", "on")]).await;
        let both = "DMM can then find copies of a kind you rule out among them, and plays their \
                    titles from other copies the library has.";
        assert!(said.starts_with(both), "{said}");

        // Beside a film with one copy, the one sentence says what happens to each.
        let f = fixture().await;
        put_film(&f, 1, unread).await;
        put_film(&f, 1, HEVC).await;
        serve(&f, 1, COPY).await;
        for (id, hash) in [(2, "a2"), (3, "a3")] {
            put_film(&f, id, Held { hash, ..unread }).await;
        }
        let said = can_find(&f, &[("never_av1", "on")]).await;
        let both = "DMM can then find copies of a kind you rule out among them, replaces up to 2 \
                    of those when it finds a release you allow, and plays up to 1 of their titles \
                    from another copy the library has.";
        assert!(said.starts_with(both), "{said}");
    }

    /// The show 4 with one episode in a pack that holds it in the two files `held`, the first of
    /// which its slot names.
    async fn pack_with_two_files(f: &Fixture, held: [Held<'_>; 2]) {
        let on_it = |path: &str, bytes: u64| episode_file(path, bytes, 4, &[(1, 1)]);
        let path = |held: Held<'_>| format!("/{}/{}", held.hash, held.name);
        let mut files = Vec::new();
        let mut listed = Vec::new();
        for held in held {
            put(f, held, show(4, "A Show", "2002"), on_it).await;
            let rec = f.store.get_torrent(held.hash.into()).await.unwrap();
            files.extend(rec.read_files().to_vec());
            listed.push(TorrentFile {
                id: listed.len() as u32 + 1,
                path: path(held),
                bytes: held.bytes,
                selected: 1,
            });
        }
        let [first, _] = held;
        let mut rec = f.store.get_torrent(first.hash.into()).await.unwrap();
        rec.files = crate::torrents::Files::Read(files);
        f.store.put_torrent(first.hash.into(), rec).await.unwrap();
        let id = format!("id-{}", first.hash);
        let mut info = f.store.get_info(id.clone()).await.unwrap();
        info.files = listed;
        f.store.put_infos(vec![(id, info)]).await.unwrap();
        let entry = SelectionEntry {
            hash: first.hash.into(),
            file_path: path(first),
        };
        let slot = crate::store::episode_slot(4, 1, 1);
        f.store.put_selection(slot, entry).await.unwrap();
    }

    /// Of an episode a pack holds in two files, each file is asked about by what is unread of that
    /// file: the screen comes up when either was not read for its codec, and not when both were and
    /// one waits for its sound alone.
    #[tokio::test]
    async fn each_file_of_an_episode_is_asked_about_by_what_is_unread_of_it() {
        let mut weighs_the_sound = Points::default();
        weighs_the_sound.dts.points = 5;
        let stored = record().with_points(weighs_the_sound);
        let other = Held {
            hash: COPY.hash,
            ..HEVC
        };
        let unheard = |f: &Fixture, held: Held<'_>| {
            let key = format!("{}|/{}/{}", held.hash, held.hash, held.name);
            f.store
                .put_raw_row("file_languages", &key, BY_99F926C.as_bytes());
        };
        let never_av1 = [("never_av1", "on")];

        // The file that plays waits for its sound alone, and the other was never read.
        let f = fixture_with(&stored).await;
        pack_with_two_files(
            &f,
            [
                COPY,
                Held {
                    read: None,
                    ..other
                },
            ],
        )
        .await;
        unheard(&f, COPY);
        assert_eq!(
            asked(&f, &never_av1).await.expect("a question"),
            [
                "2 files have not been read yet, so they are counted by their names. For 1 of them \
                 only the sound is still to be read. Until DMM reads them, nothing in the library \
                 is replaced or deleted for their points. DMM can then find a copy of a kind you \
                 rule out among them, and plays its title from another copy the library has.",
            ]
        );

        // The file that plays is read, and the other waits for its sound alone.
        let f = fixture_with(&stored).await;
        pack_with_two_files(&f, [COPY, other]).await;
        unheard(&f, other);
        assert_eq!(asked(&f, &never_av1).await, None);
    }

    /// A copy the new points rule out and give fewer points is said once, as ruled out.
    #[tokio::test]
    async fn a_ruled_out_copy_is_not_said_to_lose_points_too() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let change = [("never_h264", "on"), ("points_h264", "-5")];
        let ruled_out =
            "1 copy is of a kind you rule out. DMM replaces it when it finds a release you allow.";
        assert_eq!(asked(&f, &change).await.expect("a question"), [ruled_out]);
    }

    /// A file whose name gives a kind that is on "Never" already is nothing new for another kind put
    /// there, so nothing is asked.
    #[tokio::test]
    async fn an_unread_file_ruled_out_before_asks_nothing() {
        let mut never_hevc = Points::default();
        never_hevc.hevc.never = true;
        let f = fixture_with(&record().with_points(never_hevc)).await;
        put_film(&f, 1, Held { read: None, ..HEVC }).await;
        assert_eq!(asked(&f, &[("never_av1", "on")]).await, None);
    }

    /// Rule 43: a form 99f926c drew, left open over the update, has no field of the sound and the
    /// fingerprint of points without it. It is refused as drawn before another save, confirmed or
    /// not, so it does not put the sound back to 0.
    #[tokio::test]
    async fn a_form_of_99f926c_is_refused_and_the_points_of_the_sound_stay() {
        let mut points = Points::default();
        points.truehd.points = 50;
        points.dts.never = true;
        let f = fixture_with(&record().with_points(points.clone())).await;
        let of_the_sound: Vec<_> = Sound::ALL
            .map(AKind::Sound)
            .into_iter()
            .chain(Channels::ALL.map(AKind::Channels))
            .collect();
        let fields = &KIND_FIELDS[KIND_FIELDS.len() - of_the_sound.len()..];
        // The points as that build stored them, in the order of its fields.
        let mut text = serde_json::to_string(&points).unwrap();
        let mut old_form = form(&f, &[("points_bluray", "50")]).await;
        for field in fields {
            let start = text.find(&format!(r#""{}":"#, field.name)).unwrap();
            let end = start + text[start..].find("},").unwrap() + 2;
            text.replace_range(start..end, "");
            old_form = without(&without(&old_form, field.points), field.never);
        }
        let drawn = super::super::fingerprint_of(&text);
        let old_form = edited(&old_form, &[(DRAWN, &drawn)]);
        let before = f.store.ui_setting(SETTINGS_KEY).await;
        for sent in [old_form.clone(), edited(&old_form, &[(CONFIRMED, "1")])] {
            let (status, body) = send(&f, &sent).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(body.contains(STALE_FORM), "{body}");
            assert_eq!(f.store.ui_setting(SETTINGS_KEY).await, before);
        }
        assert_eq!(f.store.points_changed_at().await.unwrap(), None);
    }

    #[test]
    fn one_copy_and_one_title_read_as_one() {
        let one = Preview {
            ruled_out: 1,
            replaceable: 1,
            one_goes: false,
            lose: 1,
            gain: 1,
            more_win: true,
            served_from_another: 1,
            duplicates: 1,
            by_name_only: 1,
            for_the_sound: 0,
            for_atmos: 0,
            can_be_ruled_out: 0,
            give_way: 0,
            titles_given: 0,
            can_be_replaced: 0,
            one_can_go: false,
            more_titles: 1,
            more_duplicates: 1,
        };
        assert_eq!(
            counts_said(&one, true),
            [
                "1 copy is of a kind you rule out. DMM replaces it when it finds a release you \
                 allow.",
                "1 copy loses points and 1 gains.",
                RELEASES,
                "1 title will be played from another copy the library has.",
                "1 duplicate will be deleted.",
                "1 file has not been read yet, so it is counted by its name. Until DMM reads it, \
                 nothing in the library is replaced or deleted for its points. Once DMM has read \
                 it, up to 1 more title can be played from another copy and up to 1 more duplicate \
                 deleted.",
            ]
        );
        let several = Preview {
            ruled_out: 30,
            replaceable: 30,
            one_goes: false,
            lose: 41,
            gain: 12,
            more_win: false,
            served_from_another: 5,
            duplicates: 4,
            by_name_only: 210,
            for_the_sound: 0,
            for_atmos: 0,
            can_be_ruled_out: 0,
            give_way: 0,
            titles_given: 0,
            can_be_replaced: 0,
            one_can_go: false,
            more_titles: 12,
            more_duplicates: 40,
        };
        assert_eq!(
            counts_said(&several, true),
            [
                "30 copies are of a kind you rule out. DMM replaces each when it finds a release \
                 you allow.",
                "41 copies lose points and 12 gain.",
                "5 titles will be played from another copy the library has.",
                "4 duplicates will be deleted.",
                "210 files have not been read yet, so they are counted by their names. Until DMM \
                 reads them, nothing in the library is replaced or deleted for their points. Once \
                 DMM has read them, up to 12 more titles can be played from another copy and up to \
                 40 more duplicates deleted.",
            ]
        );
        for (more_titles, more_duplicates, ending) in [
            (
                0,
                0,
                "Until DMM reads them, nothing in the library is replaced or deleted for their \
                 points.",
            ),
            (
                12,
                0,
                "Once DMM has read them, up to 12 more titles can be played from another copy.",
            ),
            (
                0,
                40,
                "Once DMM has read them, up to 40 more duplicates can be deleted.",
            ),
        ] {
            let p = Preview {
                by_name_only: 2,
                more_titles,
                more_duplicates,
                ..Preview::default()
            };
            let lines = counts_said(&p, true);
            assert!(lines[0].ends_with(ending), "{lines:?}");
        }
        // The files read before DMM read the sound are told apart from those read for nothing.
        for (by_name_only, for_the_sound, for_atmos, says) in [
            (
                8,
                8,
                0,
                "8 files have not been read for their sound yet, so their sound is counted by their \
                 names. Until DMM reads them, nothing in the library is replaced or deleted for \
                 their points. DMM can then find copies of a kind you rule out among them, and \
                 replaces those when it finds a release you allow.",
            ),
            (
                8,
                0,
                8,
                "8 files have not been read for Atmos yet, so their DD+ counts as Atmos only if their \
                 names say so. Until DMM reads them, nothing in the library is replaced or deleted \
                 for their points. DMM can then find copies of a kind you rule out among them, and \
                 replaces those when it finds a release you allow.",
            ),
            (
                9,
                5,
                4,
                "9 files have not been read for their sound yet, so their sound is counted by their \
                 names. For 4 of them only Atmos is still to be read. Until DMM reads them, nothing \
                 in the library is replaced or deleted for their points. DMM can then find copies of \
                 a kind you rule out among them, and replaces those when it finds a release you \
                 allow.",
            ),
            (
                9,
                4,
                3,
                "9 files have not been read yet, so they are counted by their names. For 4 of them \
                 only the sound is still to be read. For 3 of them only Atmos is still to be read. \
                 Until DMM reads them, nothing in the library is replaced or deleted for their \
                 points. DMM can then find copies of a kind you rule out among them, and replaces \
                 those when it finds a release you allow.",
            ),
            (
                9,
                8,
                0,
                "9 files have not been read yet, so they are counted by their names. For 8 of them \
                 only the sound is still to be read. Until DMM reads them, nothing in the library \
                 is replaced or deleted for their points. DMM can then find copies of a kind you \
                 rule out among them, and replaces those when it finds a release you allow.",
            ),
        ] {
            let p = Preview {
                by_name_only,
                for_the_sound,
                for_atmos,
                can_be_ruled_out: 8,
                can_be_replaced: 8,
                ..Preview::default()
            };
            assert_eq!(counts_said(&p, true), [says]);
            let engine_off = says.replace(
                ", and replaces those when it finds a release you allow",
                "",
            );
            assert_eq!(counts_said(&p, false), [engine_off]);
        }
        // What DMM does with those that turn out ruled out, with the upgrade engine on and off.
        for (found, give_way, titles_given, can_be_replaced, on, off) in [
            (
                8,
                8,
                9,
                0,
                "copies of a kind you rule out among them, and plays their titles from other \
                 copies the library has.",
                "copies of a kind you rule out among them, and plays their titles from other \
                 copies the library has.",
            ),
            (
                8,
                2,
                3,
                5,
                "copies of a kind you rule out among them, replaces up to 5 of those when it finds \
                 a release you allow, and plays up to 3 of their titles from other copies the \
                 library has.",
                "copies of a kind you rule out among them, and plays up to 3 of their titles from \
                 other copies the library has.",
            ),
            (
                2,
                2,
                1,
                0,
                "copies of a kind you rule out among them, and plays their title from another copy \
                 the library has.",
                "copies of a kind you rule out among them, and plays their title from another copy \
                 the library has.",
            ),
            (
                1,
                1,
                2,
                0,
                "a copy of a kind you rule out among them, and plays its titles from other copies \
                 the library has.",
                "a copy of a kind you rule out among them, and plays its titles from other copies \
                 the library has.",
            ),
            (
                1,
                0,
                0,
                0,
                "a copy of a kind you rule out among them, and leaves it as it is.",
                "a copy of a kind you rule out among them.",
            ),
            (
                8,
                0,
                0,
                0,
                "copies of a kind you rule out among them, and leaves those as they are.",
                "copies of a kind you rule out among them.",
            ),
        ] {
            let p = Preview {
                by_name_only: 9,
                can_be_ruled_out: found,
                give_way,
                titles_given,
                ..Preview::default()
            };
            for (engine_on, says) in [(true, on), (false, off)] {
                let p = Preview {
                    can_be_replaced: if engine_on { can_be_replaced } else { 0 },
                    ..p
                };
                let said = counts_said(&p, engine_on).remove(0);
                let says = format!(" DMM can then find {says}");
                assert!(said.ends_with(&says), "{said}");
            }
        }
        for (replaceable, one_goes, ending) in [
            (
                12,
                false,
                "DMM replaces 12 of them when it finds a release you allow.",
            ),
            (
                12,
                true,
                "DMM replaces 12 of them when it finds a release you allow.",
            ),
            (0, false, "DMM leaves them as they are."),
            (0, true, "of a kind you rule out."),
        ] {
            let p = Preview {
                ruled_out: 30,
                replaceable,
                one_goes,
                ..Preview::default()
            };
            let lines = counts_said(&p, true);
            assert!(lines[0].ends_with(ending), "{lines:?}");
            let engine_off = Preview {
                replaceable: 0,
                ..p
            };
            assert_eq!(
                counts_said(&engine_off, false),
                ["30 copies are of a kind you rule out."]
            );
        }
        for (lose, gain, says) in [
            (2, 0, "2 copies lose points."),
            (0, 2, "2 copies gain points."),
            (1, 2, "1 copy loses points and 2 gain."),
        ] {
            let p = Preview {
                lose,
                gain,
                ..Preview::default()
            };
            assert_eq!(counts_said(&p, true), [says]);
        }
        assert!(counts_said(&Preview::default(), true).is_empty());
    }

    #[tokio::test]
    async fn with_the_engine_or_dedup_off_nothing_is_promised() {
        let mut stored = record();
        stored.upgrades.upgrade_interval_secs = 0;
        stored.upgrades.dedup_remove_duplicates = false;
        let f = fixture_with(&stored).await;
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, HEVC).await;
        serve(&f, 1, COPY).await;
        let screen = send(&f, &form(&f, &[("never_h264", "on")]).await).await.1;
        assert_eq!(
            said(&screen),
            [
                "1 copy is of a kind you rule out.",
                "1 title will be played from another copy the library has.",
            ]
        );
        assert!(screen.contains("The upgrade engine is off, so no copy is replaced."));
        assert!(screen.contains("Nothing in the library changes for a day"));
        for promise in ["DMM replaces", "at most 20", "duplicate"] {
            assert!(!readable(&screen).contains(promise), "{promise}: {screen}");
        }
    }

    #[tokio::test]
    async fn a_table_that_cannot_be_read_still_lets_it_save() {
        let f = fixture().await;
        put_film(&f, 1, COPY).await;
        let sent = form(&f, &[("points_bluray", "50")]).await;
        f.store.make_json_table_unreadable("file_languages");
        let (resp, logs) =
            crate::test_log::capture_async(tracing::Level::WARN, f.post(ACTION, &sent)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let screen = body_text(resp).await;
        assert!(screen.contains("<h1>Change the points?</h1>"));
        assert!(screen.contains("DMM could not count the copies this changes."));
        assert!(!screen.contains("<li>"), "no count is given: {screen}");
        assert!(screen.contains("Nothing in the library changes for a day"));
        assert!(logs.contains("could not be counted"), "{logs}");
        assert_page_wording(&screen);
        assert_eq!(send(&f, &sent_by(&screen, ACTION)).await.1, SAVED);
        assert_eq!(f.stored().await.points.unwrap().bluray.points, 50);
    }

    #[tokio::test]
    async fn the_old_switches_are_gone() {
        let points = Points::seeded(false, true, MaxResolution::P1080);
        let f = fixture_with(&record().with_points(points.clone())).await;
        // The service runs on what is stored, as it does after a start.
        f.app.config.set(f.stored().await.to_config(&f.app.env));
        let (_, page) = f.get("/ui/settings").await;
        for gone in [
            "prefer_hevc",
            "prefer_hdr",
            "Prefer HEVC",
            "Prefer HDR",
            "max_resolution",
            "ighest resolution",
        ] {
            assert!(!page.contains(gone), "{gone}");
        }
        // A form left open from before cannot turn them either.
        let old = "max_resolution=720p&audio_language=fra&subtitle_language=none&prefer_hevc=on";
        let resp = f.post_as_drawn("/ui/settings/quality", old).await;
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        let stored = f.stored().await;
        assert_eq!(stored.points, Some(points));
        assert_eq!(stored.quality.audio_language, "fra");
        assert_eq!(stored.quality.max_resolution, "1080p");
        assert!(!stored.quality.prefer_hevc && stored.quality.prefer_hdr);
        assert_eq!(f.store.points_changed_at().await.unwrap(), None);
        // A save of the points leaves a quality form drawn before it good.
        let (_, page) = f.get("/ui/settings").await;
        let quality = sent_by(&page, "/ui/settings/quality");
        assert_eq!(
            send(&f, &form(&f, &[("points_hevc", "35")]).await).await.1,
            SAVED
        );
        let resp = f
            .post(
                "/ui/settings/quality",
                &edited(&quality, &[("subtitle_language", "en")]),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        assert_eq!(f.stored().await.points.unwrap().hevc.points, 35);
    }
}
