//! The details of a title the UI shows, cached from TMDB.

use crate::cinemeta::{CinemetaClient, CinemetaError};
use crate::scraper::MediaKind;
use crate::store::Store;
use crate::tmdb_client::TmdbClient;
use crate::vfs::MediaType;
use std::time::Duration;
use tracing::{debug, info, warn};

/// A cached record younger than this is served without asking TMDB again.
pub const TITLE_MAX_AGE_SECS: u64 = 7 * 86_400;

/// The name a title has where neither its record nor a copy of it gives one: the pages and setup's
/// tables show it rather than TMDB's number for the title.
pub const UNKNOWN_TITLE: &str = "Title not known yet";

/// What a record fetched by this build holds. Version 1 added the next episode and the trailer,
/// version 2 the aired episode count, version 3 the season of the last episode to air, version 4
/// whether TMDB lists the season after it, and version 5 the collection a film is in. A record
/// below it was written before the details a title's own page shows were all fetched, so that page
/// fetches it again ([`ensure_title_for_page`]), and so does the daily refresh
/// ([`refresh_titles`]).
pub const TITLE_DETAILS_VERSION: u8 = 5;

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
    /// The TMDB collection a film is in. `None` for a film in none, for a show, and in a row
    /// written before the field.
    #[serde(default)]
    pub collection: Option<crate::tmdb_client::CollectionRef>,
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
        collection: card.collection,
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

/// [`ensure_title_within`] for a title's own page, which needs the next episode, the season
/// coming, the trailer, the aired episodes the watched count is out of and the collection a film
/// is in. It also fetches again a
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

/// How many of a search's results have their records read for [`find_imdb_id`]: a search answers
/// with no TMDB ids, so each candidate costs one request.
const SEARCH_RESULTS_READ: usize = 3;

/// The IMDB id of the title `kind` `tmdb_id`, named `name`, when TMDB gives it none: Cinemeta's
/// catalogue is searched by the name, and the records of its first three results are read in
/// order, a record that cannot be read counting as one that names another title. The id is taken
/// only from a record that names `tmdb_id` as its TMDB id, and is then stored ([`store_imdb_id`]).
/// `Ok(None)` when no such record is among them, when the search finds nothing, and, without a
/// request, for a title with no name; nothing is stored then, so the next try asks again. An error
/// is Cinemeta's (a search that gets no answer or cannot be read, or a record read that gets no
/// answer), and nothing is stored either. Two jobs call it: a fetch
/// that finds no id (`tasks::execute_acquire`) and the daily backfill
/// (`tasks::backfill_missing_imdb_ids`); the pages read only what is stored.
pub(crate) async fn find_imdb_id(
    store: &Store,
    cinemeta: &CinemetaClient,
    kind: MediaKind,
    tmdb_id: u64,
    name: &str,
) -> Result<Option<String>, CinemetaError> {
    Ok(find_and_store_imdb_id(store, cinemeta, kind, tmdb_id, name)
        .await?
        .map(|(imdb_id, _)| imdb_id))
}

/// [`find_imdb_id`], with how many torrent records the id found was written to.
pub(crate) async fn find_and_store_imdb_id(
    store: &Store,
    cinemeta: &CinemetaClient,
    kind: MediaKind,
    tmdb_id: u64,
    name: &str,
) -> Result<Option<(String, usize)>, CinemetaError> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(None);
    }
    let results = cinemeta.search(kind, name).await?;
    for imdb_id in results.into_iter().take(SEARCH_RESULTS_READ) {
        // A record that cannot be read names no title: the next result's is read.
        let named = match cinemeta.tmdb_id(kind, &imdb_id).await {
            Err(CinemetaError::Undecodable) => {
                debug!("titles: Cinemeta's record of {imdb_id} could not be read; reading the next result's");
                None
            }
            named => named?,
        };
        if named != Some(tmdb_id) {
            continue;
        }
        info!("titles: Cinemeta gives {imdb_id} as the IMDB id of TMDB id {tmdb_id}, which TMDB gives none");
        let filled = match store_imdb_id(store, kind, tmdb_id, &imdb_id).await {
            Ok(filled) => filled,
            Err(e) => {
                warn!("titles: the IMDB id {imdb_id} found for TMDB id {tmdb_id} could not be stored: {e}");
                0
            }
        };
        return Ok(Some((imdb_id, filled)));
    }
    debug!("titles: no record among Cinemeta's results for {name:?} names TMDB id {tmdb_id}");
    Ok(None)
}

/// Store `imdb_id`, an IMDB id found for the title `kind` `tmdb_id` that TMDB's record of it does
/// not give, as one TMDB gave would be: in the title's record when it holds none
/// ([`Store::fill_title_record_imdb_id`]) and in every torrent record that holds the title with
/// none ([`Store::set_title_imdb_id_if_empty`]). Returns how many torrent records it wrote, or the
/// error of a write that failed. `Ok` means the title's record holds the id, so the episode
/// numbers of a show are read under it (`renumber::Refresher`).
pub(crate) async fn store_imdb_id(
    store: &Store,
    kind: MediaKind,
    tmdb_id: u64,
    imdb_id: &str,
) -> Result<usize, crate::error::AppError> {
    let media_type = crate::tasks::media_type_of(kind);
    if !store
        .fill_title_record_imdb_id(media_type, tmdb_id, imdb_id.to_string())
        .await?
    {
        return Err(crate::error::AppError::Task(format!(
            "the title record of TMDB id {tmdb_id} holds another IMDB id, or cannot be read"
        )));
    }
    store
        .set_title_imdb_id_if_empty(kind, tmdb_id, imdb_id.to_string())
        .await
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

    /// TMDB's answer for film 45745 when it is in a collection.
    const IN_A_COLLECTION: &str = r#"{"title":"Eagles of the Republic","release_date":"2025-08-15",
        "belongs_to_collection":{"id":1729197,"name":"The Cairo Trilogy","poster_path":null}}"#;

    fn the_cairo_trilogy() -> Option<crate::tmdb_client::CollectionRef> {
        Some(crate::tmdb_client::CollectionRef {
            id: 1729197,
            name: "The Cairo Trilogy".into(),
        })
    }

    /// A row the build before collections wrote (details version 4) for film 45745, fetched at
    /// `fetched_at`.
    fn row_before_collections(fetched_at: u64) -> TitleRecord {
        serde_json::from_str(&format!(
            r#"{{"title":"Old","year":"2025","status":null,"overview":"","poster_path":null,
                "imdb_id":null,"episode_count":null,"aired_episode_count":null,"last_season":null,
                "fetched_at":{fetched_at},"next_episode":null,"trailer_key":null,
                "details_version":4}}"#
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn a_films_record_keeps_its_collection() {
        let server = spawn(vec![(MOVIE, Reply::json(IN_A_COLLECTION))]).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        ensure_title(&store, &tmdb, MediaType::Movie, 45745, 1000)
            .await
            .unwrap();
        let stored = store.get_title(MediaType::Movie, 45745).await.unwrap();
        assert_eq!(stored.collection, the_cairo_trilogy());
    }

    #[test]
    fn a_row_written_before_the_field_reads_with_no_collection() {
        let old = row_before_collections(1000);
        assert_eq!((old.collection, old.details_version), (None, 4));
    }

    /// Rule 2 of the collections design: a film's own page fetches a young record of the build
    /// before again, once, and the list rules go on using it.
    #[tokio::test]
    async fn a_record_from_before_collections_is_fetched_when_its_page_opens() {
        let server = spawn(vec![(MOVIE, Reply::json(IN_A_COLLECTION))]).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        store
            .put_title(MediaType::Movie, 45745, row_before_collections(1000))
            .await
            .unwrap();

        let rec = ensure_title(&store, &tmdb, MediaType::Movie, 45745, 1060)
            .await
            .unwrap();
        assert_eq!((rec.title.as_str(), rec.collection), ("Old", None));
        assert_eq!(server.hits("/movie/45745"), 0);

        for now in [1060, 1120] {
            let rec = ensure_title_for_page(&store, &tmdb, MediaType::Movie, 45745, now, WAIT)
                .await
                .unwrap();
            assert_eq!(rec.collection, the_cairo_trilogy());
            assert_eq!(server.hits("/movie/45745"), 1);
        }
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

    /// A result whose record cannot be read names no title: the search goes on to the next
    /// result, whose record names film 42.
    #[tokio::test]
    async fn a_record_that_cannot_be_read_is_passed_over() {
        let search = r#"{"metas": [{"id": "tt0000001"}, {"id": "tt0000002"}]}"#;
        let named = r#"{"meta": {"name": "Alpha", "moviedb_id": 42}}"#;
        let server = spawn(vec![
            ("/catalog/movie/top/search=Alpha.json", Reply::json(search)),
            (
                "/meta/movie/tt0000001.json",
                Reply::json(r#"{"nometa": 1}"#),
            ),
            ("/meta/movie/tt0000002.json", Reply::json(named)),
        ])
        .await;
        let cinemeta = CinemetaClient::with_base_urls(&server.base_url, &server.base_url);
        let store = Store::in_memory();

        let found = find_imdb_id(&store, &cinemeta, MediaKind::Movie, 42, "Alpha").await;

        assert_eq!(found, Ok(Some("tt0000002".to_string())));
        let record = store.get_title(MediaType::Movie, 42).await.unwrap();
        assert_eq!(record.imdb_id.as_deref(), Some("tt0000002"));
    }

    /// A Cinemeta whose search for the film "Alpha" gives `ids`, in that order, and whose record of
    /// each id `tt000000<n>` names the TMDB id `records[n]`.
    async fn cinemeta_finding(
        ids: &[&str],
        records: &[(&str, u64)],
    ) -> (CinemetaClient, crate::test_loopback::routes::Server) {
        let metas: Vec<serde_json::Value> =
            ids.iter().map(|id| serde_json::json!({"id": id})).collect();
        let search = serde_json::json!({ "metas": metas }).to_string();
        let mut routes = vec![(
            "/catalog/movie/top/search=Alpha.json".to_string(),
            Reply::json(&search),
        )];
        for (id, tmdb_id) in records {
            let record = serde_json::json!({"meta": {"name": "Alpha", "moviedb_id": tmdb_id}});
            routes.push((
                format!("/meta/movie/{id}.json"),
                Reply::json(&record.to_string()),
            ));
        }
        let server = spawn(
            routes
                .iter()
                .map(|(target, reply)| (target.as_str(), reply.clone()))
                .collect(),
        )
        .await;
        let client = CinemetaClient::with_base_urls(&server.base_url, &server.base_url);
        (client, server)
    }

    /// A torrent record holding the film 42 with no IMDB id.
    async fn hold_film_42(store: &Store) {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let held = crate::torrents::HeldTitle {
            imdb_id: String::new(),
            ..film(42, "Alpha", "2010")
        };
        let record = added_directly(vec![held], vec![film_file("Alpha.mkv", 100, 42)]);
        store.put_torrent("h42".into(), record).await.unwrap();
    }

    /// Rule 14 of the episode numbering design: the id is taken from the first record that names
    /// this title's TMDB id, not from the first result, and it is stored in the title's record and
    /// in the torrent records that hold the title with none. A search whose records name other
    /// titles only gives none and stores nothing.
    #[tokio::test]
    async fn an_id_is_taken_only_from_a_record_naming_this_title() {
        let (cinemeta, server) = cinemeta_finding(
            &["tt0000001", "tt0000002"],
            &[("tt0000001", 999), ("tt0000002", 42)],
        )
        .await;
        let store = Store::in_memory();
        let alpha = TitleRecord {
            title: "Alpha".into(),
            ..Default::default()
        };
        store
            .put_title(MediaType::Movie, 42, alpha.clone())
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 43, alpha.clone())
            .await
            .unwrap();
        hold_film_42(&store).await;

        let found = find_imdb_id(&store, &cinemeta, MediaKind::Movie, 42, "Alpha").await;

        assert_eq!(found, Ok(Some("tt0000002".to_string())));
        let record = store.get_title(MediaType::Movie, 42).await.unwrap();
        assert_eq!(
            (record.title.as_str(), record.imdb_id.as_deref()),
            ("Alpha", Some("tt0000002"))
        );
        let torrent = store.get_torrent("h42".into()).await.unwrap();
        assert_eq!(torrent.titles[0].imdb_id, "tt0000002");

        let before = server.requests().len();
        let found = find_imdb_id(&store, &cinemeta, MediaKind::Movie, 43, "Alpha").await;
        assert_eq!(found, Ok(None));
        assert_eq!(
            server.requests().len(),
            before + 3,
            "a search and two records"
        );
        assert_eq!(store.get_title(MediaType::Movie, 43).await, Some(alpha));
    }

    /// Only the records of the first three results are read, so a title the fourth names is not
    /// found. A title with no name is not searched for.
    #[tokio::test]
    async fn no_more_than_three_records_are_read() {
        let ids = ["tt0000001", "tt0000002", "tt0000003", "tt0000004"];
        let records = [
            ("tt0000001", 1),
            ("tt0000002", 2),
            ("tt0000003", 3),
            ("tt0000004", 42),
        ];
        let (cinemeta, server) = cinemeta_finding(&ids, &records).await;
        let store = Store::in_memory();

        let found = find_imdb_id(&store, &cinemeta, MediaKind::Movie, 42, "Alpha").await;

        assert_eq!(found, Ok(None));
        assert_eq!(
            server.requests(),
            [
                "/catalog/movie/top/search=Alpha.json",
                "/meta/movie/tt0000001.json",
                "/meta/movie/tt0000002.json",
                "/meta/movie/tt0000003.json",
            ]
        );
        assert_eq!(store.get_title(MediaType::Movie, 42).await, None);

        for nameless in ["", "  "] {
            let found = find_imdb_id(&store, &cinemeta, MediaKind::Movie, 42, nameless).await;
            assert_eq!(found, Ok(None));
        }
        assert_eq!(server.requests().len(), 4, "nothing more was asked");
    }

    /// Rule 15 of the episode numbering design: an id found so is kept as one TMDB gave would be,
    /// so a refresh of the record from TMDB, which still gives none, keeps it.
    #[tokio::test]
    async fn the_found_id_survives_a_title_refresh() {
        let (cinemeta, _cinemeta_server) =
            cinemeta_finding(&["tt0000002"], &[("tt0000002", 42)]).await;
        let tmdb_server = spawn(vec![(
            "/movie/42?api_key=k&append_to_response=external_ids%2Cvideos",
            Reply::json(r#"{"title":"Alpha","external_ids":{"imdb_id":null}}"#),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), tmdb_server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let alpha = TitleRecord {
            title: "Alpha".into(),
            fetched_at: 0,
            ..Default::default()
        };
        store.put_title(MediaType::Movie, 42, alpha).await.unwrap();

        let found = find_imdb_id(&store, &cinemeta, MediaKind::Movie, 42, "Alpha").await;
        assert_eq!(found, Ok(Some("tt0000002".to_string())));
        let titles = [(MediaType::Movie, 42)];
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 1_000_000, || false).await,
            1
        );

        let record = store.get_title(MediaType::Movie, 42).await.unwrap();
        assert_eq!(
            (record.fetched_at, record.imdb_id.as_deref()),
            (1_000_000, Some("tt0000002"))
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
