//! The details of a title the UI shows, cached from TMDB.

use crate::store::Store;
use crate::tmdb_client::TmdbClient;
use crate::vfs::MediaType;
use std::time::Duration;
use tracing::debug;

/// A cached record younger than this is served without asking TMDB again.
pub const TITLE_MAX_AGE_SECS: u64 = 7 * 86_400;

/// The name a title has where neither its record nor a copy of it gives one: the pages and setup's
/// tables show it rather than TMDB's number for the title.
pub const UNKNOWN_TITLE: &str = "Title not known yet";

/// What a record fetched by this build holds. Version 1 added the next episode and the trailer,
/// version 2 the aired episode count, version 3 the season of the last episode to air, and
/// version 4 whether TMDB lists the season after it. A record below it was written before the
/// details a title's own page shows were all fetched, so that page fetches it again
/// ([`ensure_title_for_page`]), and so does the daily refresh ([`refresh_titles`]).
pub const TITLE_DETAILS_VERSION: u8 = 4;

/// TMDB details of one title, cached by `Store`. A movie and a show share this shape.
///
/// The fields marked `#[serde(default)]` were added after the first rows were written, so an older
/// row reads with none of them and needs no schema step (the rule on stored types is in
/// `store.rs`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TitleRecord {
    pub title: String,
    pub year: Option<String>,
    pub status: Option<crate::tmdb_client::ShowStatus>,
    pub overview: String,
    pub poster_path: Option<String>,
    pub imdb_id: Option<String>,
    /// Regular episodes TMDB lists for a show; `None` for a movie.
    pub episode_count: Option<u32>,
    /// Of those, the ones that have aired (`tmdb_client::TitleCard::aired_episode_count`). `None`
    /// for a movie, for a show TMDB gave no count for, and in a row written before the field.
    #[serde(default)]
    pub aired_episode_count: Option<u32>,
    /// The season of the last episode to air, and whether more of it is to come
    /// (`tmdb_client::TitleCard::last_season`). `None` for a movie, for a show TMDB gave none
    /// for, and in a row written before the field.
    #[serde(default)]
    pub last_season: Option<crate::tmdb_client::LastSeason>,
    pub fetched_at: u64,
    /// A show's next episode as TMDB listed it at `fetched_at`. `None` for a movie and for a show
    /// TMDB lists none for.
    #[serde(default)]
    pub next_episode: Option<crate::tmdb_client::NextEpisode>,
    /// The YouTube id of the title's trailer, when TMDB lists one.
    #[serde(default)]
    pub trailer_key: Option<String>,
    /// [`TITLE_DETAILS_VERSION`] in a record fetched from TMDB; 0 in a row written before the
    /// field existed and in a record made without a fetch.
    #[serde(default)]
    pub details_version: u8,
}

/// `unix` as a `YYYY-MM-DD` date in UTC, the form TMDB gives an air date in. Two such dates
/// compare as text.
pub(crate) fn utc_date(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Whether a record is young enough to serve without asking TMDB again.
fn young(rec: &TitleRecord, now: u64) -> bool {
    now.saturating_sub(rec.fetched_at) < TITLE_MAX_AGE_SECS
}

/// Whether a title's own page can show `rec` as it is: young, fetched with the details the page
/// shows, and not naming a next episode that has aired since the record was fetched. The last
/// holds once the record is fetched after that episode's day, so a show TMDB has not moved on
/// costs one request, not one per page view.
fn current_for_page(rec: &TitleRecord, now: u64) -> bool {
    if !young(rec, now) || rec.details_version < TITLE_DETAILS_VERSION {
        return false;
    }
    rec.next_episode.as_ref().is_none_or(|next| {
        let aired = next.air_date < utc_date(now);
        let fetched_before_it_aired = utc_date(rec.fetched_at) <= next.air_date;
        !(aired && fetched_before_it_aired)
    })
}

/// Whether `rec` says, as TMDB gave it, that the title has no IMDB id: it was fetched by this build,
/// with the title's external ids ([`TITLE_DETAILS_VERSION`]), it is young enough to be served
/// without asking TMDB again, and it holds no IMDB id. A record a search or setup wrote without
/// asking TMDB, or one that old, says nothing of the id. The library's model reads a listed title
/// no run has tried, which it says so of, as one DMM cannot fetch (finding 49 of the follow-up).
pub fn says_no_imdb_id(rec: &TitleRecord, now: u64) -> bool {
    young(rec, now)
        && rec.details_version >= TITLE_DETAILS_VERSION
        && rec.imdb_id.as_deref().is_none_or(|id| id.trim().is_empty())
}

/// Fetch a fresh record from TMDB, keeping the stored IMDB id when TMDB has none.
async fn fetch_record(
    store: &Store,
    tmdb: &TmdbClient,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
    stored: Option<&TitleRecord>,
) -> Result<TitleRecord, reqwest::Error> {
    let card = tmdb.title_card(tmdb_id, media_type.clone()).await?;
    Ok(store_card(store, media_type, tmdb_id, now, card, stored).await)
}

/// The record `card`, which TMDB gave at `now`, makes, keeping the stored IMDB id when TMDB has
/// none, and stored. A failed write is logged at debug, and the record is still returned.
async fn store_card(
    store: &Store,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
    card: crate::tmdb_client::TitleCard,
    stored: Option<&TitleRecord>,
) -> TitleRecord {
    let rec = TitleRecord {
        title: card.title,
        year: card.year,
        status: card.status,
        overview: card.overview,
        poster_path: card.poster_path,
        imdb_id: card
            .imdb_id
            .or_else(|| stored.and_then(|s| s.imdb_id.clone())),
        episode_count: card.episode_count,
        aired_episode_count: card.aired_episode_count,
        last_season: card.last_season,
        fetched_at: now,
        next_episode: card.next_episode,
        trailer_key: card.trailer_key,
        details_version: TITLE_DETAILS_VERSION,
    };
    if let Err(e) = store.put_title(media_type, tmdb_id, rec.clone()).await {
        debug!("titles: could not store tmdb {tmdb_id}: {e}");
    }
    rec
}

/// The cached record when it is younger than TITLE_MAX_AGE_SECS, otherwise a fresh one from TMDB.
/// A failed fetch returns the stale record. An IMDB id already stored is kept when TMDB returns none.
pub async fn ensure_title(
    store: &Store,
    tmdb: &TmdbClient,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
) -> Option<TitleRecord> {
    ensure(store, tmdb, media_type, tmdb_id, now, young, None).await
}

/// [`ensure_title`] for a page, which waits `wait` for TMDB at most: when TMDB has not answered by
/// then, it returns what a failed fetch returns, the stored record or none. Only the read from
/// TMDB is bounded; a record TMDB gave in time is stored whatever the time.
pub async fn ensure_title_within(
    store: &Store,
    tmdb: &TmdbClient,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
    wait: Duration,
) -> Option<TitleRecord> {
    ensure(store, tmdb, media_type, tmdb_id, now, young, Some(wait)).await
}

/// [`ensure_title_within`] for a title's own page, which shows the next episode, the season
/// coming, the trailer and the watched count out of the aired episodes. It also fetches again a
/// record written before those were fetched, and one whose next episode has aired since
/// (`current_for_page`). The list rules and the other pages use [`ensure_title`] or
/// [`ensure_title_within`], so neither costs them a request.
pub async fn ensure_title_for_page(
    store: &Store,
    tmdb: &TmdbClient,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
    wait: Duration,
) -> Option<TitleRecord> {
    ensure(
        store,
        tmdb,
        media_type,
        tmdb_id,
        now,
        current_for_page,
        Some(wait),
    )
    .await
}

/// The stored record when `fresh` accepts it, otherwise a fetched one, or the stored one again
/// when the fetch fails or, with a `wait`, when TMDB has not answered within it. The read from
/// TMDB dropped at the bound keeps the place it reserved in the client's pacing.
async fn ensure(
    store: &Store,
    tmdb: &TmdbClient,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
    fresh: fn(&TitleRecord, u64) -> bool,
    wait: Option<Duration>,
) -> Option<TitleRecord> {
    let stored = store.get_title(media_type.clone(), tmdb_id).await;
    if let Some(rec) = &stored {
        if fresh(rec, now) {
            return stored;
        }
    }
    let read = tmdb.title_card(tmdb_id, media_type.clone());
    let card = match wait {
        None => read.await,
        Some(wait) => match tokio::time::timeout(wait, read).await {
            Ok(card) => card,
            Err(_) => {
                debug!("titles: TMDB did not answer for {tmdb_id} within {wait:?}");
                return stored;
            }
        },
    };
    match card {
        Ok(card) => Some(store_card(store, media_type, tmdb_id, now, card, stored.as_ref()).await),
        Err(e) => {
            debug!("titles: TMDB fetch for {tmdb_id} failed ({e})");
            stored
        }
    }
}

/// Refresh every title whose record is absent, at least TITLE_MAX_AGE_SECS old, or written by a
/// build that fetched fewer details (`details_version` below [`TITLE_DETAILS_VERSION`]), so a page
/// that reads the stored record without fetching has this build's details after one pass. A
/// permanent failure (a 4xx such as a 404) skips that title; the first transient one ends the
/// pass, so a TMDB outage costs one title's retry budget, not one per title. `stop` is asked before
/// each fetch and ends the pass when it holds (the scan loop's daily maintenance stops so for a
/// waiting switch to another debrid account). Returns how many records were refreshed.
pub async fn refresh_titles(
    store: &Store,
    tmdb: &TmdbClient,
    titles: &[(MediaType, u64)],
    now: u64,
    stop: impl Fn() -> bool,
) -> usize {
    let skip = |rec: Option<&TitleRecord>| {
        rec.is_some_and(|r| young(r, now) && r.details_version >= TITLE_DETAILS_VERSION)
    };
    fetch_where(store, tmdb, titles, now, skip, stop)
        .await
        .fetched
}

/// What [`name_unnamed_titles`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Naming {
    /// How many records it fetched.
    pub fetched: usize,
    /// The titles TMDB refused permanently (a 4xx such as a 404) or answered without a name, which
    /// asking again soon would not name.
    pub passed_over: Vec<(MediaType, u64)>,
}

/// Fetch the record of each of `titles` that has none, or one with no name, such as the record an
/// earlier build's setup wrote for a title from a stored Trakt list. A record that has a name is
/// left alone however old it is, which is [`refresh_titles`]' work. A permanent failure skips that
/// title, and the first transient one ends the pass, as in [`refresh_titles`].
pub async fn name_unnamed_titles(
    store: &Store,
    tmdb: &TmdbClient,
    titles: &[(MediaType, u64)],
    now: u64,
) -> Naming {
    // The naming pass holds no run gate, so nothing cuts it short.
    let skip = |rec: Option<&TitleRecord>| rec.is_some_and(|r| !r.title.trim().is_empty());
    fetch_where(store, tmdb, titles, now, skip, || false).await
}

/// Fetch the record of each of `titles` for which `skip` does not hold of its stored record (`None`
/// when it has none). A permanent failure skips that title, and the first transient one ends the
/// pass, so a TMDB outage costs one title's retry budget, not one per title. `stop` is asked before
/// each fetch and ends the pass when it holds.
async fn fetch_where(
    store: &Store,
    tmdb: &TmdbClient,
    titles: &[(MediaType, u64)],
    now: u64,
    skip: impl Fn(Option<&TitleRecord>) -> bool,
    stop: impl Fn() -> bool,
) -> Naming {
    let mut naming = Naming::default();
    for (media_type, tmdb_id) in titles {
        let stored = store.get_title(media_type.clone(), *tmdb_id).await;
        if skip(stored.as_ref()) {
            continue;
        }
        if stop() {
            break;
        }
        match fetch_record(
            store,
            tmdb,
            media_type.clone(),
            *tmdb_id,
            now,
            stored.as_ref(),
        )
        .await
        {
            Ok(rec) => {
                naming.fetched += 1;
                if rec.title.trim().is_empty() {
                    naming.passed_over.push((media_type.clone(), *tmdb_id));
                }
            }
            Err(e) if crate::tmdb_client::error_is_permanent(&e) => {
                debug!("titles: TMDB does not serve {tmdb_id} ({e}); skipping it");
                naming.passed_over.push((media_type.clone(), *tmdb_id));
            }
            Err(e) => {
                debug!("titles: TMDB fetch failed ({e}); retrying on a later pass");
                break;
            }
        }
    }
    naming
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long the tests' page waits for TMDB: as long as a page does.
    const WAIT: Duration = Duration::from_secs(15);
    use crate::test_loopback::routes::{spawn, Reply};
    use crate::tmdb_client::TmdbClient;

    const MOVIE: &str = "/movie/45745?api_key=k&append_to_response=external_ids%2Cvideos";

    #[tokio::test]
    async fn ensure_title_fetches_once_then_serves_the_cache_until_it_is_a_week_old() {
        let server = spawn(vec![(
            MOVIE,
            Reply::json(r#"{"title":"Sintel","release_date":"2010-09-27","overview":"o","poster_path":"/p.jpg","external_ids":{"imdb_id":"tt1727587"}}"#),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let rec = ensure_title(&store, &tmdb, MediaType::Movie, 45745, 1000)
            .await
            .unwrap();
        assert_eq!((rec.title.as_str(), rec.fetched_at), ("Sintel", 1000));
        assert_eq!(rec.status, None);
        ensure_title(
            &store,
            &tmdb,
            MediaType::Movie,
            45745,
            1000 + TITLE_MAX_AGE_SECS - 1,
        )
        .await;
        assert_eq!(server.hits("/movie/45745"), 1);
        ensure_title(
            &store,
            &tmdb,
            MediaType::Movie,
            45745,
            1000 + TITLE_MAX_AGE_SECS,
        )
        .await;
        assert_eq!(server.hits("/movie/45745"), 2);
    }

    #[tokio::test]
    async fn ensure_title_keeps_a_stored_imdb_id_tmdb_does_not_have_and_survives_an_outage() {
        let server = spawn(vec![(
            "/tv/9?api_key=k&append_to_response=external_ids%2Cvideos",
            Reply::json(r#"{"name":"Show","first_air_date":"2001-01-01","status":"Ended","external_ids":{"imdb_id":null}}"#),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        store
            .put_title(
                MediaType::Show,
                9,
                TitleRecord {
                    title: "Old".into(),
                    year: None,
                    status: None,
                    overview: String::new(),
                    poster_path: None,
                    imdb_id: Some("tt7654321".into()),
                    episode_count: None,
                    fetched_at: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rec = ensure_title(&store, &tmdb, MediaType::Show, 9, 10_000_000)
            .await
            .unwrap();
        assert_eq!(rec.imdb_id.as_deref(), Some("tt7654321"));
        assert_eq!(rec.title, "Show");
        let offline = TmdbClient::offline().await;
        let stale = ensure_title(&store, &offline, MediaType::Show, 9, 20_000_000)
            .await
            .unwrap();
        assert_eq!(stale.fetched_at, 10_000_000);
    }

    #[tokio::test]
    async fn ensure_title_without_a_record_or_tmdb_is_none() {
        let offline = TmdbClient::offline().await;
        let store = Store::in_memory();
        assert!(ensure_title(&store, &offline, MediaType::Movie, 1, 5)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn refresh_titles_fetches_only_absent_or_old_records() {
        let server = spawn(vec![
            (
                "/movie/1?api_key=k&append_to_response=external_ids%2Cvideos",
                Reply::json(r#"{"title":"One"}"#),
            ),
            (
                "/movie/2?api_key=k&append_to_response=external_ids%2Cvideos",
                Reply::json(r#"{"title":"Two"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let titles = [(MediaType::Movie, 1), (MediaType::Movie, 2)];
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 100, || false).await,
            2
        );
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 200, || false).await,
            0
        );
        assert_eq!(server.requests().len(), 2);
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 100 + TITLE_MAX_AGE_SECS, || false).await,
            2
        );
    }

    /// Finding 6 of the account move's review: the refresh checks `stop` before each title, so a
    /// waiting switch ends it at its next title. Here `stop` holds once the first title has been
    /// asked for: the second is not fetched.
    #[tokio::test]
    async fn refresh_titles_stops_at_its_next_title_when_told_to() {
        let server = spawn(vec![
            (
                "/movie/1?api_key=k&append_to_response=external_ids%2Cvideos",
                Reply::json(r#"{"title":"One"}"#),
            ),
            (
                "/movie/2?api_key=k&append_to_response=external_ids%2Cvideos",
                Reply::json(r#"{"title":"Two"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let titles = [(MediaType::Movie, 1), (MediaType::Movie, 2)];
        let stop = || !server.requests().is_empty();
        assert_eq!(refresh_titles(&store, &tmdb, &titles, 100, stop).await, 1);
        assert_eq!(server.requests().len(), 1);
        assert!(store.get_title(MediaType::Movie, 2).await.is_none());
    }

    /// `name_unnamed_titles` fetches a title with no record or a record with no name, leaves a
    /// named record alone however old, and reports as passed over a title TMDB does not serve
    /// (a 404) and one TMDB answers without a name.
    #[tokio::test]
    async fn name_unnamed_titles_fetches_only_nameless_records_and_reports_what_it_passed_over() {
        let card =
            |id: u64| format!("/movie/{id}?api_key=k&append_to_response=external_ids%2Cvideos");
        let server = spawn(vec![
            (card(1).as_str(), Reply::json(r#"{"title":"One"}"#)),
            (card(2).as_str(), Reply::json(r#"{"title":"Two"}"#)),
            (card(4).as_str(), Reply::json(r#"{"title":""}"#)),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let record = |title: &str| TitleRecord {
            title: title.into(),
            fetched_at: 0,
            ..Default::default()
        };
        // 1: no record. 2: a record with no name. 3: a named record, years old. 4: TMDB answers
        // with no name. 5: TMDB does not serve it.
        store
            .put_title(MediaType::Movie, 2, record(""))
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 3, record("Three"))
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 4, record(""))
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 5, record(""))
            .await
            .unwrap();
        let titles: Vec<(MediaType, u64)> = (1..=5).map(|id| (MediaType::Movie, id)).collect();

        let naming = name_unnamed_titles(&store, &tmdb, &titles, 1_000_000_000).await;

        assert_eq!(
            naming,
            Naming {
                fetched: 3,
                passed_over: vec![(MediaType::Movie, 4), (MediaType::Movie, 5)],
            }
        );
        assert_eq!(server.hits("/movie/3"), 0, "{:?}", server.requests());
        assert_eq!(
            store.get_title(MediaType::Movie, 2).await.unwrap().title,
            "Two"
        );
    }

    #[tokio::test]
    async fn refresh_titles_fills_a_record_setup_started_and_keeps_its_imdb_id() {
        // An earlier build's first-start setup wrote a record holding only the IMDB id a Trakt
        // row carried, with `fetched_at = 0`. TMDB has no IMDB id for the title.
        let server = spawn(vec![(
            "/movie/7?api_key=k&append_to_response=external_ids%2Cvideos",
            Reply::json(
                r#"{"title":"Seven","release_date":"1995-09-22","external_ids":{"imdb_id":null}}"#,
            ),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let started = TitleRecord {
            title: String::new(),
            year: None,
            status: None,
            overview: String::new(),
            poster_path: None,
            imdb_id: Some("tt0114369".into()),
            episode_count: None,
            fetched_at: 0,
            ..Default::default()
        };
        store.put_title(MediaType::Movie, 7, started).await.unwrap();
        let titles = [(MediaType::Movie, 7)];
        let now = 1_800_000_000;
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, now, || false).await,
            1
        );
        let rec = store.get_title(MediaType::Movie, 7).await.unwrap();
        assert_eq!(
            (rec.title.as_str(), rec.imdb_id.as_deref(), rec.fetched_at),
            ("Seven", Some("tt0114369"), now)
        );
    }

    #[tokio::test]
    async fn refresh_titles_skips_a_title_tmdb_no_longer_serves() {
        let ok = |t: &str| Reply::json(&format!(r#"{{"title":"{t}"}}"#));
        let server = spawn(vec![
            (
                "/movie/2?api_key=k&append_to_response=external_ids%2Cvideos",
                ok("Two"),
            ),
            (
                "/movie/3?api_key=k&append_to_response=external_ids%2Cvideos",
                ok("Three"),
            ),
            (
                "/movie/4?api_key=k&append_to_response=external_ids%2Cvideos",
                ok("Four"),
            ),
            (
                "/movie/5?api_key=k&append_to_response=external_ids%2Cvideos",
                ok("Five"),
            ),
        ])
        .await; // title 1 has no route: a 404
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let titles: Vec<_> = (1..=5).map(|id| (MediaType::Movie, id)).collect();
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 100, || false).await,
            4
        );
        assert_eq!(server.requests().len(), 5);
        assert!(store.get_title(MediaType::Movie, 1).await.is_none());
        assert!(store.get_title(MediaType::Movie, 5).await.is_some());
    }

    #[tokio::test]
    async fn refresh_titles_stops_at_the_first_transient_failure() {
        // A rejected key (401) fails every request alike, so it is a transient failure that is
        // answered at once; a 5xx or a refused connection would only add the client's retry waits.
        let server = spawn(
            (1..=5)
                .map(|id| {
                    (
                        format!("/movie/{id}?api_key=k&append_to_response=external_ids%2Cvideos"),
                        Reply::status(401),
                    )
                })
                .collect::<Vec<_>>()
                .iter()
                .map(|(t, r)| (t.as_str(), r.clone()))
                .collect(),
        )
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let titles: Vec<_> = (1..=5).map(|id| (MediaType::Movie, id)).collect();
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 100, || false).await,
            0
        );
        assert_eq!(server.requests().len(), 1);
    }

    /// Midday UTC on a day of November 2026.
    fn nov(day: u32) -> u64 {
        chrono::NaiveDate::from_ymd_opt(2026, 11, day)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp() as u64
    }

    const SHOW: &str = "/tv/9?api_key=k&append_to_response=external_ids%2Cvideos";

    fn show_json(next_air_date: &str) -> String {
        format!(
            r#"{{"name":"Show","status":"Returning Series",
                "next_episode_to_air":{{"season_number":1,"episode_number":5,"air_date":"{next_air_date}"}},
                "videos":{{"results":[{{"site":"YouTube","type":"Trailer","key":"abcDEF12345","official":true}}]}}}}"#
        )
    }

    #[tokio::test]
    async fn a_fetched_record_holds_the_next_episode_the_trailer_and_the_details_version() {
        let server = spawn(vec![(SHOW, Reply::json(&show_json("2026-11-30")))]).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let rec = ensure_title(&store, &tmdb, MediaType::Show, 9, nov(28))
            .await
            .unwrap();
        assert_eq!(
            rec.next_episode,
            Some(crate::tmdb_client::NextEpisode {
                season: 1,
                episode: 5,
                air_date: "2026-11-30".into()
            })
        );
        assert_eq!(rec.trailer_key.as_deref(), Some("abcDEF12345"));
        assert_eq!(rec.details_version, TITLE_DETAILS_VERSION);
        assert_eq!(store.get_title(MediaType::Show, 9).await, Some(rec));
    }

    /// A row written before the next episode and the trailer existed still reads, with none of
    /// them. The list rules go on using it until it is a week old, and a title's own page fetches
    /// it again, once.
    #[tokio::test]
    async fn a_row_from_before_the_details_reads_and_is_fetched_again_for_the_page_only() {
        let old: TitleRecord = serde_json::from_str(
            r#"{"title":"Old","year":null,"status":null,"overview":"","poster_path":null,
                "imdb_id":null,"episode_count":null,"fetched_at":5}"#,
        )
        .unwrap();
        assert_eq!(
            (&old.next_episode, &old.trailer_key, old.details_version),
            (&None, &None, 0)
        );
        let server = spawn(vec![(SHOW, Reply::json(&show_json("2026-11-30")))]).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let stored = TitleRecord {
            fetched_at: nov(28),
            ..old
        };
        store.put_title(MediaType::Show, 9, stored).await.unwrap();
        let rec = ensure_title(&store, &tmdb, MediaType::Show, 9, nov(28) + 60)
            .await
            .unwrap();
        assert_eq!((rec.title.as_str(), server.hits("/tv/9")), ("Old", 0));
        let rec = ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 60, WAIT)
            .await
            .unwrap();
        assert_eq!((rec.title.as_str(), server.hits("/tv/9")), ("Show", 1));
        ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 120, WAIT).await;
        assert_eq!(server.hits("/tv/9"), 1);
    }

    /// A row the build before the aired count wrote (details version 1) reads with no aired count.
    /// The list rules go on using it, and a title's own page fetches it again, once, and stores
    /// the count TMDB's answer gives: here season 1 of 8 aired and season 2 of 6 still to come.
    #[tokio::test]
    async fn a_row_from_before_the_aired_count_reads_without_one_and_the_page_fetches_it_again() {
        let row = format!(
            r#"{{"title":"Old","year":"2024","status":"Returning","overview":"","poster_path":null,
                "imdb_id":null,"episode_count":14,"fetched_at":{},
                "next_episode":{{"season":2,"episode":1,"air_date":"2027-01-13"}},
                "trailer_key":null,"details_version":1}}"#,
            nov(28)
        );
        let old: TitleRecord = serde_json::from_str(&row).unwrap();
        assert_eq!(
            (
                old.aired_episode_count,
                old.episode_count,
                old.details_version
            ),
            (None, Some(14), 1)
        );
        assert!(old.details_version < TITLE_DETAILS_VERSION);
        let server = spawn(vec![(
            SHOW,
            Reply::json(
                r#"{"name":"Show","status":"Returning Series",
                "seasons":[{"season_number":1,"episode_count":8},{"season_number":2,"episode_count":6}],
                "last_episode_to_air":{"season_number":1,"episode_number":8,"air_date":"2024-03-28"},
                "next_episode_to_air":{"season_number":2,"episode_number":1,"air_date":"2027-01-13"}}"#,
            ),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        store.put_title(MediaType::Show, 9, old).await.unwrap();

        let rec = ensure_title(&store, &tmdb, MediaType::Show, 9, nov(28) + 60)
            .await
            .unwrap();
        assert_eq!((rec.aired_episode_count, server.hits("/tv/9")), (None, 0));
        let rec = ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 60, WAIT)
            .await
            .unwrap();
        assert_eq!(server.hits("/tv/9"), 1);
        assert_eq!(
            (
                rec.title.as_str(),
                rec.aired_episode_count,
                rec.episode_count,
                rec.details_version
            ),
            ("Show", Some(8), Some(14), TITLE_DETAILS_VERSION)
        );
        assert_eq!(store.get_title(MediaType::Show, 9).await, Some(rec));
        ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 120, WAIT).await;
        assert_eq!(server.hits("/tv/9"), 1);
    }

    /// A row the build before the last season wrote (details version 2) reads with no last
    /// season. The list rules go on using it, and a title's own page fetches it again, once, and
    /// stores the season of the last episode to air and whether more of it is to come.
    #[tokio::test]
    async fn a_row_from_before_the_last_season_reads_without_one_and_the_page_fetches_it_again() {
        let row = format!(
            r#"{{"title":"Old","year":"2024","status":"Returning","overview":"","poster_path":null,
                "imdb_id":null,"episode_count":8,"aired_episode_count":8,"fetched_at":{},
                "next_episode":null,"trailer_key":null,"details_version":2}}"#,
            nov(28)
        );
        let old: TitleRecord = serde_json::from_str(&row).unwrap();
        assert_eq!(
            (
                old.last_season,
                old.aired_episode_count,
                old.details_version
            ),
            (None, Some(8), 2)
        );
        assert!(old.details_version < TITLE_DETAILS_VERSION);
        let server = spawn(vec![(
            SHOW,
            Reply::json(
                r#"{"name":"Show","status":"Returning Series",
                "seasons":[{"season_number":1,"episode_count":8},
                           {"season_number":2,"episode_count":0,"air_date":null}],
                "last_episode_to_air":{"season_number":1,"episode_number":8,"air_date":"2024-05-02"},
                "next_episode_to_air":null}"#,
            ),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        store.put_title(MediaType::Show, 9, old).await.unwrap();

        let rec = ensure_title(&store, &tmdb, MediaType::Show, 9, nov(28) + 60)
            .await
            .unwrap();
        assert_eq!((rec.last_season, server.hits("/tv/9")), (None, 0));
        let rec = ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 60, WAIT)
            .await
            .unwrap();
        assert_eq!(server.hits("/tv/9"), 1);
        assert_eq!(
            (rec.title.as_str(), rec.last_season, rec.details_version),
            (
                "Show",
                Some(crate::tmdb_client::LastSeason {
                    season: 1,
                    more_to_air: false,
                    next_season_listed: true,
                }),
                TITLE_DETAILS_VERSION
            )
        );
        assert_eq!(store.get_title(MediaType::Show, 9).await, Some(rec));
        ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 120, WAIT).await;
        assert_eq!(server.hits("/tv/9"), 1);
    }

    /// A row the build before the next season was read wrote (details version 3) reads as if TMDB
    /// listed no next season, which leaves the page's line at "still running", and a title's own
    /// page fetches it again for the fact.
    #[tokio::test]
    async fn a_row_from_before_the_next_season_reads_without_it_and_the_page_fetches_it_again() {
        let row = format!(
            r#"{{"title":"Old","status":"Returning","overview":"","poster_path":null,"imdb_id":null,
                "episode_count":8,"aired_episode_count":8,"fetched_at":{},
                "last_season":{{"season":1,"more_to_air":false}},"details_version":3}}"#,
            nov(28)
        );
        let old: TitleRecord = serde_json::from_str(&row).unwrap();
        assert_eq!(
            old.last_season.map(|l| (l.season, l.next_season_listed)),
            Some((1, false))
        );
        assert!(old.details_version < TITLE_DETAILS_VERSION);
        let server = spawn(vec![(
            SHOW,
            Reply::json(
                r#"{"name":"Show","status":"Returning Series",
                "seasons":[{"season_number":1,"episode_count":8},{"season_number":2,"episode_count":0}],
                "last_episode_to_air":{"season_number":1,"episode_number":8}}"#,
            ),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        store.put_title(MediaType::Show, 9, old).await.unwrap();
        let rec = ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, nov(28) + 60, WAIT)
            .await
            .unwrap();
        assert_eq!(server.hits("/tv/9"), 1);
        assert_eq!(rec.last_season.map(|l| l.next_season_listed), Some(true));
    }

    /// The daily refresh fetches again a record a week old, and also a younger one written before
    /// the details this build fetches, so the watchlist page does not keep an older count for a
    /// week. A young record at this build's version is left alone.
    #[tokio::test]
    async fn refresh_titles_fetches_a_record_from_an_older_build_however_young() {
        let card =
            |id: u64| format!("/movie/{id}?api_key=k&append_to_response=external_ids%2Cvideos");
        let server = spawn(vec![
            (card(1).as_str(), Reply::json(r#"{"title":"One"}"#)),
            (card(2).as_str(), Reply::json(r#"{"title":"Two"}"#)),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let now = 1_000_000;
        let young = |version: u8| TitleRecord {
            title: "Stored".into(),
            fetched_at: now - 60,
            details_version: version,
            ..Default::default()
        };
        store
            .put_title(MediaType::Movie, 1, young(TITLE_DETAILS_VERSION - 1))
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 2, young(TITLE_DETAILS_VERSION))
            .await
            .unwrap();
        let titles = [(MediaType::Movie, 1), (MediaType::Movie, 2)];

        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, now, || false).await,
            1
        );
        assert_eq!((server.hits("/movie/1"), server.hits("/movie/2")), (1, 0));
        assert_eq!(
            store.get_title(MediaType::Movie, 1).await.unwrap().title,
            "One"
        );
    }

    /// The page's record is fetched again once the next episode it names has aired, and only
    /// once: when TMDB still names that episode, the record is kept until it is a week old.
    #[tokio::test]
    async fn the_page_fetches_a_show_again_once_its_next_episode_has_aired() {
        let server = spawn(vec![(SHOW, Reply::json(&show_json("2026-11-25")))]).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let page = |now: u64| ensure_title_for_page(&store, &tmdb, MediaType::Show, 9, now, WAIT);
        page(nov(24)).await.unwrap();
        assert_eq!(server.hits("/tv/9"), 1, "the first fetch");
        page(nov(25)).await.unwrap();
        assert_eq!(server.hits("/tv/9"), 1, "the day it airs");
        // The list rules do not look at the next episode.
        ensure_title(&store, &tmdb, MediaType::Show, 9, nov(26)).await;
        assert_eq!(server.hits("/tv/9"), 1, "the list rules");
        let rec = page(nov(26)).await.unwrap();
        assert_eq!(server.hits("/tv/9"), 2, "the day after it aired");
        assert_eq!(rec.fetched_at, nov(26));
        page(nov(27)).await.unwrap();
        assert_eq!(
            server.hits("/tv/9"),
            2,
            "TMDB still names the aired episode"
        );
    }
}
