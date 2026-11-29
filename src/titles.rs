//! The details of a title the UI shows, cached from TMDB.

use crate::store::Store;
use crate::tmdb_client::TmdbClient;
use crate::vfs::MediaType;
use tracing::debug;

/// A cached record younger than this is served without asking TMDB again.
pub const TITLE_MAX_AGE_SECS: u64 = 7 * 86_400;

/// TMDB details of one title, cached by `Store`. A movie and a show share this shape.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TitleRecord {
    pub title: String,
    pub year: Option<String>,
    pub status: Option<crate::tmdb_client::ShowStatus>,
    pub overview: String,
    pub poster_path: Option<String>,
    pub imdb_id: Option<String>,
    /// Regular episodes TMDB lists for a show; `None` for a movie.
    pub episode_count: Option<u32>,
    pub fetched_at: u64,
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
        fetched_at: now,
    };
    if let Err(e) = store.put_title(media_type, tmdb_id, rec.clone()).await {
        debug!("titles: could not store tmdb {tmdb_id}: {e}");
    }
    Ok(rec)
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
    let stored = store.get_title(media_type.clone(), tmdb_id).await;
    if let Some(rec) = &stored {
        if now.saturating_sub(rec.fetched_at) < TITLE_MAX_AGE_SECS {
            return stored;
        }
    }
    match fetch_record(store, tmdb, media_type, tmdb_id, now, stored.as_ref()).await {
        Ok(rec) => Some(rec),
        Err(e) => {
            debug!("titles: TMDB fetch for {tmdb_id} failed ({e})");
            stored
        }
    }
}

/// Refresh every title whose record is absent or at least TITLE_MAX_AGE_SECS old. A permanent
/// failure (a 4xx such as a 404) skips that title; the first transient one ends the pass, so a TMDB
/// outage costs one title's retry budget, not one per title. Returns how
/// many records were refreshed.
pub async fn refresh_titles(
    store: &Store,
    tmdb: &TmdbClient,
    titles: &[(MediaType, u64)],
    now: u64,
) -> usize {
    let mut refreshed = 0;
    for (media_type, tmdb_id) in titles {
        let stored = store.get_title(media_type.clone(), *tmdb_id).await;
        if let Some(rec) = &stored {
            if now.saturating_sub(rec.fetched_at) < TITLE_MAX_AGE_SECS {
                continue;
            }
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
            Ok(_) => refreshed += 1,
            Err(e) if crate::tmdb_client::error_is_permanent(&e) => {
                debug!("titles: TMDB does not serve {tmdb_id} ({e}); skipping it");
            }
            Err(e) => {
                debug!("titles: TMDB fetch failed ({e}); retrying on the next daily tick");
                break;
            }
        }
    }
    refreshed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_loopback::routes::{spawn, Reply};
    use crate::tmdb_client::TmdbClient;

    const MOVIE: &str = "/movie/45745?api_key=k&append_to_response=external_ids";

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
            "/tv/9?api_key=k&append_to_response=external_ids",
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
                "/movie/1?api_key=k&append_to_response=external_ids",
                Reply::json(r#"{"title":"One"}"#),
            ),
            (
                "/movie/2?api_key=k&append_to_response=external_ids",
                Reply::json(r#"{"title":"Two"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let titles = [(MediaType::Movie, 1), (MediaType::Movie, 2)];
        assert_eq!(refresh_titles(&store, &tmdb, &titles, 100).await, 2);
        assert_eq!(refresh_titles(&store, &tmdb, &titles, 200).await, 0);
        assert_eq!(server.requests().len(), 2);
        assert_eq!(
            refresh_titles(&store, &tmdb, &titles, 100 + TITLE_MAX_AGE_SECS).await,
            2
        );
    }

    #[tokio::test]
    async fn refresh_titles_fills_a_record_setup_started_and_keeps_its_imdb_id() {
        // First-start setup writes a record holding only the IMDB id a Trakt row carried, with
        // `fetched_at = 0`. TMDB has no IMDB id for the title.
        let server = spawn(vec![(
            "/movie/7?api_key=k&append_to_response=external_ids",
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
        };
        store.put_title(MediaType::Movie, 7, started).await.unwrap();
        let titles = [(MediaType::Movie, 7)];
        let now = 1_800_000_000;
        assert_eq!(refresh_titles(&store, &tmdb, &titles, now).await, 1);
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
                "/movie/2?api_key=k&append_to_response=external_ids",
                ok("Two"),
            ),
            (
                "/movie/3?api_key=k&append_to_response=external_ids",
                ok("Three"),
            ),
            (
                "/movie/4?api_key=k&append_to_response=external_ids",
                ok("Four"),
            ),
            (
                "/movie/5?api_key=k&append_to_response=external_ids",
                ok("Five"),
            ),
        ])
        .await; // title 1 has no route: a 404
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let titles: Vec<_> = (1..=5).map(|id| (MediaType::Movie, id)).collect();
        assert_eq!(refresh_titles(&store, &tmdb, &titles, 100).await, 4);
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
                        format!("/movie/{id}?api_key=k&append_to_response=external_ids"),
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
        assert_eq!(refresh_titles(&store, &tmdb, &titles, 100).await, 0);
        assert_eq!(server.requests().len(), 1);
    }
}
