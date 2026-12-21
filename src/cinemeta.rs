//! Cinemeta, Stremio's free public catalogue: a show's episodes in IMDb's numbering, each with the
//! TMDB id of the episode it is, and the IMDb id of a title searched for by name. It needs no key,
//! and nothing promises that it stays up, so every caller has to do without its answer: an error
//! tells a service that gives no answer ([`CinemetaError::Unavailable`]) from one answer that
//! cannot be used ([`CinemetaError::Undecodable`]).

use crate::error::AppError;
use crate::scraper::MediaKind;
use crate::tmdb_client::{is_well_formed_imdb_id, read_up_to, PacedRequests, Retries};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::time::Duration;
use tracing::debug;

/// Where Cinemeta serves the record of one title.
const CINEMETA_META_BASE: &str = "https://cinemeta-live.strem.io";

/// Where Cinemeta serves the search of its catalogue.
const CINEMETA_CATALOGUE_BASE: &str = "https://v3-cinemeta.strem.io";

/// The largest answer read, in bytes. The record of a show with hundreds of episodes is the
/// largest there is, since each episode carries its description.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// How long one call keeps trying: less than TMDB's, because every caller can do without the
/// answer and tries again on a later run.
const CINEMETA_RETRIES: Retries = Retries {
    attempts: 3,
    longest_retry_after: 30,
};

/// What Cinemeta says of a show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CinemetaShow {
    /// TMDB's id of the show, when the record names one.
    pub tmdb_id: Option<u64>,
    /// The show's episodes, specials (season 0) included, in the record's order.
    pub episodes: Vec<CinemetaEpisode>,
}

/// An episode by IMDb's numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CinemetaEpisode {
    pub season: u32,
    /// The episode's number in its season, above 0.
    pub episode: u32,
    /// TMDB's id of the episode, when the record names one. TMDB may not list it.
    pub tmdb_episode_id: Option<u64>,
}

/// Why Cinemeta gave no answer to use.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CinemetaError {
    /// No answer came, or the service answered with an error status. The reason holds no address.
    #[error("Cinemeta gave no answer: {0}")]
    Unavailable(String),
    /// The answer holds nothing to use: it is no JSON, has no record or no list of results in it,
    /// is a show's record in which no episode can be read, or is larger than 8 MiB.
    #[error("Cinemeta's answer could not be read")]
    Undecodable,
}

impl From<reqwest::Error> for CinemetaError {
    fn from(e: reqwest::Error) -> Self {
        Self::Unavailable(e.without_url().to_string())
    }
}

/// A client of Cinemeta's two addresses, paced as the TMDB client is ([`PacedRequests`]) and with
/// a smaller budget of retries ([`CINEMETA_RETRIES`]).
pub struct CinemetaClient {
    client: Client,
    /// The root of the records: [`CINEMETA_META_BASE`], or a loopback server in tests.
    meta_base: Url,
    /// The root of the search: [`CINEMETA_CATALOGUE_BASE`], or a loopback server in tests.
    catalogue_base: Url,
    requests: PacedRequests,
}

impl CinemetaClient {
    /// A client of the real service. The error is an HTTP client that cannot be built.
    pub fn new() -> Result<Self, AppError> {
        Self::at(CINEMETA_META_BASE, CINEMETA_CATALOGUE_BASE)
    }

    fn at(meta_base: &str, catalogue_base: &str) -> Result<Self, AppError> {
        let root = |base: &str| {
            Url::parse(base)
                .map_err(|e| AppError::Config(format!("A Cinemeta address is not valid: {e}")))
        };
        // Redirects are followed, as reqwest does by default: the search answers with one.
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| AppError::Config(format!("Failed to build Cinemeta HTTP client: {e}")))?;
        Ok(Self {
            client,
            meta_base: root(meta_base)?,
            catalogue_base: root(catalogue_base)?,
            requests: PacedRequests::new("Cinemeta", CINEMETA_RETRIES),
        })
    }

    /// A client whose requests go to `meta` and `catalogue` (loopback test servers) instead of
    /// Cinemeta.
    #[cfg(test)]
    pub(crate) fn with_base_urls(meta: &str, catalogue: &str) -> Self {
        Self::at(meta, catalogue).unwrap()
    }

    /// A client for unit tests that must never reach Cinemeta: a loopback server answers every
    /// request `404` at once, as Cinemeta answers for a title it does not have.
    #[cfg(test)]
    pub(crate) async fn offline() -> Self {
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        Self::with_base_urls(&server.base_url, &server.base_url)
    }

    /// Where this client sends its requests: the records and the search.
    #[cfg(test)]
    pub(crate) fn addresses(&self) -> [&str; 2] {
        [self.meta_base.as_str(), self.catalogue_base.as_str()]
    }

    /// The show `imdb_id` (`tt…`) with its episodes. `Ok(None)` when Cinemeta has no such show,
    /// and, without a request, for a malformed id. A record with no list of episodes, or with
    /// one in which no episode can be read, is [`CinemetaError::Undecodable`], so that a changed
    /// answer never passes for a show whose episodes are gone; an empty list is a show with none.
    pub async fn show(&self, imdb_id: &str) -> Result<Option<CinemetaShow>, CinemetaError> {
        let Some(record) = self.record(MediaKind::Series, imdb_id).await? else {
            return Ok(None);
        };
        let videos = record
            .get("videos")
            .and_then(Value::as_array)
            .ok_or(CinemetaError::Undecodable)?;
        let episodes: Vec<CinemetaEpisode> = videos.iter().filter_map(parse_video).collect();
        if episodes.is_empty() && !videos.is_empty() {
            return Err(CinemetaError::Undecodable);
        }
        Ok(Some(CinemetaShow {
            tmdb_id: parse_tmdb_id(&record),
            episodes,
        }))
    }

    /// The IMDb ids a search of the catalogue for `name` gives, in the answer's order, with a
    /// result that has none passed over. A result names no TMDB id, so [`Self::tmdb_id`] says
    /// which title each is. A 404 is a search that found nothing.
    pub async fn search(&self, kind: MediaKind, name: &str) -> Result<Vec<String>, CinemetaError> {
        let file = format!("search={name}.json");
        let url = address(
            &self.catalogue_base,
            &["catalog", path_of(kind), "top", &file],
        );
        let Some(answer) = self.get(url).await? else {
            return Ok(Vec::new());
        };
        let results = answer
            .get("metas")
            .and_then(Value::as_array)
            .ok_or(CinemetaError::Undecodable)?;
        Ok(results
            .iter()
            .filter_map(|result| result.get("id")?.as_str())
            .filter(|id| is_well_formed_imdb_id(id))
            .map(String::from)
            .collect())
    }

    /// TMDB's id of the title `imdb_id` (`tt…`), from its record. `Ok(None)` when the record names
    /// none, when Cinemeta has no such title, and, without a request, for a malformed id.
    pub async fn tmdb_id(
        &self,
        kind: MediaKind,
        imdb_id: &str,
    ) -> Result<Option<u64>, CinemetaError> {
        let record = self.record(kind, imdb_id).await?;
        Ok(record.as_ref().and_then(parse_tmdb_id))
    }

    /// The record (`meta`) of the title `imdb_id`, or `None` for a 404 or a malformed id, for
    /// which nothing is sent.
    async fn record(&self, kind: MediaKind, imdb_id: &str) -> Result<Option<Value>, CinemetaError> {
        if !is_well_formed_imdb_id(imdb_id) {
            debug!("cinemeta: skipping malformed IMDB id {imdb_id:?} (expected `tt<digits>`)");
            return Ok(None);
        }
        let file = format!("{imdb_id}.json");
        let url = address(&self.meta_base, &["meta", path_of(kind), &file]);
        let Some(mut answer) = self.get(url).await? else {
            return Ok(None);
        };
        match answer.get_mut("meta").map(Value::take) {
            Some(record) if record.is_object() => Ok(Some(record)),
            _ => Err(CinemetaError::Undecodable),
        }
    }

    /// The JSON at `url`, or `None` for a 404.
    async fn get(&self, url: Url) -> Result<Option<Value>, CinemetaError> {
        let (response, _) = self.requests.send(|| self.client.get(url.clone())).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = read_up_to(response.error_for_status()?, MAX_ANSWER_BYTES)
            .await?
            .ok_or(CinemetaError::Undecodable)?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| CinemetaError::Undecodable)
    }
}

/// The part of an address that names the kind.
fn path_of(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Series => "series",
    }
}

/// `base` with `segments` as its path, each percent-encoded, so that a name holding a `/` or a `?`
/// stays one segment.
fn address(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    // Only an address that cannot have a path, such as `mailto:`, gives an error here.
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty().extend(segments);
    }
    url
}

/// A whole number, as Cinemeta gives it: a JSON number, or one written as a string.
fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// The `moviedb_id` of a record or of a video: TMDB's id, which is never 0.
fn parse_tmdb_id(v: &Value) -> Option<u64> {
    number(v.get("moviedb_id")?).filter(|id| *id > 0)
}

/// One of a show's videos. Its number is `episode`, else `number`; `None` with neither, with
/// episode 0, and with no season.
fn parse_video(video: &Value) -> Option<CinemetaEpisode> {
    let field = |key: &str| u32::try_from(number(video.get(key)?)?).ok();
    Some(CinemetaEpisode {
        season: field("season")?,
        episode: field("episode")
            .or_else(|| field("number"))
            .filter(|episode| *episode > 0)?,
        tmdb_episode_id: parse_tmdb_id(video),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_loopback::routes::{spawn, Reply, Server};
    use crate::test_loopback::{serve, Step};
    use std::time::Duration;

    const SHOW: &str = "/meta/series/tt6468322.json";

    async fn serving(target: &str, reply: Reply) -> (CinemetaClient, Server) {
        let server = spawn(vec![(target, reply)]).await;
        let client = CinemetaClient::with_base_urls(&server.base_url, &server.base_url);
        (client, server)
    }

    fn episode(season: u32, episode: u32, tmdb_episode_id: Option<u64>) -> CinemetaEpisode {
        CinemetaEpisode {
            season,
            episode,
            tmdb_episode_id,
        }
    }

    /// The client the service starts with asks Cinemeta. No other unit test builds one, since
    /// `AppState::build` makes a loopback client in them. Nothing is sent.
    #[test]
    fn a_new_client_asks_the_real_service() {
        assert_eq!(
            CinemetaClient::new().unwrap().addresses(),
            [
                "https://cinemeta-live.strem.io/",
                "https://v3-cinemeta.strem.io/"
            ]
        );
    }

    #[tokio::test]
    async fn show_reads_each_episode_with_its_tmdb_id() {
        let body = serde_json::json!({"meta": {"name": "Money Heist", "moviedb_id": 71446, "videos": [
            {"season": 3, "episode": 1, "number": 1, "moviedb_id": 1782115, "id": "tt6468322:3:1"},
            {"season": 1, "episode": 2, "number": 2, "moviedb_id": null, "id": "tt6468322:1:2"},
        ]}});
        let (client, server) = serving(SHOW, Reply::json(&body.to_string())).await;
        assert_eq!(
            client.show("tt6468322").await,
            Ok(Some(CinemetaShow {
                tmdb_id: Some(71446),
                episodes: vec![episode(3, 1, Some(1782115)), episode(1, 2, None)],
            }))
        );
        assert_eq!(server.requests(), [SHOW]);
    }

    /// A number may come as a string, and a video that cannot be read costs no other: the episode
    /// number is `episode`, else `number`, and a video with neither, with episode 0 or with no
    /// season is left out. A special keeps its season 0, and a TMDB id of 0 is none.
    #[tokio::test]
    async fn an_odd_video_costs_no_other() {
        let body = serde_json::json!({"meta": {"moviedb_id": "71446", "videos": [
            {"season": "1", "episode": "1", "moviedb_id": "11"},
            {"season": 1, "episode": null, "number": 2, "moviedb_id": 12},
            {"season": 1, "number": 3, "moviedb_id": "soon"},
            {"season": 0, "episode": 1, "moviedb_id": 0},
            {"season": 1, "moviedb_id": 13},
            {"season": 1, "episode": 0, "number": 4, "moviedb_id": 14},
            {"episode": 5, "moviedb_id": 15},
            {"season": -1, "episode": 6},
            "a video",
            null,
            {"season": 2, "episode": 1, "moviedb_id": 21},
        ]}});
        let (client, _server) = serving(SHOW, Reply::json(&body.to_string())).await;
        assert_eq!(
            client.show("tt6468322").await,
            Ok(Some(CinemetaShow {
                tmdb_id: Some(71446),
                episodes: vec![
                    episode(1, 1, Some(11)),
                    episode(1, 2, Some(12)),
                    episode(1, 3, None),
                    episode(0, 1, None),
                    episode(2, 1, Some(21)),
                ],
            }))
        );
    }

    #[tokio::test]
    async fn show_gives_none_for_a_404() {
        let client = CinemetaClient::offline().await;
        assert_eq!(client.show("tt6468322").await, Ok(None));
        assert_eq!(
            client.tmdb_id(MediaKind::Series, "tt6468322").await,
            Ok(None)
        );
        assert_eq!(client.search(MediaKind::Series, "Dark").await, Ok(vec![]));
    }

    /// A show's answer says nothing of its numbering when it holds no record, no list of episodes,
    /// or a list in which no video can be read.
    #[tokio::test]
    async fn an_answer_that_does_not_decode_is_undecodable() {
        for body in [
            "<html>busy</html>",
            "",
            "[]",
            "{}",
            r#"{"meta": null}"#,
            r#"{"meta": []}"#,
            r#"{"meta": {"moviedb_id": 71446}}"#,
            r#"{"meta": {"moviedb_id": 71446, "videos": "none"}}"#,
            r#"{"meta": {"moviedb_id": 71446, "videos": [{"s": 1, "e": 1}, {"s": 1, "e": 2}]}}"#,
        ] {
            let (client, server) = serving(SHOW, Reply::json(body)).await;
            assert_eq!(
                client.show("tt6468322").await,
                Err(CinemetaError::Undecodable),
                "{body}"
            );
            assert_eq!(server.requests().len(), 1, "{body}: not asked again");
        }
        // A show announced with no episode yet has an empty list.
        let (client, _server) = serving(SHOW, Reply::json(r#"{"meta": {"videos": []}}"#)).await;
        assert_eq!(
            client.show("tt6468322").await,
            Ok(Some(CinemetaShow {
                tmdb_id: None,
                episodes: vec![],
            }))
        );
        let (client, _server) = serving(
            "/catalog/movie/top/search=Dune.json",
            Reply::json(r#"{"metas": null}"#),
        )
        .await;
        assert_eq!(
            client.search(MediaKind::Movie, "Dune").await,
            Err(CinemetaError::Undecodable)
        );
    }

    /// An answer of exactly the limit is read, and one a byte larger is refused.
    #[tokio::test]
    async fn an_answer_over_the_limit_is_undecodable() {
        let body = |len: usize| {
            let meta = r#"{"meta": {"videos": []}}"#;
            format!("{meta}{}", " ".repeat(len - meta.len()))
        };
        let (client, _server) = serving(SHOW, Reply::json(&body(MAX_ANSWER_BYTES))).await;
        assert!(client.show("tt6468322").await.unwrap().is_some());
        let (client, _server) = serving(SHOW, Reply::json(&body(MAX_ANSWER_BYTES + 1))).await;
        assert_eq!(
            client.show("tt6468322").await,
            Err(CinemetaError::Undecodable)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_5xx_is_retried_and_then_unavailable() {
        for status in [503, 500] {
            let (client, server) = serving(SHOW, Reply::status(status)).await;
            let Err(CinemetaError::Unavailable(why)) = client.show("tt6468322").await else {
                panic!("{status}: not unavailable");
            };
            assert_eq!(server.hits(SHOW), 3, "{status}");
            assert!(why.contains(&status.to_string()), "{why}");
            assert!(
                !why.contains("127.0.0.1") && !why.contains("tt6468322"),
                "{why}"
            );
        }
    }

    /// A refusal other than a 404 says nothing of the show, and asking again would not change it.
    #[tokio::test]
    async fn a_refusal_is_unavailable_at_once() {
        let (client, server) = serving(SHOW, Reply::status(403)).await;
        let Err(CinemetaError::Unavailable(why)) = client.show("tt6468322").await else {
            panic!("not unavailable");
        };
        assert_eq!(server.hits(SHOW), 1);
        assert!(
            !why.contains("127.0.0.1") && !why.contains("tt6468322"),
            "{why}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_429_waits_as_retry_after_says() {
        let throttled = crate::test_loopback::Reply::json(429, "").header("Retry-After", "7");
        let server = serve(
            vec![
                Step::Reply(throttled),
                Step::json(200, r#"{"meta": {"moviedb_id": 71446}}"#),
            ],
            None,
        )
        .await;
        let client = CinemetaClient::with_base_urls(&server.base, &server.base);
        let asked = tokio::time::Instant::now();
        assert_eq!(
            client.tmdb_id(MediaKind::Series, "tt6468322").await,
            Ok(Some(71446))
        );
        let waited = asked.elapsed();
        assert!(
            (Duration::from_secs(7)..Duration::from_secs(8)).contains(&waited),
            "{waited:?}"
        );
        assert_eq!(server.heads().len(), 2);
    }

    /// Cinemeta is waited for up to 30 seconds at its word. When it asks for longer, the call ends
    /// at once, so that no job is held up by it.
    #[tokio::test(start_paused = true)]
    async fn a_retry_after_over_30_seconds_is_unavailable_at_once() {
        for status in [429, 503] {
            let reply = Reply::status(status).header("Retry-After", "31");
            let (client, server) = serving(SHOW, reply).await;
            let asked = tokio::time::Instant::now();
            let Err(CinemetaError::Unavailable(why)) = client.show("tt6468322").await else {
                panic!("{status}: not unavailable");
            };
            assert!(why.contains(&status.to_string()), "{why}");
            assert_eq!(server.hits(SHOW), 1, "{status}");
            let waited = asked.elapsed();
            assert!(waited < Duration::from_secs(1), "{status}: {waited:?}");
        }

        let (client, server) = serving(SHOW, Reply::status(429).header("Retry-After", "30")).await;
        let asked = tokio::time::Instant::now();
        assert!(client.show("tt6468322").await.is_err());
        assert_eq!(server.hits(SHOW), 3);
        let waited = asked.elapsed();
        assert!(
            (Duration::from_secs(60)..Duration::from_secs(61)).contains(&waited),
            "{waited:?}"
        );
    }

    /// The name is one path segment, whatever it holds, and the ids come in the answer's order. A
    /// row with no IMDb id is passed over.
    #[tokio::test]
    async fn search_encodes_the_name() {
        let target = "/catalog/series/top/search=%C2%BFQu%C3%A9%3F%20A%2FB.json";
        let body = serde_json::json!({"metas": [
            {"id": "tt0000003", "name": "C"},
            {"id": "kitsu:1"},
            {"name": "no id"},
            {"id": "tt0000001"},
        ]});
        let (client, server) = serving(target, Reply::json(&body.to_string())).await;
        assert_eq!(
            client.search(MediaKind::Series, "¿Qué? A/B").await,
            Ok(vec!["tt0000003".to_string(), "tt0000001".to_string()])
        );
        assert_eq!(server.requests(), [target]);
    }

    /// Cinemeta answers a search with a redirect to where the results are.
    #[tokio::test]
    async fn a_search_follows_a_redirect() {
        let server = spawn(vec![
            (
                "/catalog/movie/top/search=Dune.json",
                Reply::status(307).header("Location", "/elsewhere/Dune.json"),
            ),
            (
                "/elsewhere/Dune.json",
                Reply::json(r#"{"metas": [{"id": "tt1160419"}]}"#),
            ),
        ])
        .await;
        let client = CinemetaClient::with_base_urls("http://127.0.0.1:9", &server.base_url);
        assert_eq!(
            client.search(MediaKind::Movie, "Dune").await,
            Ok(vec!["tt1160419".to_string()])
        );
    }

    /// A record's TMDB id, for a film or a show, needs no list of episodes.
    #[tokio::test]
    async fn tmdb_id_reads_a_films_or_a_shows_record() {
        let server = spawn(vec![
            (
                "/meta/movie/tt1160419.json",
                Reply::json(r#"{"meta": {"name": "Dune", "moviedb_id": 438631}}"#),
            ),
            (
                "/meta/series/tt0903747.json",
                Reply::json(r#"{"meta": {"name": "Breaking Bad", "moviedb_id": 1396}}"#),
            ),
            (
                "/meta/movie/tt0000002.json",
                Reply::json(r#"{"meta": {"name": "Obscure", "moviedb_id": null}}"#),
            ),
        ])
        .await;
        let client = CinemetaClient::with_base_urls(&server.base_url, "http://127.0.0.1:9");
        for (kind, imdb_id, expected) in [
            (MediaKind::Movie, "tt1160419", Some(438631)),
            (MediaKind::Series, "tt0903747", Some(1396)),
            (MediaKind::Movie, "tt0000002", None),
        ] {
            assert_eq!(
                client.tmdb_id(kind, imdb_id).await,
                Ok(expected),
                "{imdb_id}"
            );
        }
    }

    #[tokio::test]
    async fn a_malformed_imdb_id_makes_no_request() {
        let server = spawn(Vec::new()).await;
        let client = CinemetaClient::with_base_urls(&server.base_url, &server.base_url);
        for id in ["", "tt", "6468322", "tt12a", "tt1/../../x", "tt1?x=1"] {
            assert_eq!(client.show(id).await, Ok(None), "{id}");
            assert_eq!(client.tmdb_id(MediaKind::Movie, id).await, Ok(None), "{id}");
        }
        assert!(server.requests().is_empty(), "{:?}", server.requests());
    }
}
