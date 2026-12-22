//! The Settings page's points: the four tables of the kinds, their save, and the screen that says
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
use crate::points::{
    kind_words, revalued, AKind, Codec, Picture, Points, Rank, Resolution, Source, KIND_FIELDS,
};
use crate::rd_client::{Torrent, TorrentInfo};
use crate::scraper::MediaKind;
use crate::selection::{plan_slots, served_quality, DecidedTables, RepointRules};
use crate::settings::{points_from_form, QualitySettings, Settings, UpgradeSettings};
use crate::store::{movie_slot, OwnedStatus, SelectionEntry};
use crate::tasks::{episode_copy_files, needed_torrents, plan_dedup, serving_torrents};
use crate::torrents::{FileRecord, TorrentRecord};
use crate::ui::html::{layout, Nav};
use crate::ui::http::{page, redirect, Form};
use crate::ui::Ctx;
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
    "DMM adds up the points of a release's resolution, source, codec and \
     picture, and takes the one with the most. A copy in the library is replaced when a release \
     that is ready scores enough more. The highest resolution, the languages and what an admin \
     chose for a title come first.";
/// Above the tables, for the ticks (rule 34).
const NEVER_HINT: &str = "Never: Never fetch this kind. A title that has no other release keeps \
     the copy it has, or stays without one until another release appears.";
/// Beside AV1 (rule 34).
const AV1_HINT: &str = "Many players cannot play it.";
/// Beside the two kinds of Dolby Vision.
const DOLBY_VISION_HINT: &str = "With an HDR10 picture, a player without Dolby Vision shows that \
     picture instead. Without one, the colours come out wrong on such a player.";

/// The heading of the screen that asks, and its title.
const ASKS: &str = "Change the points?";
/// In place of the counts when a table could not be read.
const NOT_COUNTED: &str = "DMM could not count the copies this changes.";
/// Under the counts: what one copy and one title are in them.
const COUNTED_AS: &str =
    "Each file of a film or an episode counts as a copy here, and each film or \
     episode as a title.";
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

/// The four tables of the kinds, a row for each with its number and its tick, under the sentence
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
    ];
    // Both go through the kinds in the order of the page.
    let mut fields = KIND_FIELDS.iter();
    html! {
        p.hint id="never-hint" { (NEVER_HINT) }
        @for (heading, kinds) in rows {
            @let id = format!("points-{}", heading.to_lowercase());
            table.list.points aria-labelledby=(id) aria-describedby="never-hint" {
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

const AV1_HINT_ID: &str = "av1-hint";
const DOLBY_VISION_HINT_ID: &str = "dolby-vision-hint";

/// The id of the sentence that is said of `kind`.
fn hint_id(kind: AKind) -> Option<&'static str> {
    match kind {
        AKind::Codec(Codec::Av1) => Some(AV1_HINT_ID),
        AKind::Picture(Picture::DolbyVisionWithHdr10 | Picture::DolbyVisionOnly) => {
            Some(DOLBY_VISION_HINT_ID)
        }
        _ => None,
    }
}

/// The sentence that stands under the row of `kind`, with its id. Dolby Vision's is said of both
/// its rows and stands under the second.
fn hint_after(kind: AKind) -> Option<(&'static str, &'static str)> {
    match kind {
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
    /// The copies that lose points.
    lose: usize,
    /// The copies that gain points.
    gain: usize,
    /// The titles that will be played from another copy than under the old points.
    served_from_another: usize,
    /// The torrents dedup removes under the new points and not under the old ones; 0 while it
    /// removes none.
    duplicates: usize,
    /// The copies whose file waits to be read for its picture (rule 19). The first three count each
    /// by its names. It moves no title and makes no duplicate until it is read, so the next two
    /// leave it out.
    by_name_only: usize,
}

impl Preview {
    /// Whether the change does something to the library that the admin is asked about.
    fn asks(&self) -> bool {
        self.changes_a_copy() || self.served_from_another + self.duplicates > 0
    }

    /// Whether it changes what a copy is worth, by which the upgrade engine replaces copies.
    fn changes_a_copy(&self) -> bool {
        self.ruled_out + self.lose + self.gain > 0
    }
}

/// What the scan's passes would do to the library as it is.
struct Planned {
    /// Each slot the repoint writes, with the hash and the file it would name.
    slots: BTreeSet<(String, String, String)>,
    /// The hashes of the torrents dedup removes.
    remove: BTreeSet<String>,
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
    kept: HashSet<TitleKey>,
    tables: DecidedTables,
    allow_resolution_downgrade: bool,
    remove_duplicates: bool,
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
        let hidden = app.repair_manager.hidden_torrent_ids().await;
        let infos: Vec<TorrentInfo> = store.try_all_infos().await?.into_values().collect();
        let infos = crate::selection::servable_torrents(&infos, &hidden, &corrections.unreadable)
            .into_iter()
            .cloned()
            .collect();
        let (listed, leaving) = crate::keeping::listed_and_leaving(&lists);
        let delay = config.watchlist.removal_delay_secs;
        let library = Library {
            selection: store.try_all_selection().await?,
            infos,
            kept: crate::keeping::kept_titles(&records, &listed, &leaving, after_the_hold(), delay),
            corrections,
            tables: DecidedTables::default(),
            allow_resolution_downgrade: false,
            remove_duplicates: false,
        };
        let library = library.judged_under(app, &records, config).await?;
        Ok((records, library))
    }

    /// The same library as `config` judges it. The points of `config` play no part.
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
        Ok(Library {
            tables,
            allow_resolution_downgrade: config.allow_resolution_downgrade,
            remove_duplicates: config.dedup_remove_duplicates,
            ..self
        })
    }

    /// What the scan plans under `prefs`.
    fn plan(&self, records: &[(String, TorrentRecord)], prefs: &QualityPrefs) -> Planned {
        let present: Vec<&TorrentInfo> = self.infos.iter().collect();
        let rules = RepointRules {
            max_resolution: prefs.max_resolution.height(),
            allow_resolution_downgrade: self.allow_resolution_downgrade,
        };
        let (made, moved) = plan_slots(
            records,
            &self.selection,
            &present,
            rules,
            prefs,
            &self.tables,
        );
        let slots = (made.into_iter().map(|c| (c.slot, c.to)))
            .chain(moved.into_iter().map(|r| (r.slot, r.to)))
            .map(|(slot, to)| (slot, to.hash, to.file_path))
            .collect();
        if !self.remove_duplicates {
            return Planned {
                slots,
                remove: BTreeSet::new(),
            };
        }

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
        let decided = self.tables.decided();
        let planned = plan_dedup(
            records,
            &self.kept,
            &self.selection,
            &serving,
            prefs,
            &self.corrections,
            decided,
        );
        let mut remove: HashSet<String> = planned.remove.into_iter().collect();
        let needed = needed_torrents(records, &self.kept, &remove, &serving, prefs, decided);
        remove.retain(|hash| !needed.contains(hash));
        Planned {
            slots,
            remove: remove.into_iter().collect(),
        }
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
        for title in going.flat_map(|(_, rec)| &rec.titles) {
            let slot = movie_slot(title.tmdb_id);
            if title.kind != MediaKind::Movie || slots.contains_key(slot.as_str()) {
                continue;
            }
            let shown =
                crate::selection::film_shown_without_a_slot(records, &present, title.tmdb_id);
            if shown.is_some_and(|hash| hashes.contains(&hash)) {
                played.insert(slot);
            }
        }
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
    /// The slots of the titles that will be played from another copy.
    slots: BTreeSet<String>,
    /// The hashes of the duplicates.
    duplicates: BTreeSet<String>,
}

/// Rule 29: what a change from the points of `old` to those of `new` does to `records`. The two
/// differ in their points alone.
fn affected(
    records: &[(String, TorrentRecord)],
    library: &Library,
    old: &QualityPrefs,
    new: &QualityPrefs,
) -> Affected {
    let mut counts = Preview::default();
    let settled =
        (records.iter()).filter(|(_, rec)| rec.counts() && rec.status == OwnedStatus::Verified);
    for (hash, rec) in settled {
        let judged = library.tables.judged.as_judged(hash, rec);
        for file in copies_in(&judged) {
            let quality = served_quality(file.quality.as_ref(), &file.path);
            let change = revalued(quality.as_ref(), &old.points, &new.points);
            counts.ruled_out += usize::from(change.ruled_out);
            counts.lose += usize::from(change.points == Ordering::Less);
            counts.gain += usize::from(change.points == Ordering::Greater);
            counts.by_name_only += usize::from(Rank::due(quality.as_ref()));
        }
    }

    let (before, after) = (library.plan(records, old), library.plan(records, new));
    let duplicates = after.remove.difference(&before.remove).cloned().collect();
    let mut slots = library.played_from(records, &duplicates);
    let moves = after.slots.difference(&before.slots);
    slots.extend(moves.map(|(slot, ..)| slot.clone()));
    counts.served_from_another = slots.len();
    counts.duplicates = duplicates.len();
    Affected {
        counts,
        slots,
        duplicates,
    }
}

/// The files of `rec` that a film or an episode is played from, each once.
fn copies_in(rec: &TorrentRecord) -> Vec<&FileRecord> {
    let mut files: BTreeMap<&str, &FileRecord> = BTreeMap::new();
    for title in &rec.titles {
        match title.kind {
            MediaKind::Movie => {
                files.extend(rec.film_copy(title.tmdb_id).map(|f| (f.path.as_str(), f)));
            }
            MediaKind::Series => {
                let of_it = episode_copy_files(rec, title.tmdb_id).into_values();
                files.extend(of_it.map(|f| (f.path.as_str(), f)));
            }
        }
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
/// when it changes a copy, or, when a screen counted under `shown` was confirmed, when the settings
/// stored since reach a copy that they did not reach then.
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
            None => now.counts.asks(),
            Some((library, then_config)) => {
                let then = of(library, then_config);
                let engine_turned_on = config.upgrade.enabled() && !then_config.upgrade.enabled();
                !now.slots.is_subset(&then.slots)
                    || !now.duplicates.is_subset(&then.duplicates)
                    || (engine_turned_on && now.counts.changes_a_copy())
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
        if engine_on {
            let which = of(n, "it", "each");
            line += &format!(" DMM replaces {which} when it finds a release you allow.");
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
    match p.by_name_only {
        0 => {}
        1 => said.push(
            "1 file has not been read yet, so it is counted by its name. Nothing in the library \
             is replaced or deleted for its points until DMM has read it, so these counts can \
             change then."
                .to_string(),
        ),
        n => said.push(format!(
            "{n} files have not been read yet, so they are counted by their names. Nothing in the \
             library is replaced or deleted for their points until DMM has read them, so these \
             counts can change then."
        )),
    }
    said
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
                            p.hint { (COUNTED_AS) }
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
        let quality = page.find(">Quality</h2>").unwrap();
        let at = page.find(">Points</h2>").expect("the group");
        assert!(quality < at && at < page.find(">Library</h2>").unwrap());
        let group = &page[at..page.find(">Library</h2>").unwrap()];
        for sentence in [
            "DMM adds up the points of a release's resolution, source, codec and picture, and takes \
             the one with the most. A copy in the library is replaced when a release that is ready \
             scores enough more. The highest resolution, the languages and what an admin chose for \
             a title come first.",
            "Never fetch this kind.",
            "A title that has no other release keeps the copy it has, or stays without one until \
             another release appears.",
            "Many players cannot play it.",
            "With an HDR10 picture, a player without Dolby Vision shows that picture instead. \
             Without one, the colours come out wrong on such a player.",
        ] {
            assert_eq!(group.matches(sentence).count(), 1, "{sentence}");
        }
        for heading in ["Resolution", "Source", "Codec", "Picture"] {
            assert!(group.contains(&format!(">{heading}</th>")), "{heading}");
        }
        assert_eq!(group.matches("<table").count(), 4);

        let kinds = (Resolution::ALL.map(AKind::Resolution).into_iter())
            .chain(Source::ALL.map(AKind::Source))
            .chain(Codec::ALL.map(AKind::Codec))
            .chain(Picture::ALL.map(AKind::Picture));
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
        // AV1's sentence and Dolby Vision's describe their own fields.
        assert!(control(group, "points_av1").contains("av1-hint"));
        for name in ["dolby_vision_with_hdr10", "dolby_vision_only"] {
            assert!(control(group, &format!("points_{name}")).contains("dolby-vision-hint"));
            assert!(control(group, &format!("never_{name}")).contains("dolby-vision-hint"));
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
                "1 title will be played from another copy the library has.",
                "1 duplicate will be deleted.",
            ]
        );
        for sentence in [
            "Each file of a film or an episode counts as a copy here, and each film or episode as a \
             title.",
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
                s.quality.max_resolution = "2160p".into();
                Ok::<(), ()>(())
            })
            .await
            .unwrap();
        assert_eq!(send(&f, &sent_by(&screen, ACTION)).await.1, SAVED);
        assert_eq!(f.stored().await.quality.max_resolution, "2160p");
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

        assert_eq!(preview_of(&f, |_| {}).await, Preview::default());
        assert_eq!(
            preview_of(&f, |p| p.step = 1).await,
            Preview::default(),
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
                lose: 1,
                gain: 3,
                served_from_another: 2,
                duplicates: 2,
                by_name_only: 0,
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
            crate::selection::RepointRules {
                max_resolution: 1080,
                allow_resolution_downgrade: false,
            },
            &prefs,
        )
        .await;
        assert_eq!(moved, counted.served_from_another);
    }

    /// A copy the change does not reach is not counted, whatever it was before: one that was ruled
    /// out already, and a duplicate dedup removes under the old points too.
    #[tokio::test]
    async fn only_what_the_change_does_is_counted() {
        let mut never_h264 = Points::default();
        never_h264.h264.never = true;
        let f = fixture_with(&record().with_points(never_h264)).await;
        put_film(&f, 1, COPY).await;
        put_film(&f, 1, HEVC).await;
        serve(&f, 1, COPY).await;
        let counted = preview_of(&f, |p| p.bluray.never = true).await;
        assert_eq!(counted, Preview::default());
        // Allowed again, the BluRay copy keeps its slot and the other becomes the duplicate.
        let counted = preview_of(&f, |p| p.h264.never = false).await;
        let want = Preview {
            duplicates: 1,
            ..Preview::default()
        };
        assert_eq!(counted, want);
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
            by_name_only: 1,
            ..Preview::default()
        };
        assert_eq!(raised, by_name);
        let never = preview_of(&f, |p| p.hevc.never = true).await;
        assert_eq!(
            never,
            Preview {
                ruled_out: 1,
                by_name_only: 1,
                ..Preview::default()
            }
        );
        let screen = send(&f, &form(&f, &[("points_hevc", "100")]).await).await.1;
        assert_eq!(
            said(&screen),
            [
                "1 copy gains points.",
                "1 file has not been read yet, so it is counted by its name. Nothing in the \
                 library is replaced or deleted for its points until DMM has read it, so these \
                 counts can change then.",
            ]
        );
        // An unread file alone asks nothing.
        assert_eq!(
            send(&f, &form(&f, &[("points_hdtv", "9")]).await).await.1,
            SAVED
        );
    }

    #[test]
    fn one_copy_and_one_title_read_as_one() {
        let one = Preview {
            ruled_out: 1,
            lose: 1,
            gain: 1,
            served_from_another: 1,
            duplicates: 1,
            by_name_only: 1,
        };
        assert_eq!(
            counts_said(&one, true),
            [
                "1 copy is of a kind you rule out. DMM replaces it when it finds a release you \
                 allow.",
                "1 copy loses points and 1 gains.",
                "1 title will be played from another copy the library has.",
                "1 duplicate will be deleted.",
                "1 file has not been read yet, so it is counted by its name. Nothing in the \
                 library is replaced or deleted for its points until DMM has read it, so these \
                 counts can change then.",
            ]
        );
        let several = Preview {
            ruled_out: 3,
            lose: 41,
            gain: 12,
            served_from_another: 5,
            duplicates: 4,
            by_name_only: 210,
        };
        assert_eq!(
            counts_said(&several, true),
            [
                "3 copies are of a kind you rule out. DMM replaces each when it finds a release \
                 you allow.",
                "41 copies lose points and 12 gain.",
                "5 titles will be played from another copy the library has.",
                "4 duplicates will be deleted.",
                "210 files have not been read yet, so they are counted by their names. Nothing in \
                 the library is replaced or deleted for their points until DMM has read them, so \
                 these counts can change then.",
            ]
        );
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
        let points = Points::seeded(false, true);
        let f = fixture_with(&record().with_points(points.clone())).await;
        // The service runs on what is stored, as it does after a start.
        f.app.config.set(f.stored().await.to_config(&f.app.env));
        let (_, page) = f.get("/ui/settings").await;
        for gone in ["prefer_hevc", "prefer_hdr", "Prefer HEVC", "Prefer HDR"] {
            assert!(!page.contains(gone), "{gone}");
        }
        // A form left open from before cannot turn them either.
        let old =
            "max_resolution=720p&audio_language=original&subtitle_language=none&prefer_hevc=on";
        let resp = f.post_as_drawn("/ui/settings/quality", old).await;
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        let stored = f.stored().await;
        assert_eq!(stored.points, Some(points));
        assert_eq!(stored.quality.max_resolution, "720p");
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
                &edited(&quality, &[("max_resolution", "1080p")]),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=quality");
        assert_eq!(f.stored().await.points.unwrap().hevc.points, 35);
    }
}
