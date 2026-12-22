//! The release list of a title (rules 1 to 9 of the releases design): one search for a film or for
//! one episode of a show, every release it found, best first, and the marks a title's page shows on
//! each. The list is never stored; the page searches again when it is asked for again (rule 9).

use crate::config::QualityPrefs;
use crate::corrections::Away;
use crate::error::AppError;
use crate::languages::{KindsFrom, Readings};
use crate::numbering::Numbering;
use crate::points::AKind;
use crate::release::{self, HardFilter, Holds, RawCandidate, ReleaseInfo};
use crate::scraper::Scraper;
use crate::store::AcquireRequest;
use crate::turned_away::{Reason, TurnedAway};
use std::collections::{HashMap, HashSet};

/// One release the search found.
#[derive(Debug, Clone)]
pub(crate) struct Line {
    pub info: ReleaseInfo,
    pub holds: Holds,
    /// The TMDB season it holds only part of, as its name gives it (`release::part_of`); `holds`
    /// is then `Unknown`.
    pub part_of: Option<u32>,
    /// The hard filter that dropped it (`release::hard_filter`), `None` for one that is ranked.
    pub filter: Option<HardFilter>,
    /// The points of its four kinds (`Points::parts`), whether it was dropped or not.
    pub parts: [(Option<AKind>, i64); 4],
    /// The first of its kinds that is "Never" (`Points::ruled_out`), whatever dropped it.
    pub ruled_out: Option<AKind>,
    /// Whether its codec and picture come from its file, which DMM may have read before
    /// (`languages::as_read`).
    pub kinds_from: KindsFrom,
    /// Whether its name gives only sound in other languages than the title's
    /// (`release::wrong_audio_language`), which puts it after every other as ready.
    pub another_language: bool,
    /// Whether its file is too small to be one (`release::is_too_small`), which does so too.
    pub too_small: bool,
    /// Whether the search result shows a release of several films
    /// (`release::search_result_shows_a_set`).
    pub shows_a_set: bool,
    /// Whether only what an admin set drops it, the resolution cap or a ruled-out kind
    /// (`release::dropped_by_settings_alone`).
    pub settings_alone: bool,
}

/// The most releases a pick may name as passed over (decision 14 of the releases plan): a search
/// gives far fewer.
pub(crate) const MOST_PASSED_OVER: usize = 200;

/// What one search found.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReleaseList {
    /// The releases `release::rank` keeps, in its order.
    pub ranked: Vec<Line>,
    /// The releases a hard filter dropped, in the order the search gave them.
    pub filtered: Vec<Line>,
}

/// A mark on a line (rule 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mark {
    /// The library holds this release for what was searched.
    InTheLibrary,
    /// The release DMM would fetch now ([`dmms_choice`]).
    DmmsChoice,
    /// A pick names it: a live mark on a slot, or a pick request still open.
    Picked,
    /// An admin turned it away for what was searched, at `at`. A row that does not decode gives
    /// `Reason::TurnedAway` and no time.
    NeverFetched { reason: Reason, at: Option<u64> },
    /// It failed one of DMM's checks for this title: the blacklist's reason and time.
    FailedCheck { reason: String, at: u64 },
    /// A correction moved one of its files away from what was searched.
    CorrectedAway,
}

/// How a line can be picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    /// As any release the list ranks.
    Plain,
    /// Above the resolution cap, whatever its kinds: the copy is a stopgap the upgrade engine
    /// replaces once a release within the cap turns up (rules 17 and 20 of the numbering design).
    OverTheCap,
    /// Of this kind, which an admin ruled out: the upgrade engine replaces the copy once a release
    /// of no such kind turns up (rules 12 and 32 of the points design). Nothing of it is stored with
    /// the pick, since whether the kind is ruled out is asked when it matters.
    RuledOut(AKind),
}

/// Why a line cannot be picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unpickable {
    Filtered,
    SeveralSeasons,
    CorrectedAway,
    TurnedAway,
}

/// What the marks are read from, each keyed by lowercased hash: the releases the library holds for
/// what was searched, the releases a pick names, the turned-away releases, the title's blacklist
/// (`Store::blacklist_entries_for`) and what corrections moved away from it
/// (`Store::corrected_away_from`).
pub(crate) struct Facts<'a> {
    pub held: &'a HashSet<String>,
    pub picked: &'a HashSet<String>,
    pub turned_away: &'a TurnedAway,
    pub blacklist: &'a HashMap<String, (String, u64)>,
    pub corrected_away: &'a HashMap<String, Away>,
}

/// Search once for what `req` names and list every release found (rules 2 to 4).
///
/// The one search goes through `scraper`, whose limiter every search shares. A hash the search
/// gives twice is listed once, as its first result. `prefs` is resolved against the title's
/// languages, as `acquire` resolves it before it ranks, and a release DMM read before is ranked by
/// its file as `readings` hold it. Nothing is left out for the blacklist, a
/// correction or a turned-away row: [`marks`] shows those. A show request that names no episode
/// is refused with [`AppError::NoEpisode`] and searches nothing: the search would answer for the
/// first episode, and every line would read as a film. `req` names the episode by TMDB's number;
/// `scraper` asks for it by the search's (`scraper::NumberedScraper`), and `numbering`, the show's
/// translation in force, says what each name holds at TMDB.
pub(crate) async fn search(
    scraper: &dyn Scraper,
    prefs: &QualityPrefs,
    req: &AcquireRequest,
    numbering: Option<&Numbering>,
    readings: &Readings,
) -> Result<ReleaseList, AppError> {
    if crate::acquire::requests_no_episode(req) {
        return Err(AppError::NoEpisode);
    }
    let candidates = scraper
        .find(&req.imdb_id, req.kind, req.season, req.episode)
        .await?;
    let prefs = prefs.with_resolved_audio(
        req.original_language.as_deref(),
        req.spoken_languages.as_deref().unwrap_or_default(),
    );
    let searched = searched(req);
    let mut seen = HashSet::new();
    let mut scored: HashMap<String, Line> = HashMap::new();
    let mut infos = Vec::new();
    let mut filtered = Vec::new();
    for c in &candidates {
        let hash = c.info_hash.to_ascii_lowercase();
        if !seen.insert(hash.clone()) {
            continue;
        }
        let line = line(c, &prefs, searched, numbering, readings);
        if line.filter.is_none() {
            infos.push(line.info.clone());
            scored.insert(hash, line);
        } else {
            filtered.push(line);
        }
    }
    let ranked = release::rank(infos, &prefs)
        .into_iter()
        .filter_map(|r| scored.remove(&r.info_hash.to_ascii_lowercase()))
        .collect();
    Ok(ReleaseList { ranked, filtered })
}

/// The episode `req` searched, or `None` for a film.
fn searched(req: &AcquireRequest) -> Option<(u32, u32)> {
    req.season.zip(req.episode)
}

/// The episodes `req` asks for, as the blacklist's and the corrections' readers take them: the one
/// searched, or none for a film.
fn wanted(req: &AcquireRequest) -> Vec<(u32, u32)> {
    searched(req).into_iter().collect()
}

/// Whether a correction moved the release `hash` away from what `req` searched.
fn corrected_away(facts: &Facts<'_>, hash: &str, wanted: &[(u32, u32)]) -> bool {
    facts
        .corrected_away
        .get(hash)
        .is_some_and(|away| away.refuses(wanted))
}

/// The reason and time of the row that turns the release `hash` away for what `req` searched, the
/// newest when several do; `None` when none does. A row that does not decode turns its release away
/// for everything with no reason or time to show, and gives `Reason::TurnedAway` and no time.
fn turned_away_for(
    facts: &Facts<'_>,
    hash: &str,
    req: &AcquireRequest,
    wanted: &[(u32, u32)],
) -> Option<(Reason, Option<u64>)> {
    use crate::turned_away::Scope;
    if !facts
        .turned_away
        .refuses(hash, req.kind, req.tmdb_id, wanted)
    {
        return None;
    }
    let applies = |scope: &Scope| match *scope {
        Scope::Everything => true,
        Scope::Episode {
            show,
            season,
            episode,
        } => {
            req.kind == crate::scraper::MediaKind::Series
                && show == req.tmdb_id
                && wanted.contains(&(season, episode))
        }
    };
    Some(
        facts
            .turned_away
            .of(hash)
            .iter()
            .filter(|row| applies(&row.scope))
            .max_by_key(|row| row.at)
            .map_or((Reason::TurnedAway, None), |row| (row.reason, Some(row.at))),
    )
}

/// The marks of `line` on the list of `req`, in [`Mark`]'s order; `dmms_choice` says whether it is
/// [`dmms_choice`]'s.
pub(crate) fn marks(
    line: &Line,
    req: &AcquireRequest,
    facts: &Facts<'_>,
    dmms_choice: bool,
) -> Vec<Mark> {
    let hash = line.info.info_hash.to_ascii_lowercase();
    let wanted = wanted(req);
    let mut marks = Vec::new();
    if facts.held.contains(&hash) {
        marks.push(Mark::InTheLibrary);
    }
    if dmms_choice {
        marks.push(Mark::DmmsChoice);
    }
    if facts.picked.contains(&hash) {
        marks.push(Mark::Picked);
    }
    if let Some((reason, at)) = turned_away_for(facts, &hash, req, &wanted) {
        marks.push(Mark::NeverFetched { reason, at });
    }
    if let Some((reason, at)) = facts.blacklist.get(&hash) {
        marks.push(Mark::FailedCheck {
            reason: reason.clone(),
            at: *at,
        });
    }
    if corrected_away(facts, &hash, &wanted) {
        marks.push(Mark::CorrectedAway);
    }
    marks
}

/// The index in `list.ranked` of the release DMM would fetch now (decision 9): the first that is not
/// blacklisted for the title, corrected away from it, turned away for it or of several seasons,
/// and, for a film, not one the search shows as a set while a release of the film alone is left.
/// This is `acquire`'s order without the steps it can only take once a release is added.
pub(crate) fn dmms_choice(
    list: &ReleaseList,
    req: &AcquireRequest,
    facts: &Facts<'_>,
) -> Option<usize> {
    let wanted = wanted(req);
    let eligible: Vec<usize> = list
        .ranked
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            let hash = line.info.info_hash.to_ascii_lowercase();
            !facts.blacklist.contains_key(&hash)
                && !corrected_away(facts, &hash, &wanted)
                && !facts
                    .turned_away
                    .refuses(&hash, req.kind, req.tmdb_id, &wanted)
                && !matches!(line.holds, Holds::Seasons(..))
        })
        .map(|(i, _)| i)
        .collect();
    let film = req.kind == crate::scraper::MediaKind::Movie;
    eligible
        .iter()
        .copied()
        .find(|&i| !(film && list.ranked[i].shows_a_set))
        .or_else(|| eligible.first().copied())
}

/// Whether `line`, with its `marks`, can be picked, and how: not when a hard filter other than the
/// resolution cap and a ruled-out kind dropped it, it holds several seasons, a correction moved it
/// away, or it is turned away. A line above the cap is picked [`Pick::OverTheCap`] (rule 17 of the
/// numbering design), and one of a ruled-out kind [`Pick::RuledOut`] (rule 32 of the points design).
/// A release that failed one of DMM's checks can be (rule 8).
pub(crate) fn pickable(line: &Line, marks: &[Mark]) -> Result<Pick, Unpickable> {
    let pick = match line.filter {
        None => Pick::Plain,
        Some(HardFilter::AboveMaxResolution(_)) if line.settings_alone => Pick::OverTheCap,
        Some(HardFilter::RuledOut(kind)) if line.settings_alone => Pick::RuledOut(kind),
        Some(_) => return Err(Unpickable::Filtered),
    };
    if matches!(line.holds, Holds::Seasons(..)) {
        return Err(Unpickable::SeveralSeasons);
    }
    if marks.contains(&Mark::CorrectedAway) {
        return Err(Unpickable::CorrectedAway);
    }
    if marks
        .iter()
        .any(|mark| matches!(mark, Mark::NeverFetched { .. }))
    {
        return Err(Unpickable::TurnedAway);
    }
    Ok(pick)
}

/// The releases a pick of `hash` passes over (rule 10), lowercased, best first: the hashes ranked
/// above it in `list`, or, for a release `list.ranked` does not hold (one picked anyway), every
/// hash it ranks (rule 20 of the numbering design), cut to the [`MOST_PASSED_OVER`] the pick form
/// takes.
pub(crate) fn passed_over(list: &ReleaseList, hash: &str) -> Vec<String> {
    let at = list
        .ranked
        .iter()
        .position(|line| line.info.info_hash.eq_ignore_ascii_case(hash))
        .unwrap_or(list.ranked.len());
    list.ranked[..at]
        .iter()
        .take(MOST_PASSED_OVER)
        .map(|line| line.info.info_hash.to_ascii_lowercase())
        .collect()
}

/// The line of the search result `c`, judged under `prefs` and by its file where `readings` hold
/// it, for the episode `searched` (none for a film) of a show translated by `numbering`.
fn line(
    c: &RawCandidate,
    prefs: &QualityPrefs,
    searched: Option<(u32, u32)>,
    numbering: Option<&Numbering>,
    readings: &Readings,
) -> Line {
    let mut info = release::parse(c);
    let kinds_from = crate::languages::as_read(&mut info, readings);
    let kinds = info.kinds();
    Line {
        holds: release::holds_of(c, searched, numbering),
        part_of: release::part_of(c, searched, numbering),
        filter: release::hard_filter(&info, prefs),
        parts: prefs.points.parts(&kinds),
        ruled_out: prefs.points.ruled_out(&kinds),
        kinds_from,
        another_language: release::wrong_audio_language(&info, prefs),
        too_small: release::is_too_small(&info),
        shows_a_set: release::search_result_shows_a_set(c),
        settings_alone: release::dropped_by_settings_alone(&info, prefs),
        info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AudioReq, MaxResolution, SubReq};
    use crate::release::Source;
    use crate::scraper::{MediaKind, MockScraper};
    use crate::turned_away::fixtures::{episode, read, row};
    use crate::turned_away::Scope;
    use crate::vfs::{MediaMetadata, MediaType};

    fn prefs() -> QualityPrefs {
        QualityPrefs {
            max_resolution: MaxResolution::P1080,
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            points: Default::default(),
        }
    }

    fn request(kind: MediaKind, episode: Option<(u32, u32)>) -> AcquireRequest {
        let media_type = match kind {
            MediaKind::Movie => MediaType::Movie,
            MediaKind::Series => MediaType::Show,
        };
        AcquireRequest {
            imdb_id: "tt0000009".into(),
            tmdb_id: 9,
            kind,
            season: episode.map(|(s, _)| s),
            episode: episode.map(|(_, e)| e),
            original_language: Some("en".into()),
            spoken_languages: None,
            metadata: MediaMetadata {
                title: "Title".into(),
                year: Some("2021".into()),
                media_type,
                external_id: Some("tmdb:9".into()),
            },
        }
    }

    fn film() -> AcquireRequest {
        request(MediaKind::Movie, None)
    }

    fn cand(hash: &str, desc: &str) -> RawCandidate {
        RawCandidate {
            name: "Torrentio".into(),
            description: desc.into(),
            info_hash: hash.into(),
            file_idx: None,
            file_name: Some(format!("{hash}.mkv")),
        }
    }

    fn mock(candidates: Vec<RawCandidate>) -> MockScraper {
        MockScraper {
            candidates,
            ..Default::default()
        }
    }

    fn hashes(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.info.info_hash.clone()).collect()
    }

    /// Five results of a film: two a hard filter drops, and one tagged Russian, which the title's
    /// original language (English) puts below the others only once the preferences are resolved.
    fn five() -> Vec<RawCandidate> {
        vec![
            cand("aaaa", "Film.2021.1080p.BluRay.x265\n👤 50 💾 10 GB\nRD+"),
            cand("bbbb", "Film.2021.2160p.BluRay.x265\n👤 50 💾 30 GB\nRD+"),
            cand(
                "cccc",
                "Film.2021.1080p.BluRay.x265.RUS\n👤 80 💾 12 GB\nRD+",
            ),
            cand("dddd", "Film.2021.1080p.HDCAM.x264\n👤 20 💾 2 GB"),
            cand("eeee", "Film.2021.1080p.WEB.x264\n👤 10 💾 5 GB\nRD+"),
        ]
    }

    #[tokio::test]
    async fn the_list_is_ranked_as_rank_ranks_and_the_filtered_come_last() {
        let req = film();
        let list = search(&mock(five()), &prefs(), &req, None, &Readings::new())
            .await
            .unwrap();
        let resolved = prefs().with_resolved_audio(Some("en"), &[]);
        let expected: Vec<String> =
            release::rank(five().iter().map(release::parse).collect(), &resolved)
                .into_iter()
                .map(|r| r.info_hash)
                .collect();
        assert_eq!(expected, vec!["aaaa", "eeee", "cccc"]);
        assert_eq!(hashes(&list.ranked), expected);
        assert!(list.ranked.iter().all(|l| l.filter.is_none()));
        assert_eq!(hashes(&list.filtered), vec!["bbbb", "dddd"]);
        assert_eq!(
            list.filtered[0].filter,
            Some(HardFilter::AboveMaxResolution(2160))
        );
        assert_eq!(list.filtered[1].filter, Some(HardFilter::Cam));
        assert_eq!(list.ranked[0].info.name, "Film.2021.1080p.BluRay.x265");
        assert_eq!(list.ranked[0].holds, Holds::Film);
        assert_eq!(list.ranked[0].info.source, Source::BluRay);
    }

    #[tokio::test]
    async fn a_hash_given_twice_is_listed_once() {
        let results = vec![
            cand("ABCD", "First.1080p.BluRay.x265\n👤 5 💾 4 GB"),
            cand("abcd", "Second.720p.WEB.x264\n👤 9 💾 2 GB"),
        ];
        let list = search(&mock(results), &prefs(), &film(), None, &Readings::new())
            .await
            .unwrap();
        assert_eq!(list.ranked.len() + list.filtered.len(), 1);
        assert_eq!(list.ranked[0].info.name, "First.1080p.BluRay.x265");
    }

    /// The arguments of one `find`: the IMDb id, the kind, the season and the episode.
    type Find = (String, MediaKind, Option<u32>, Option<u32>);

    /// A scraper that answers with `candidates` and records each `find`'s arguments.
    #[derive(Default)]
    struct Recording {
        candidates: Vec<RawCandidate>,
        finds: std::sync::Mutex<Vec<Find>>,
    }

    impl Recording {
        fn finds(&self) -> Vec<Find> {
            self.finds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl Scraper for Recording {
        async fn find(
            &self,
            imdb_id: &str,
            kind: MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, AppError> {
            self.finds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((imdb_id.to_string(), kind, season, episode));
            Ok(self.candidates.clone())
        }
    }

    #[tokio::test]
    async fn the_search_is_one_find() {
        let scraper = Recording {
            candidates: five(),
            ..Default::default()
        };
        let req = request(MediaKind::Series, Some((1, 2)));
        search(&scraper, &prefs(), &req, None, &Readings::new())
            .await
            .unwrap();
        assert_eq!(
            scraper.finds(),
            vec![("tt0000009".to_string(), MediaKind::Series, Some(1), Some(2))]
        );
        let scraper = Recording::default();
        search(&scraper, &prefs(), &film(), None, &Readings::new())
            .await
            .unwrap();
        assert_eq!(
            scraper.finds(),
            vec![("tt0000009".to_string(), MediaKind::Movie, None, None)]
        );
    }

    /// Rule 2: a show's list is searched for one episode. A show request that names none is
    /// refused before any search, since the search would answer for the first episode and every
    /// line would read as a film.
    #[tokio::test]
    async fn a_show_is_searched_one_episode_at_a_time() {
        let scraper = mock(five());
        for (season, episode) in [(None, None), (Some(1), None), (None, Some(2))] {
            let req = AcquireRequest {
                season,
                episode,
                ..request(MediaKind::Series, None)
            };
            let answer = search(&scraper, &prefs(), &req, None, &Readings::new()).await;
            assert!(
                matches!(answer, Err(AppError::NoEpisode)),
                "{season:?} {episode:?}: {answer:?}"
            );
        }
        assert_eq!(scraper.call_count(), 0);
    }

    fn line_of(hash: &str, desc: &str, req: &AcquireRequest) -> Line {
        let searched = req.season.zip(req.episode);
        line(
            &cand(hash, desc),
            &prefs(),
            searched,
            None,
            &Readings::new(),
        )
    }

    /// The search's seasons 3 and 4 are Money Heist's TMDB season 2. A pack of both is that
    /// season, so DMM may choose it and an admin may pick it; a pack of one is part of it.
    #[tokio::test]
    async fn a_translated_show_lists_what_each_release_holds_at_tmdb() {
        let results = vec![
            cand("aaaa", "Show.S03-S04.1080p.BluRay.x265\n👤 5 💾 4 GB"),
            cand("bbbb", "Show.S03.720p.BluRay.x265\n👤 5 💾 4 GB"),
        ];
        let req = request(MediaKind::Series, Some((2, 1)));
        let numbering = crate::numbering::fixtures::money_heist();
        let (prefs, scraper, unread) = (prefs(), mock(results), Readings::new());
        let list = search(&scraper, &prefs, &req, Some(&numbering), &unread)
            .await
            .unwrap();
        let held: Vec<_> = list.ranked.iter().map(|l| (l.holds, l.part_of)).collect();
        assert_eq!(held, [(Holds::Season(2), None), (Holds::Unknown, Some(2))]);
        let nothing = Held::default();
        assert_eq!(dmms_choice(&list, &req, &nothing.facts()), Some(0));
        for line in &list.ranked {
            assert_eq!(pickable(line, &[]), Ok(Pick::Plain));
        }
    }

    #[derive(Default)]
    struct Held {
        held: HashSet<String>,
        picked: HashSet<String>,
        turned_away: TurnedAway,
        blacklist: HashMap<String, (String, u64)>,
        corrected_away: HashMap<String, Away>,
    }

    impl Held {
        fn facts(&self) -> Facts<'_> {
            Facts {
                held: &self.held,
                picked: &self.picked,
                turned_away: &self.turned_away,
                blacklist: &self.blacklist,
                corrected_away: &self.corrected_away,
            }
        }
    }

    const NOW: u64 = 1_000_000;

    fn held() -> Held {
        Held {
            held: HashSet::from(["aaaa".to_string()]),
            picked: HashSet::from(["bbbb".to_string()]),
            turned_away: read(vec![
                row("cccc", Scope::Everything, vec![], 500),
                row("gggg", episode(9, 1, 2), vec![], 600),
            ]),
            blacklist: HashMap::from([(
                "dddd".to_string(),
                ("WrongTitle".to_string(), NOW - 1000),
            )]),
            corrected_away: HashMap::from([
                ("eeee".to_string(), Away::Whole),
                ("ffff".to_string(), Away::Episodes(vec![(1, 2)])),
            ]),
        }
    }

    const PLAIN: &str = "Film.2021.1080p.BluRay.x265\n👤 50 💾 10 GB\nRD+";

    #[test]
    fn the_marks() {
        let held = held();
        let facts = held.facts();
        let film = film();
        let ep12 = request(MediaKind::Series, Some((1, 2)));
        let ep13 = request(MediaKind::Series, Some((1, 3)));
        let marks_of = |hash: &str, req: &AcquireRequest| {
            marks(&line_of(hash, PLAIN, req), req, &facts, false)
        };
        assert_eq!(marks_of("AAAA", &film), vec![Mark::InTheLibrary]);
        assert_eq!(
            marks(&line_of("aaaa", PLAIN, &film), &film, &facts, true),
            vec![Mark::InTheLibrary, Mark::DmmsChoice]
        );
        assert_eq!(marks_of("bbbb", &film), vec![Mark::Picked]);
        assert_eq!(
            marks_of("cccc", &ep13),
            vec![Mark::NeverFetched {
                reason: Reason::PoorSound,
                at: Some(500)
            }]
        );
        assert_eq!(
            marks_of("dddd", &film),
            vec![Mark::FailedCheck {
                reason: "WrongTitle".into(),
                at: NOW - 1000
            }]
        );
        assert_eq!(marks_of("eeee", &film), vec![Mark::CorrectedAway]);
        assert_eq!(marks_of("eeee", &ep13), vec![Mark::CorrectedAway]);
        assert_eq!(marks_of("ffff", &film), vec![]);
        assert_eq!(marks_of("ffff", &ep12), vec![Mark::CorrectedAway]);
        assert_eq!(marks_of("ffff", &ep13), vec![]);
        assert_eq!(
            marks_of("gggg", &ep12),
            vec![Mark::NeverFetched {
                reason: Reason::PoorSound,
                at: Some(600)
            }]
        );
        assert_eq!(marks_of("gggg", &ep13), vec![]);
        assert_eq!(marks_of("gggg", &film), vec![]);
        assert_eq!(marks_of("hhhh", &film), vec![]);
    }

    /// Such a row has no time, so the mark carries none and no page can show a date for it.
    #[test]
    fn a_turned_away_row_that_does_not_decode_marks_its_release_never_fetched() {
        let mut held = held();
        held.turned_away.unreadable.insert("hhhh".into());
        let film = film();
        let marks = marks(&line_of("hhhh", PLAIN, &film), &film, &held.facts(), false);
        assert_eq!(
            marks,
            vec![Mark::NeverFetched {
                reason: Reason::TurnedAway,
                at: None
            }]
        );
        assert_eq!(
            pickable(&line_of("hhhh", PLAIN, &film), &marks),
            Err(Unpickable::TurnedAway)
        );
    }

    fn list_of(lines: Vec<Line>) -> ReleaseList {
        ReleaseList {
            ranked: lines,
            filtered: vec![],
        }
    }

    #[test]
    fn dmms_choice_skips_what_acquire_would_skip() {
        let held = held();
        let facts = held.facts();
        let film = film();
        let set = |hash: &str| Line {
            shows_a_set: true,
            ..line_of(hash, PLAIN, &film)
        };
        let single = |hash: &str| line_of(hash, PLAIN, &film);
        let list = list_of(vec![
            single("dddd"),
            single("eeee"),
            single("cccc"),
            set("set1"),
            single("one1"),
        ]);
        assert_eq!(dmms_choice(&list, &film, &facts), Some(4));
        let only_sets = list_of(vec![single("dddd"), set("set1"), set("set2")]);
        assert_eq!(dmms_choice(&only_sets, &film, &facts), Some(1));
        let none = list_of(vec![single("dddd"), single("cccc")]);
        assert_eq!(dmms_choice(&none, &film, &facts), None);

        let ep = request(MediaKind::Series, Some((1, 2)));
        let ep_line =
            |hash: &str, name: &str| line_of(hash, &format!("{name}\n👤 50 💾 10 GB\nRD+"), &ep);
        let show_list = list_of(vec![
            ep_line("ffff", "Show.S01E02.1080p.BluRay.x265"),
            ep_line("gggg", "Show.S01E02.1080p.BluRay.x265"),
            ep_line("many", "Show.S01-S04.1080p.BluRay.x265"),
            Line {
                shows_a_set: true,
                ..ep_line("pack", "Show.S01.1080p.BluRay.x265")
            },
        ]);
        assert_eq!(show_list.ranked[2].holds, Holds::Seasons(1, 4));
        assert_eq!(dmms_choice(&show_list, &ep, &facts), Some(3));
    }

    #[test]
    fn pickable_refuses_filtered_several_seasons_corrected_and_turned_away_lines() {
        let held = held();
        let facts = held.facts();
        let film = film();
        let ep = request(MediaKind::Series, Some((1, 2)));
        let check = |line: Line, req: &AcquireRequest| {
            let marks = marks(&line, req, &facts, false);
            pickable(&line, &marks)
        };
        let cam = line_of("zzzz", "Film.2021.1080p.HDCAM.x264\n👤 20", &film);
        assert_eq!(check(cam, &film), Err(Unpickable::Filtered));
        let many = line_of("many", "Show.S01-S04.1080p.BluRay.x265\n👤 20", &ep);
        assert_eq!(check(many, &ep), Err(Unpickable::SeveralSeasons));
        assert_eq!(
            check(line_of("eeee", PLAIN, &film), &film),
            Err(Unpickable::CorrectedAway)
        );
        assert_eq!(
            check(line_of("cccc", PLAIN, &film), &film),
            Err(Unpickable::TurnedAway)
        );
        // Rule 8: a release that failed a check can be picked.
        assert_eq!(check(line_of("dddd", PLAIN, &film), &film), Ok(Pick::Plain));
        assert_eq!(check(line_of("aaaa", PLAIN, &film), &film), Ok(Pick::Plain));
        assert_eq!(check(line_of("bbbb", PLAIN, &film), &film), Ok(Pick::Plain));
    }

    #[test]
    fn passed_over_is_every_hash_ranked_above() {
        let film = film();
        let list = list_of(vec![
            line_of("AAAA", PLAIN, &film),
            line_of("bbbb", PLAIN, &film),
            line_of("cccc", PLAIN, &film),
        ]);
        assert_eq!(passed_over(&list, "CCCC"), vec!["aaaa", "bbbb"]);
        assert_eq!(passed_over(&list, "bbbb"), vec!["aaaa"]);
        assert!(passed_over(&list, "aaaa").is_empty());
    }

    /// Rule 17 of the numbering design: only a line the cap alone drops can be picked anyway. A
    /// camera recording, a release neither ready nor shared, one of several seasons, and one turned
    /// away or corrected away are refused, above the cap as within it.
    #[test]
    fn a_release_above_the_cap_is_pickable_anyway() {
        let held = held();
        let facts = held.facts();
        let film = film();
        let ep = request(MediaKind::Series, Some((1, 2)));
        let check = |line: &Line, req: &AcquireRequest| {
            let marks = marks(line, req, &facts, false);
            pickable(line, &marks)
        };
        const UHD: &str = "Film.2021.2160p.BluRay.x265\n👤 50 💾 30 GB\nRD+";
        let uhd = line_of("hhhh", UHD, &film);
        assert_eq!(uhd.filter, Some(HardFilter::AboveMaxResolution(2160)));
        assert!(uhd.settings_alone);
        assert_eq!(check(&uhd, &film), Ok(Pick::OverTheCap));
        assert_eq!(
            check(&line_of("hhhh", PLAIN, &film), &film),
            Ok(Pick::Plain)
        );

        let cam = line_of("zzzz", "Film.2021.2160p.HDCAM.x264\n👤 20", &film);
        assert!(!cam.settings_alone);
        assert_eq!(check(&cam, &film), Err(Unpickable::Filtered));
        let dead = line_of("yyyy", "Film.2021.2160p.BluRay.x265\n👤 0 💾 30 GB", &film);
        assert_eq!(
            dead.filter,
            Some(HardFilter::AboveMaxResolution(2160)),
            "the cap is the first filter it fails"
        );
        assert!(!dead.settings_alone);
        assert_eq!(check(&dead, &film), Err(Unpickable::Filtered));
        let many = line_of("many", "Show.S01-S04.2160p.BluRay.x265\n👤 20", &ep);
        assert!(many.settings_alone);
        assert_eq!(check(&many, &ep), Err(Unpickable::SeveralSeasons));
        assert_eq!(
            check(&line_of("eeee", UHD, &film), &film),
            Err(Unpickable::CorrectedAway)
        );
        assert_eq!(
            check(&line_of("cccc", UHD, &film), &film),
            Err(Unpickable::TurnedAway)
        );
        // Rule 8 holds above the cap too: a release that failed a check can be picked.
        assert_eq!(
            check(&line_of("dddd", UHD, &film), &film),
            Ok(Pick::OverTheCap)
        );
    }

    /// Rule 32 of the points design: a release of a ruled-out kind can be picked anyway, as one above
    /// the cap can, and the answer says the kind. One that is both goes over the cap. A camera
    /// recording and a release neither ready nor shared cannot, whatever their kinds, and with
    /// "Never" taken off the release is picked as any other. It passes over every ranked release.
    #[test]
    fn a_ruled_out_release_can_be_picked_anyway() {
        let held = held();
        let facts = held.facts();
        let film = film();
        let mut ruled = prefs();
        ruled.points.hevc.never = true;
        let line_under = |prefs: &QualityPrefs, desc: &str| {
            line(&cand("hhhh", desc), prefs, None, None, &Readings::new())
        };
        let check = |line: &Line| pickable(line, &marks(line, &film, &facts, false));
        let kind = AKind::Codec(crate::points::Codec::Hevc);
        let hevc = line_under(&ruled, PLAIN);
        assert_eq!(hevc.filter, Some(HardFilter::RuledOut(kind)));
        assert_eq!(check(&hevc), Ok(Pick::RuledOut(kind)));
        assert_eq!(check(&line_under(&prefs(), PLAIN)), Ok(Pick::Plain));
        for (desc, answer) in [
            (
                "Film.2021.2160p.BluRay.x265\n👤 50 💾 30 GB\nRD+",
                Ok(Pick::OverTheCap),
            ),
            (
                "Film.2021.1080p.HDCAM.x265\n👤 20",
                Err(Unpickable::Filtered),
            ),
            (
                "Film.2021.1080p.BluRay.x265\n👤 0",
                Err(Unpickable::Filtered),
            ),
        ] {
            assert_eq!(check(&line_under(&ruled, desc)), answer, "{desc}");
        }
        let mut list = list_of(vec![line_of("aaaa", PLAIN, &film)]);
        list.filtered = vec![hevc];
        assert_eq!(passed_over(&list, "hhhh"), vec!["aaaa"]);
    }

    /// A pick above the cap passes over every release the list ranks, best first: each is within
    /// the cap, so the stopgap is never replaced by one of them (rule 20 of the numbering design).
    /// The list is cut to what the pick form takes.
    #[test]
    fn a_pick_above_the_cap_passes_over_every_ranked_release() {
        let film = film();
        let mut list = list_of(vec![
            line_of("AAAA", PLAIN, &film),
            line_of("bbbb", PLAIN, &film),
        ]);
        list.filtered = vec![line_of(
            "uhd1",
            "Film.2021.2160p.BluRay.x265\n👤 50 💾 30 GB\nRD+",
            &film,
        )];
        assert_eq!(passed_over(&list, "UHD1"), vec!["aaaa", "bbbb"]);
        assert_eq!(passed_over(&list, "none"), vec!["aaaa", "bbbb"]);

        let many = list_of(
            (0..MOST_PASSED_OVER + 50)
                .map(|i| line_of(&format!("{i:040x}"), PLAIN, &film))
                .collect(),
        );
        let passed = passed_over(&many, "uhd1");
        assert_eq!(passed.len(), MOST_PASSED_OVER);
        assert_eq!(passed[0], format!("{:040x}", 0));
    }
}
