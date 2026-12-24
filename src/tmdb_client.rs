use crate::error::AppError;
use crate::ratelimit::MAX_RETRY_AFTER_SECS;
use rand::RngExt;
use reqwest::{Client, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, error, warn};

/// Deserialize a possibly-null/absent/mistyped field to its `Default` (TMDB occasionally sends
/// `popularity: null`; a plain `#[serde(default)]` covers a MISSING key but NOT a present `null`,
/// which would otherwise fail the whole response decode).
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<T>(value).unwrap_or_default())
}

#[derive(Debug, Deserialize, Clone)]
pub struct TmdbSearchResult {
    // `u64` to match every other TMDB id in the codebase (`find_by_imdb`/`details`/`show_status`/
    // the store/acquire layer all key on `tmdb_id: u64`); a `u32` here was a latent narrowing
    // footgun at the identification boundary even though real TMDB ids sit far below `u32::MAX`.
    pub id: u64,
    // `default` so a result missing BOTH `title` and `name` decodes with an empty title (scored 0
    // and harmlessly ignored) instead of failing the whole result page (losing every other result).
    #[serde(default, alias = "name")]
    pub title: String,
    // `alias = "original_name"` catches the TV variant; the field name already matches the movie key
    // `original_title`, so no self-alias is needed.
    #[serde(alias = "original_name")]
    pub original_title: Option<String>,
    #[serde(alias = "first_air_date")]
    pub release_date: Option<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    pub popularity: f64,
    pub vote_average: Option<f64>,
    pub vote_count: Option<u32>,
    pub poster_path: Option<String>,
    pub overview: Option<String>,
}

/// Deserialize the results array LENIENTLY: parse each element independently and DROP any that fail
/// (a row missing `id`, or with a malformed `vote_count`/`vote_average`) rather than failing the
/// whole page. `title`/`popularity` were already field-hardened so one bad element can't sink the
/// page; this extends that to `id`/`vote_*` at ROW granularity — losing one row is far cheaper than
/// losing every other (valid) result and failing an identification that a good match on the page
/// would have satisfied.
fn deserialize_lenient_results<'de, D>(deserializer: D) -> Result<Vec<TmdbSearchResult>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let rows = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(rows
        .into_iter()
        .filter_map(|v| serde_json::from_value::<TmdbSearchResult>(v).ok())
        .collect())
}

#[derive(Debug, Deserialize)]
struct TmdbResponse {
    #[serde(default, deserialize_with = "deserialize_lenient_results")]
    pub results: Vec<TmdbSearchResult>,
    #[serde(default, deserialize_with = "null_to_default")]
    pub total_pages: u32,
    #[serde(default, deserialize_with = "null_to_default")]
    pub total_results: u64,
}

/// One page of TMDB's answer to a search: its titles, in TMDB's order, and how much there is in
/// all. TMDB answers 20 titles a page. An answer that gives no totals counts as 0 pages and 0
/// titles, so no further page is known of.
#[derive(Debug, Clone, Default)]
pub struct SearchPage {
    pub results: Vec<TmdbSearchResult>,
    /// How many pages TMDB has of this search.
    pub total_pages: u32,
    /// How many titles match, over every page.
    pub total_results: u64,
}

/// The outcome of a TMDB search. `Results` (possibly empty) is a genuine answer — an empty vec is a
/// real "no such title on TMDB". `Unavailable` means the request itself failed: a transport error,
/// a 429 or a 5xx after the retry budget (a TMDB outage), another 4xx at once (e.g. a rejected API
/// key), or a body that doesn't decode. That is NOT the same as "no match": `identify_name`
/// short-circuits its multi-stage fallback ladder on `Unavailable` so a single
/// unidentifiable-during-outage torrent doesn't re-issue a full ~2.5-min retry cycle per stage
/// (~10 min total), and makes no pick from what the other searches returned. Without the
/// distinction every stage sees "empty" and retries the whole outage.
#[derive(Debug)]
pub enum SearchOutcome {
    Results(Vec<TmdbSearchResult>),
    Unavailable,
}

impl SearchOutcome {
    /// Extract the results, setting `*unavailable = true` when the search FAILED (so the caller can
    /// stop issuing further doomed fallback searches). A failure yields an empty result set.
    pub fn into_results(self, unavailable: &mut bool) -> Vec<TmdbSearchResult> {
        match self {
            SearchOutcome::Results(v) => v,
            SearchOutcome::Unavailable => {
                *unavailable = true;
                Vec::new()
            }
        }
    }
}

tokio::task_local! {
    /// Set by [`TmdbClient::search`] when a search FAILED, inside a [`track_search_failures`] scope.
    static SEARCH_FAILED: std::cell::Cell<bool>;
}

/// Run `fut`, also reporting whether any TMDB search inside it FAILED (the request itself: a
/// transport error, a 5xx after the retry budget, or a 4xx), as opposed to a genuine empty result.
/// `identification::identify_torrent` returns the same name-derived fallback (`external_id: None`)
/// for both, so this is how the scan loop tells "TMDB has no such title" (cache it) from "TMDB could
/// not be reached" (identify it again later). Scoped to `fut`'s own polls, so a search failing in
/// another job never counts.
pub async fn track_search_failures<F: std::future::Future>(fut: F) -> (F::Output, bool) {
    SEARCH_FAILED
        .scope(std::cell::Cell::new(false), async move {
            let out = fut.await;
            (out, SEARCH_FAILED.with(|failed| failed.get()))
        })
        .await
}

/// A well-formed IMDB id: `tt` followed by ≥1 ASCII digit (e.g. `tt0111161`). Guards `find_by_imdb`
/// and the scraper's addon URL so a malformed/hostile value can't be interpolated into a request
/// path (unlike the numeric `tmdb_id` paths, which can't carry a URL-reserved char).
pub(crate) fn is_well_formed_imdb_id(id: &str) -> bool {
    matches!(id.strip_prefix("tt"), Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a TMDB request error is PERMANENT for that request: a per-request verdict such as an
/// unknown id (a 4xx other than 401, 403 and 429). Everything else is transient and worth retrying
/// later: a 429, a 5xx after the retry budget, a transport error, and a rejected key (401/403),
/// which fails every request alike and clears once `TMDB_API_KEY` is fixed, so it says nothing
/// about the title (identification likewise treats it as no verdict).
pub(crate) fn error_is_permanent(e: &reqwest::Error) -> bool {
    use reqwest::StatusCode;
    e.status().is_some_and(|s| {
        s.is_client_error()
            && !matches!(
                s,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            )
    })
}

/// Minimum interval between a client's requests ([`PacedRequests`]). TMDB allows ~40 req/s, so
/// 100ms is conservative; Cinemeta publishes no limit.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(100);

/// The TMDB v3 API root every request is built on.
const TMDB_API_BASE: &str = "https://api.themoviedb.org/3";

/// The host TMDB serves poster images from; a CDN apart from the API.
const TMDB_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";

/// Why [`TmdbClient::poster`] gave no image.
#[derive(Debug, thiserror::Error)]
pub enum PosterError {
    /// The request was refused before it was sent, or failed, or the host answered an error.
    #[error("the poster request failed: {0}")]
    Request(#[from] reqwest::Error),
    /// The image is larger than [`MAX_POSTER_BYTES`].
    #[error("the poster is too large")]
    TooLarge,
}

/// The largest poster [`TmdbClient::poster`] accepts, in bytes.
pub(crate) const MAX_POSTER_BYTES: usize = 2 * 1024 * 1024;

/// The body of `response`, or `None` when it is larger than `limit` bytes: refused on its
/// `Content-Length` when it has one, and otherwise as soon as the body passes the limit, without
/// reading the rest.
pub(crate) async fn read_up_to(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Option<Vec<u8>>, reqwest::Error> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Ok(None);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// What the UI shows of a title, from one TMDB request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleCard {
    pub title: String,
    pub year: Option<String>,
    /// `None` for a movie.
    pub status: Option<ShowStatus>,
    pub overview: String,
    pub poster_path: Option<String>,
    pub imdb_id: Option<String>,
    /// Regular episodes (seasons above 0) a show lists; `None` for a movie.
    pub episode_count: Option<u32>,
    /// Of those, the ones that have aired, by `last_episode_to_air`; `None` for a movie, for a show
    /// that lists no seasons, and for one whose last episode cannot be read.
    pub aired_episode_count: Option<u32>,
    /// The season of the last episode to air, by the same `last_episode_to_air`; `None` for a
    /// movie, for a show that lists no seasons, for one whose last episode cannot be read or was a
    /// special, and for one whose last episode is in a season TMDB does not list or lists with no
    /// episode count.
    pub last_season: Option<LastSeason>,
    /// A show's next episode, when TMDB lists one with a date; `None` for a movie.
    pub next_episode: Option<NextEpisode>,
    /// The YouTube id of the title's trailer, when TMDB lists one.
    pub trailer_key: Option<String>,
    /// The collection a film is in; `None` for a show.
    pub collection: Option<CollectionRef>,
}

/// The collection a film is in, from its `belongs_to_collection`. It is stored in a title record
/// (`titles::TitleRecord`), so its fields follow the rule on stored types in `store.rs`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CollectionRef {
    pub id: u64,
    /// Never blank.
    pub name: String,
}

/// A collection as TMDB lists it now.
#[derive(Debug, Clone)]
pub struct Collection {
    pub id: u64,
    /// Empty when TMDB gives none.
    pub name: String,
    pub overview: String,
    pub poster_path: Option<String>,
    /// In order of release, those with no date last.
    pub films: Vec<TmdbSearchResult>,
}

/// A collection a search found. TMDB's search does not say how many films it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionFound {
    pub id: u64,
    pub name: String,
    pub poster_path: Option<String>,
}

/// A show's next episode, from TMDB's `next_episode_to_air`. It is stored in a title record
/// (`titles::TitleRecord`), so its fields follow the rule on stored types in `store.rs`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NextEpisode {
    pub season: u32,
    pub episode: u32,
    /// The day it airs, `YYYY-MM-DD` as TMDB gives it, checked to be a real date.
    pub air_date: String,
}

/// The season of a show's last episode to air, from `last_episode_to_air`. It is stored in a
/// title record (`titles::TitleRecord`), so its fields follow the rule on stored types in
/// `store.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LastSeason {
    /// The season, above 0; 0 when no regular episode has aired.
    pub season: u32,
    /// Whether TMDB lists more episodes of that season than have aired. False for season 0.
    pub more_to_air: bool,
    /// Whether TMDB's list of seasons holds the season after it, with episodes or not. False in a
    /// record written before the field.
    #[serde(default)]
    pub next_season_listed: bool,
}

/// The error a request returns while the client has no key: a 401, as TMDB answers a rejected
/// key, which every caller already reads as no verdict on the title ([`error_is_permanent`]).
fn no_key() -> reqwest::Error {
    crate::provider::synthetic_status_error(
        reqwest::StatusCode::UNAUTHORIZED,
        b"no TMDB key is set",
    )
}

/// `key`, or `None` when it is unset or blank.
fn usable_key(key: Option<String>) -> Option<String> {
    key.filter(|k| !k.trim().is_empty())
}

pub struct TmdbClient {
    client: Client,
    /// The image root (no trailing `/`): [`TMDB_IMAGE_BASE`], or a loopback server in tests.
    image_base: String,
    /// `TMDB_API_KEY`, which [`TmdbClient::set_api_key`] replaces; `None` while none is set. A
    /// request reads it once, as it starts, and the lock is never held across an `.await`.
    api_key: std::sync::RwLock<Option<String>>,
    /// The API root (no trailing `/`): [`TMDB_API_BASE`], or a loopback server in tests.
    base_url: String,
    requests: PacedRequests,
    /// How many requests failed for having no key, for the tests that check no job asked TMDB.
    #[cfg(test)]
    refused: std::sync::atomic::AtomicUsize,
}

impl TmdbClient {
    /// Construct a TMDB client with `api_key`, or with no key when it is blank. Returns a
    /// configuration error (rather than panicking) if the HTTP client cannot be built, matching
    /// `RealDebridClient::new`/`TorBoxClient::new`.
    pub fn new(api_key: String) -> Result<Self, AppError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| AppError::Config(format!("Failed to build TMDB HTTP client: {}", e)))?;
        Ok(Self {
            client,
            api_key: std::sync::RwLock::new(usable_key(Some(api_key))),
            base_url: TMDB_API_BASE.to_string(),
            image_base: TMDB_IMAGE_BASE.to_string(),
            requests: PacedRequests::new("TMDB", TMDB_RETRIES),
            #[cfg(test)]
            refused: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Replace the key in place, keeping the client and its pacing. `None`, or a blank key, leaves
    /// the client with none: every request that needs one then fails at once, without a request
    /// ([`no_key`]). A request already in flight finishes with the key it started with. Nothing
    /// about the key is logged.
    pub fn set_api_key(&self, key: Option<String>) {
        *self
            .api_key
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = usable_key(key);
    }

    /// Whether a key is set.
    pub fn has_api_key(&self) -> bool {
        self.api_key().is_some()
    }

    fn api_key(&self) -> Option<String> {
        self.api_key
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How many requests failed for having no key.
    #[cfg(test)]
    pub(crate) fn refused_requests(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A client whose requests go to `base_url` (e.g. a loopback test server) instead of TMDB, so
    /// unit tests never reach the real API.
    #[cfg(test)]
    pub(crate) fn with_base_url(api_key: String, base_url: String) -> Result<Self, AppError> {
        let mut client = Self::new(api_key)?;
        client.base_url = base_url.trim_end_matches('/').to_string();
        Ok(client)
    }

    /// A client for unit tests that must never reach TMDB: every request goes to a loopback server
    /// that answers `404` at once (a client error, so nothing is retried or slept on).
    #[cfg(test)]
    pub(crate) async fn offline() -> Self {
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        Self::with_base_url("k".into(), server.base_url).unwrap()
    }

    /// This client with its image host at `base`, so a test serves posters from loopback.
    #[cfg(test)]
    pub(crate) fn with_image_base(mut self, base: String) -> Self {
        self.image_base = base.trim_end_matches('/').to_string();
        self
    }

    /// Where this client sends its requests: the API root and the image host. A test reads them
    /// before it sends anything.
    #[cfg(test)]
    pub(crate) fn addresses(&self) -> [&str; 2] {
        [&self.base_url, &self.image_base]
    }

    /// Whether TMDB accepts the key: `GET /authentication`, the request TMDB documents for
    /// testing a key, which changes nothing. `Ok` when it answers 2xx; a rejected key is the
    /// error's 401. With no key it fails at once, as every request does ([`no_key`]).
    pub(crate) async fn check_key(&self) -> Result<(), reqwest::Error> {
        let url = format!("{}/authentication", self.base_url);
        self.fetch_with_retry::<serde_json::Value>(|key| {
            self.client.get(&url).query(&[("api_key", key)])
        })
        .await
        .map(|_| ())
    }

    pub async fn search_movie(&self, query: &str, year: Option<&str>) -> SearchOutcome {
        self.search_page(crate::vfs::MediaType::Movie, query, year, 1)
            .await
            .map_or(SearchOutcome::Unavailable, |page| {
                SearchOutcome::Results(page.results)
            })
    }

    pub async fn search_tv(&self, query: &str, year: Option<&str>) -> SearchOutcome {
        self.search_page(crate::vfs::MediaType::Show, query, year, 1)
            .await
            .map_or(SearchOutcome::Unavailable, |page| {
                SearchOutcome::Results(page.results)
            })
    }

    /// Page `page` of a search for films or shows, with `year` in the kind's own year filter
    /// (`primary_release_year` for a film, `first_air_date_year` for a show), and TMDB's totals.
    /// The first page is asked for with no page number, as TMDB numbers from 1. `None` when the
    /// request failed, as [`SearchOutcome::Unavailable`] is.
    pub async fn search_page(
        &self,
        kind: crate::vfs::MediaType,
        query: &str,
        year: Option<&str>,
        page: u32,
    ) -> Option<SearchPage> {
        let (path, year_filter) = match kind {
            crate::vfs::MediaType::Movie => ("movie", "primary_release_year"),
            crate::vfs::MediaType::Show => ("tv", "first_air_date_year"),
        };
        let url = format!("{}/search/{path}", self.base_url);
        let mut params = vec![("query", query.to_string())];
        if let Some(year) = year {
            params.push((year_filter, year.to_string()));
        }
        if page > 1 {
            params.push(("page", page.to_string()));
        }
        self.search(&url, params).await
    }

    /// A search at `url` with `params`, the key sent first.
    async fn search(&self, url: &str, params: Vec<(&str, String)>) -> Option<SearchPage> {
        match self
            .fetch_with_retry::<TmdbResponse>(|key| {
                self.client
                    .get(url)
                    .query(&[("api_key", key)])
                    .query(&params)
            })
            .await
        {
            Ok(resp) => Some(SearchPage {
                results: resp.results,
                total_pages: resp.total_pages,
                total_results: resp.total_results,
            }),
            Err(e) => {
                // A failed request is NOT "no match" — surface it as `Unavailable` so `identify_name`
                // stops issuing further doomed fallback searches during a TMDB outage, and flag it to
                // a `track_search_failures` caller (outside one, there is nothing to flag).
                error!("TMDB search failed: {}", e.without_url());
                let _ = SEARCH_FAILED.try_with(|failed| failed.set(true));
                None
            }
        }
    }

    /// Resolve an IMDB id (`tt…`) to (tmdb_id, kind) via TMDB /find.
    pub async fn find_by_imdb(
        &self,
        imdb_id: &str,
    ) -> Result<Option<(u64, crate::vfs::MediaType)>, reqwest::Error> {
        Ok(self
            .find(imdb_id)
            .await?
            .and_then(|v| parse_find_response(&v)))
    }

    /// The film or show TMDB's find gives for an IMDB id (`tt…`), as a search would give it: its
    /// id, name, date, poster and overview, which draw a card with no other request. A film wins
    /// over a show, as in [`Self::find_by_imdb`]. The id of an episode or of a season, which TMDB's
    /// find answers with the id of its show (`show_id`), gives that show, read with one request
    /// more ([`Self::show_as_result`]), and a show TMDB refuses for good (a 4xx such as a 404,
    /// [`error_is_permanent`]) gives none. `Ok(None)` when TMDB knows no title for the id, and,
    /// without a request, when the id is malformed.
    pub async fn find_title_by_imdb(
        &self,
        imdb_id: &str,
    ) -> Result<Option<(crate::vfs::MediaType, TmdbSearchResult)>, reqwest::Error> {
        let Some(found) = self.find(imdb_id).await? else {
            return Ok(None);
        };
        if let Some(title) = parse_find_title(&found) {
            return Ok(Some(title));
        }
        let Some(show) = parse_find_show_of_a_part(&found) else {
            return Ok(None);
        };
        match self.show_as_result(show).await {
            Ok(result) => Ok(Some((crate::vfs::MediaType::Show, result))),
            Err(e) if error_is_permanent(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The show `tmdb_id`, from `/tv/{id}`, as a search would give it.
    async fn show_as_result(&self, tmdb_id: u64) -> Result<TmdbSearchResult, reqwest::Error> {
        let url = format!("{}/tv/{}", self.base_url, tmdb_id);
        self.fetch_with_retry::<TmdbSearchResult>(|key| {
            self.client.get(&url).query(&[("api_key", key)])
        })
        .await
    }

    /// TMDB's `/find` answer for an IMDB id, or `Ok(None)` without a request for a malformed one.
    async fn find(&self, imdb_id: &str) -> Result<Option<serde_json::Value>, reqwest::Error> {
        // Refuse a malformed id rather than interpolate it into the path: TMDB /find is IMDB-keyed
        // (`tt<digits>`), so a non-conforming value can only produce a failed request anyway.
        if !is_well_formed_imdb_id(imdb_id) {
            debug!(
                "find_by_imdb: skipping malformed IMDB id {:?} (expected `tt<digits>`)",
                imdb_id
            );
            return Ok(None);
        }
        let url = format!("{}/find/{}", self.base_url, imdb_id);
        self.fetch_with_retry::<serde_json::Value>(|key| {
            self.client
                .get(&url)
                .query(&[("api_key", key), ("external_source", "imdb_id")])
        })
        .await
        .map(Some)
    }

    /// Fetch a title's [`TitleDetails`] (title, year, original + spoken languages) for a TMDB id.
    pub async fn details(
        &self,
        tmdb_id: u64,
        kind: crate::vfs::MediaType,
    ) -> Result<TitleDetails, reqwest::Error> {
        let path = match kind {
            crate::vfs::MediaType::Movie => "movie",
            crate::vfs::MediaType::Show => "tv",
        };
        let url = format!("{}/{}/{}", self.base_url, path, tmdb_id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        Ok(parse_details(&v, kind))
    }

    /// Fetch what the UI shows of a title: `/movie/{id}` or `/tv/{id}` with the external ids and
    /// the videos appended, in one request.
    pub async fn title_card(
        &self,
        tmdb_id: u64,
        kind: crate::vfs::MediaType,
    ) -> Result<TitleCard, reqwest::Error> {
        let path = match kind {
            crate::vfs::MediaType::Movie => "movie",
            crate::vfs::MediaType::Show => "tv",
        };
        let url = format!("{}/{}/{}", self.base_url, path, tmdb_id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[
                    ("api_key", key),
                    ("append_to_response", "external_ids,videos"),
                ])
            })
            .await?;
        Ok(parse_title_card(&v, kind))
    }

    /// The collection `id` as TMDB lists it now, from `/collection/{id}`. A number TMDB has no
    /// collection for is an error that [`error_is_permanent`] holds for. An answer with no list of
    /// films is a transient one, as in [`Self::season_episodes`].
    pub async fn collection(&self, id: u64) -> Result<Collection, reqwest::Error> {
        let url = format!("{}/collection/{}", self.base_url, id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        parse_collection(&v, id).ok_or_else(|| {
            crate::provider::synthetic_bad_gateway(b"TMDB's answer for a collection holds no films")
        })
    }

    /// The collections TMDB finds for `words`, in its order: the first page of
    /// `/search/collection`. An answer with no list of results is an error, as in
    /// [`Self::collection`]. A failure is not counted by [`track_search_failures`], which is about
    /// identifying a title.
    pub async fn search_collections(
        &self,
        words: &str,
    ) -> Result<Vec<CollectionFound>, reqwest::Error> {
        let url = format!("{}/search/collection", self.base_url);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client
                    .get(&url)
                    .query(&[("api_key", key), ("query", words)])
            })
            .await?;
        parse_collections_found(&v).ok_or_else(|| {
            crate::provider::synthetic_bad_gateway(
                b"TMDB's answer to a search for collections holds no results",
            )
        })
    }

    /// Fetch a poster image from the image host. A plain GET with the client's timeout: the CDN has
    /// its own limits, so this skips the API's pacing and retry budget. A `size` or `file` that
    /// could leave the image directory is refused without a request. An image larger than
    /// [`MAX_POSTER_BYTES`] is refused too: on its `Content-Length` when it has one, and otherwise
    /// as soon as the body passes the limit, without reading the rest.
    pub async fn poster(&self, size: &str, file: &str) -> Result<bytes::Bytes, PosterError> {
        // An error without a request: a request that cannot be built.
        let refused = || self.client.get("").build().unwrap_err();
        let safe = |part: &str| {
            !part.is_empty() && !part.contains(['/', '\\', '?', '#', '%']) && !part.contains("..")
        };
        if !safe(size) || !safe(file) {
            return Err(refused().into());
        }
        let url = format!("{}/{}/{}", self.image_base, size, file);
        let response = self.client.get(&url).send().await?.error_for_status()?;
        read_up_to(response, MAX_POSTER_BYTES)
            .await?
            .map(bytes::Bytes::from)
            .ok_or(PosterError::TooLarge)
    }

    /// Resolve a TMDB id to its IMDB id via /{type}/{id}/external_ids.
    pub async fn external_imdb_id(
        &self,
        tmdb_id: u64,
        kind: crate::vfs::MediaType,
    ) -> Result<Option<String>, reqwest::Error> {
        let path = match kind {
            crate::vfs::MediaType::Movie => "movie",
            crate::vfs::MediaType::Show => "tv",
        };
        let url = format!("{}/{}/{}/external_ids", self.base_url, path, tmdb_id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        Ok(parse_external_ids(&v))
    }

    /// Fetch a series' production status from TMDB `/tv/{id}` (the `status` field).
    /// Network/HTTP failure → Err; an unrecognised or missing status → Ok(ShowStatus::Other).
    pub async fn show_status(&self, tmdb_id: u64) -> Result<ShowStatus, reqwest::Error> {
        let url = format!("{}/tv/{}", self.base_url, tmdb_id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        Ok(parse_show_status(&v))
    }

    /// Fetch a season's episode air dates from TMDB `/tv/{id}/season/{season}`.
    pub async fn season_air_dates(
        &self,
        tmdb_id: u64,
        season: u32,
    ) -> Result<Vec<EpisodeAirDate>, reqwest::Error> {
        let url = format!("{}/tv/{}/season/{}", self.base_url, tmdb_id, season);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        Ok(parse_season_air_dates(&v, season))
    }

    /// Enumerate a series' (non-Specials) season numbers from TMDB `/tv/{id}` details.
    pub async fn show_season_numbers(&self, tmdb_id: u64) -> Result<Vec<u32>, reqwest::Error> {
        let url = format!("{}/tv/{}", self.base_url, tmdb_id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        Ok(parse_season_numbers(&v))
    }

    /// A season's episodes with TMDB's id of each, from `/tv/{id}/season/{season}`. Season 0
    /// holds the specials. An answer with no list of episodes is an error, which is transient
    /// ([`error_is_permanent`]), so it never passes for a season with none.
    pub async fn season_episodes(
        &self,
        tmdb_id: u64,
        season: u32,
    ) -> Result<Vec<SeasonEpisode>, reqwest::Error> {
        let url = format!("{}/tv/{}/season/{}", self.base_url, tmdb_id, season);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        parse_season_episodes(&v, season).ok_or_else(|| {
            crate::provider::synthetic_bad_gateway(b"TMDB's answer for a season holds no episodes")
        })
    }

    /// How many episodes TMDB lists in each season of a show, as (season, count) in the seasons'
    /// order, season 0 (the specials) included, from `/tv/{id}`. An answer with no list of
    /// seasons is an error, as in [`Self::season_episodes`].
    pub async fn show_season_counts(
        &self,
        tmdb_id: u64,
    ) -> Result<Vec<(u32, u32)>, reqwest::Error> {
        let url = format!("{}/tv/{}", self.base_url, tmdb_id);
        let v = self
            .fetch_with_retry::<serde_json::Value>(|key| {
                self.client.get(&url).query(&[("api_key", key)])
            })
            .await?;
        parse_season_counts(&v).ok_or_else(|| {
            crate::provider::synthetic_bad_gateway(b"TMDB's answer for a show holds no seasons")
        })
    }

    /// Send the request `make_request` builds with the key, paced and retried by
    /// [`PacedRequests::send`], and decode the answer. The key is read once, before the first
    /// attempt, so every attempt sends the same one; with none set the call fails at once with
    /// [`no_key`], sending nothing.
    async fn fetch_with_retry<T: DeserializeOwned>(
        &self,
        make_request: impl Fn(&str) -> RequestBuilder,
    ) -> Result<T, reqwest::Error> {
        let Some(key) = self.api_key() else {
            #[cfg(test)]
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(no_key());
        };
        let (resp, attempt) = self.requests.send(|| make_request(&key)).await?;
        match resp.error_for_status() {
            // Strip the URL on the decode path too: the request URL carries the `api_key` query
            // param, so a body-decode error must not leak it to logs.
            Ok(resp) => resp.json::<T>().await.map_err(|e| e.without_url()),
            Err(e) => {
                let e = e.without_url();
                warn!(
                    "TMDB API client error (attempt {}/{}): {} — not retrying",
                    attempt, TMDB_RETRIES.attempts, e
                );
                Err(e)
            }
        }
    }
}

/// Requests to one JSON API, spaced [`MIN_REQUEST_INTERVAL`] apart and retried while the API is
/// throttled or down. TMDB's client and Cinemeta's each hold one.
pub(crate) struct PacedRequests {
    /// The API's name, for the log.
    api: &'static str,
    retries: Retries,
    last_request: Mutex<Instant>,
}

/// How long [`PacedRequests`] keeps trying one request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Retries {
    /// How many times the request is sent at most.
    pub attempts: usize,
    /// The longest `Retry-After` accepted, in seconds: an API that asks for longer is not waited
    /// for, and the request fails at once. An accepted one is still waited for no longer than
    /// [`MAX_RETRY_AFTER_SECS`].
    pub longest_retry_after: u64,
}

/// TMDB's budget: the service cannot do without its answers, so any `Retry-After` is accepted.
const TMDB_RETRIES: Retries = Retries {
    attempts: 10,
    longest_retry_after: u64::MAX,
};

impl PacedRequests {
    pub(crate) fn new(api: &'static str, retries: Retries) -> Self {
        Self {
            api,
            retries,
            // Start in the past so the first request fires immediately.
            last_request: Mutex::new(Instant::now() - MIN_REQUEST_INTERVAL),
        }
    }

    /// Send the request `make_request` builds until it is answered, within the budget of
    /// [`Retries`], and give the answer with the number of the attempt it came to, from 1. A 429,
    /// a 502, a 503 and a 504 wait as their `Retry-After` says, and any other 5xx or a request
    /// that fails waits longer each time. Every other answer is given back at once, a 4xx
    /// included: a client error (401, 403, 404) does not fix itself on a retry, and what it means
    /// is the caller's to say. The error of the last attempt carries no URL.
    pub(crate) async fn send(
        &self,
        make_request: impl Fn() -> RequestBuilder,
    ) -> Result<(reqwest::Response, usize), reqwest::Error> {
        let mut last_error: Option<reqwest::Error> = None;
        let max_attempts = self.retries.attempts;
        // Set when a retryable-status iteration already slept its explicit `Retry-After`/capped wait
        // below; suppresses the next iteration's exponential backoff so a 429/503/502/504 retry waits
        // ONCE (the Retry-After), not `Retry-After + backoff`. Transport-error/other-5xx retries leave
        // it false, so they still get the exponential backoff.
        let mut waited_explicitly = false;

        for attempt in 1..=max_attempts {
            if attempt > 1 && !waited_explicitly {
                let backoff = (2u64.saturating_pow(attempt as u32 - 2) * 1000).min(30_000);
                let jitter = rand::rng().random_range(0..500);
                tokio::time::sleep(Duration::from_millis(backoff + jitter)).await;
            }
            waited_explicitly = false;

            // Proactive rate limiting: pace requests MIN_REQUEST_INTERVAL apart. RESERVE the next
            // slot under the lock and release it BEFORE sleeping, so concurrent callers (e.g. the
            // `tokio::join!`ed search_tv + search_movie) serialise on the cheap reservation rather
            // than blocking on the lock held across the pacing sleep — preserving real concurrency
            // while still spacing the actual requests. (Mirrors `ratelimit::AdaptiveRateLimiter`.)
            let wait = {
                let mut last = self.last_request.lock().await;
                let now = Instant::now();
                let next = (*last + MIN_REQUEST_INTERVAL).max(now);
                *last = next;
                next.saturating_duration_since(now)
            };
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }

            match make_request().send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                        || status == reqwest::StatusCode::BAD_GATEWAY
                        || status == reqwest::StatusCode::GATEWAY_TIMEOUT
                    {
                        let retry_after = resp
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|h| h.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(1);
                        // Record the real status error so that, on exhaustion, the surfaced error is
                        // the actual persistent 503/429/etc rather than the synthetic 502 fallback
                        // below (which would misattribute a sustained outage). Mirrors rd_client.
                        last_error = resp.error_for_status_ref().err().map(|e| e.without_url());
                        if retry_after > self.retries.longest_retry_after {
                            warn!(
                                "{} API returned {} (attempt {}/{}) and asks for {}s, which is too \
                                 long to wait",
                                self.api, status, attempt, max_attempts, retry_after
                            );
                            break;
                        }
                        let capped = std::cmp::min(retry_after, MAX_RETRY_AFTER_SECS);
                        warn!(
                            "{} API returned {} (attempt {}/{}). Waiting {}s",
                            self.api, status, attempt, max_attempts, capped
                        );
                        // On the FINAL attempt there's nothing to wait for — the loop exits right
                        // after. Skip the (up to MAX_RETRY_AFTER_SECS) sleep so a throttle can't
                        // block the scan hot path for nothing (matches `rd_client::wait_for_retry`).
                        if attempt < max_attempts {
                            tokio::time::sleep(Duration::from_secs(capped)).await;
                            waited_explicitly = true; // skip the next iteration's backoff (no double wait)
                        }
                        continue; // Without this, the same error response falls through to error_for_status
                    }
                    // A 4xx client error (401 auth, 403, 404, 400) will NOT fix itself on retry —
                    // return immediately rather than burning all `max_attempts` rate-limited
                    // attempts (plus exponential backoff) on it. 429 is handled above; a 5xx falls
                    // through to retry. (Matches rd_client's terminal-4xx behaviour; also stops a
                    // bad-key test from taking minutes.)
                    if status.is_client_error() {
                        return Ok((resp, attempt));
                    }

                    match resp.error_for_status() {
                        Ok(resp) => return Ok((resp, attempt)),
                        Err(e) => {
                            let e = e.without_url();
                            warn!(
                                "{} API error (attempt {}/{}): {}",
                                self.api, attempt, max_attempts, e
                            );
                            last_error = Some(e);
                        }
                    }
                }
                Err(e) => {
                    let e = e.without_url();
                    warn!(
                        "{} request failed (attempt {}/{}): {}",
                        self.api, attempt, max_attempts, e
                    );
                    last_error = Some(e);
                }
            }
        }

        if let Some(e) = last_error {
            Err(e)
        } else {
            // DEFENSIVE-ONLY fallback: in practice unreachable, because every retryable-status
            // iteration records the real `error_for_status_ref()` error into `last_error` above, so a
            // budget exhausted purely on retryable statuses surfaces that REAL status via the branch
            // above. This synthetic error only guards a future refactor that stopped recording it —
            // it must never panic.
            error!(
                "{} requests: all {} attempts exhausted with no recorded error (unexpected)",
                self.api, max_attempts
            );
            Err(synthetic_exhausted_error())
        }
    }
}

/// The parts of a TMDB movie/tv details object the acquisition path needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleDetails {
    pub title: String,
    /// The 4-digit release / first-air year, when TMDB has a full date.
    pub year: Option<String>,
    /// TMDB's `original_language` (ISO 639-1, as TMDB sends it).
    pub original_language: Option<String>,
    /// TMDB's `spoken_languages[].iso_639_1`, lowercased, empties dropped, in TMDB's order. Empty when
    /// TMDB lists none (or omits the key).
    pub spoken_languages: Vec<String>,
}

/// Parse a TMDB movie/tv details object into [`TitleDetails`].
pub(crate) fn parse_details(v: &serde_json::Value, kind: crate::vfs::MediaType) -> TitleDetails {
    let title = match kind {
        crate::vfs::MediaType::Movie => v.get("title"),
        crate::vfs::MediaType::Show => v.get("name"),
    }
    .and_then(|t| t.as_str())
    .unwrap_or("")
    .to_string();
    let date = match kind {
        crate::vfs::MediaType::Movie => v.get("release_date"),
        crate::vfs::MediaType::Show => v.get("first_air_date"),
    }
    .and_then(|d| d.as_str())
    .unwrap_or("");
    let year = date
        .split('-')
        .next()
        .filter(|y| y.len() == 4)
        .map(String::from);
    let original_language = v
        .get("original_language")
        .and_then(|l| l.as_str())
        .map(String::from);
    let spoken_languages = v
        .get("spoken_languages")
        .and_then(|a| a.as_array())
        .map(|langs| {
            langs
                .iter()
                .filter_map(|l| l.get("iso_639_1").and_then(|c| c.as_str()))
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect()
        })
        .unwrap_or_default();
    TitleDetails {
        title,
        year,
        original_language,
        spoken_languages,
    }
}

/// Parse TMDB `/find/{imdb_id}?external_source=imdb_id` into (tmdb_id, kind). Movie wins over TV.
pub(crate) fn parse_find_response(v: &serde_json::Value) -> Option<(u64, crate::vfs::MediaType)> {
    if let Some(id) = v
        .get("movie_results")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.get("id"))
        .and_then(|i| i.as_u64())
    {
        return Some((id, crate::vfs::MediaType::Movie));
    }
    if let Some(id) = v
        .get("tv_results")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.get("id"))
        .and_then(|i| i.as_u64())
    {
        return Some((id, crate::vfs::MediaType::Show));
    }
    None
}

/// Parse TMDB `/find/{imdb_id}?external_source=imdb_id` into the title it names, as a search
/// result: the first of `movie_results`, else the first of `tv_results`. A row that does not
/// decode as a search result counts as none.
fn parse_find_title(v: &serde_json::Value) -> Option<(crate::vfs::MediaType, TmdbSearchResult)> {
    [
        ("movie_results", crate::vfs::MediaType::Movie),
        ("tv_results", crate::vfs::MediaType::Show),
    ]
    .into_iter()
    .find_map(|(key, kind)| {
        let first = v.get(key)?.as_array()?.first()?;
        let result = serde_json::from_value::<TmdbSearchResult>(first.clone()).ok()?;
        Some((kind, result))
    })
}

/// Parse TMDB `/find/{imdb_id}?external_source=imdb_id` into the show of the episode or season it
/// names: the `show_id` of the first of `tv_episode_results`, else of the first of
/// `tv_season_results`.
fn parse_find_show_of_a_part(v: &serde_json::Value) -> Option<u64> {
    ["tv_episode_results", "tv_season_results"]
        .into_iter()
        .find_map(|key| v.get(key)?.as_array()?.first()?.get("show_id")?.as_u64())
}

/// Parse `/{type}/{id}/external_ids` into the IMDB id (non-empty).
pub(crate) fn parse_external_ids(v: &serde_json::Value) -> Option<String> {
    v.get("imdb_id")
        .and_then(|i| i.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Build the synthetic Bad Gateway error returned when every retry attempt hit a retryable
/// status code, so the function surfaces an error instead of panicking.
fn synthetic_exhausted_error() -> reqwest::Error {
    crate::provider::synthetic_bad_gateway(b"all attempts exhausted: retryable status codes")
}

/// TMDB series production status, collapsed to the three buckets the removal
/// lifecycle cares about. `Ended` = no more episodes coming (finished/cancelled);
/// `Returning` = still producing / will return; `Other` = anything else (planned, unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ShowStatus {
    Ended,
    Returning,
    Other,
}

/// One episode's air date within a season. `air_date` is None when TMDB has no
/// date yet (null/missing/unparseable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeAirDate {
    pub season: u32,
    pub episode: u32,
    pub air_date: Option<chrono::NaiveDate>,
}

/// One episode of a season, with TMDB's id of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeasonEpisode {
    pub id: u64,
    pub season: u32,
    pub episode: u32,
}

/// Parse the top-level `status` string field from a TMDB `/tv/{id}` response into a `ShowStatus`.
/// Matching is case-insensitive and the value is trimmed. Unrecognised, empty, or missing → `Other`.
pub(crate) fn parse_show_status(v: &serde_json::Value) -> ShowStatus {
    let raw = v
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    match raw.as_str() {
        "ended" | "canceled" | "cancelled" => ShowStatus::Ended,
        "returning series" | "in production" => ShowStatus::Returning,
        _ => ShowStatus::Other,
    }
}

/// A show's `next_episode_to_air`, when it has a season, an episode and a real date.
fn parse_next_episode(v: &serde_json::Value) -> Option<NextEpisode> {
    let next = v.get("next_episode_to_air")?;
    let air_date = next.get("air_date")?.as_str()?.trim();
    chrono::NaiveDate::parse_from_str(air_date, "%Y-%m-%d").ok()?;
    Some(NextEpisode {
        season: u32::try_from(next.get("season_number")?.as_u64()?).ok()?,
        episode: u32::try_from(next.get("episode_number")?.as_u64()?).ok()?,
        air_date: air_date.to_string(),
    })
}

/// Whether `key` could be a YouTube video id: its characters only, and no longer than 20. The key
/// goes into a link, so anything else is not taken from TMDB.
pub(crate) fn is_youtube_key(key: &str) -> bool {
    (1..=20).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The YouTube id of a title's trailer, from the appended `videos`: the first trailer TMDB marks
/// official, else the first trailer, in TMDB's order.
fn parse_trailer_key(v: &serde_json::Value) -> Option<String> {
    let trailers: Vec<(&str, bool)> = v
        .get("videos")?
        .get("results")?
        .as_array()?
        .iter()
        .filter_map(|video| {
            let text = |key: &str| video.get(key).and_then(|x| x.as_str());
            let key = text("key")?;
            (text("site")?.eq_ignore_ascii_case("YouTube")
                && text("type")?.eq_ignore_ascii_case("Trailer")
                && is_youtube_key(key))
            .then(|| {
                let official = video.get("official").and_then(|o| o.as_bool());
                (key, official.unwrap_or(false))
            })
        })
        .collect();
    trailers
        .iter()
        .find(|(_, official)| *official)
        .or(trailers.first())
        .map(|(key, _)| key.to_string())
}

/// Parse a TMDB `/movie/{id}` or `/tv/{id}` response (with `external_ids` and `videos` appended)
/// into a [`TitleCard`]. Missing fields become empty; an empty IMDB id or poster path is `None`.
pub(crate) fn parse_title_card(v: &serde_json::Value, kind: crate::vfs::MediaType) -> TitleCard {
    let text = |key: &str| text_field(v, key);
    let is_show = matches!(kind, crate::vfs::MediaType::Show);
    let (name_key, date_key) = if is_show {
        ("name", "first_air_date")
    } else {
        ("title", "release_date")
    };
    // A show whose response lists no seasons has an unknown count, not zero.
    let seasons = v
        .get("seasons")
        .and_then(|s| s.as_array())
        .filter(|_| is_show);
    let episode_count = seasons.map(|seasons| {
        seasons
            .iter()
            .filter(|s| season_number(s) > 0)
            .filter_map(season_episode_count)
            .sum::<u64>() as u32
    });
    let last_aired = parse_last_aired(v);
    let aired_episode_count = seasons
        .zip(episode_count)
        .zip(last_aired)
        .map(|((seasons, total), last)| aired_episode_count(last, seasons, total));
    let last_season = seasons
        .zip(last_aired)
        .and_then(|(seasons, last)| season_of_last_aired(last, seasons));
    TitleCard {
        title: text(name_key).unwrap_or_default(),
        year: text(date_key)
            .and_then(|d| d.get(..4).map(String::from))
            .filter(|y| y.bytes().all(|b| b.is_ascii_digit())),
        status: is_show.then(|| parse_show_status(v)),
        overview: text("overview").unwrap_or_default(),
        poster_path: text("poster_path"),
        imdb_id: v.get("external_ids").and_then(parse_external_ids),
        episode_count,
        aired_episode_count,
        last_season,
        next_episode: is_show.then(|| parse_next_episode(v)).flatten(),
        trailer_key: parse_trailer_key(v),
        collection: v
            .get("belongs_to_collection")
            .filter(|_| !is_show)
            .and_then(parse_collection_ref),
    }
}

/// The text of `v` under `key`, trimmed; `None` when it has none or a blank one.
fn text_field(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
}

/// A film's `belongs_to_collection`, when it has an id and a name.
fn parse_collection_ref(v: &serde_json::Value) -> Option<CollectionRef> {
    Some(CollectionRef {
        id: v.get("id")?.as_u64()?,
        name: text_field(v, "name")?,
    })
}

/// Parse TMDB's `/collection/{id}` into the collection `id`. Its films are the `parts` that decode
/// as a search result and have a name, each id once and none that TMDB marks as a show, in order of
/// release. Those with no date come last, and films of one day, or with none, keep TMDB's order.
/// `None` when there is no array of parts.
fn parse_collection(v: &serde_json::Value, id: u64) -> Option<Collection> {
    let parts = v.get("parts")?.as_array()?;
    let mut seen = std::collections::HashSet::new();
    let mut films: Vec<TmdbSearchResult> = parts
        .iter()
        .filter(|part| part.get("media_type").and_then(|t| t.as_str()) != Some("tv"))
        .filter_map(|part| serde_json::from_value::<TmdbSearchResult>(part.clone()).ok())
        .filter(|film| !film.title.trim().is_empty() && seen.insert(film.id))
        .collect();
    films.sort_by_cached_key(|film| {
        let date = film.release_date.as_deref().unwrap_or("").trim();
        (date.is_empty(), date.to_string())
    });
    Some(Collection {
        id,
        name: text_field(v, "name").unwrap_or_default(),
        overview: text_field(v, "overview").unwrap_or_default(),
        poster_path: text_field(v, "poster_path"),
        films,
    })
}

/// Parse TMDB's `/search/collection` into the collections it found, in its order. A result with no
/// id or no name is left out. `None` when there is no array of results.
fn parse_collections_found(v: &serde_json::Value) -> Option<Vec<CollectionFound>> {
    let found = v
        .get("results")?
        .as_array()?
        .iter()
        .filter_map(|row| {
            Some(CollectionFound {
                id: row.get("id")?.as_u64()?,
                name: text_field(row, "name")?,
                poster_path: text_field(row, "poster_path"),
            })
        })
        .collect();
    Some(found)
}

/// An entry of a show's `seasons`: its number, 0 when it has none.
fn season_number(season: &serde_json::Value) -> u64 {
    season
        .get("season_number")
        .and_then(|n| n.as_u64())
        .unwrap_or(0)
}

/// An entry of a show's `seasons`: how many episodes TMDB lists in it.
fn season_episode_count(season: &serde_json::Value) -> Option<u64> {
    season.get("episode_count").and_then(|n| n.as_u64())
}

/// What `last_episode_to_air` says of a show's regular episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastAired {
    /// TMDB lists no last episode: none has aired.
    Nothing,
    /// The last episode to air, in a season above 0.
    Episode { season: u64, episode: u64 },
    /// The last episode to air was a special (season 0), and `next_episode_to_air` gives the next
    /// regular episode: every regular episode before that one has aired.
    BeforeNext { season: u64, episode: u64 },
}

/// A show's `last_episode_to_air`. A special in season 0 says nothing of the regular episodes, so
/// for one the next episode to air is read instead. `None` when it cannot be read: no season or no
/// episode number, or a special with no next regular episode that has both.
fn parse_last_aired(v: &serde_json::Value) -> Option<LastAired> {
    let last = match v.get("last_episode_to_air") {
        None | Some(serde_json::Value::Null) => return Some(LastAired::Nothing),
        Some(last) => last,
    };
    let season = last.get("season_number")?.as_u64()?;
    let episode = last.get("episode_number")?.as_u64()?;
    if season > 0 {
        return Some(LastAired::Episode { season, episode });
    }
    let next = v.get("next_episode_to_air")?;
    let season = next.get("season_number")?.as_u64()?;
    let episode = next.get("episode_number")?.as_u64()?;
    (season > 0).then_some(LastAired::BeforeNext { season, episode })
}

/// How many regular episodes of a show have aired when `last` is the last to air, from the episode
/// counts of `seasons`, never more than `total`: those up to and including the last episode
/// ([`episodes_up_to`]), or up to the one before the next when the last was a special.
fn aired_episode_count(last: LastAired, seasons: &[serde_json::Value], total: u32) -> u32 {
    let aired = match last {
        LastAired::Nothing => 0,
        LastAired::Episode { season, episode } => episodes_up_to(season, episode, seasons),
        LastAired::BeforeNext { season, episode } => {
            episodes_up_to(season, episode, seasons).saturating_sub(1)
        }
    };
    u32::try_from(aired.min(u64::from(total))).unwrap_or(total)
}

/// How many regular episodes run up to and including `episode` of `season`: every episode of the
/// seasons above 0 before it, and its own number. For a show numbered straight through, the number
/// alone ([`numbered_straight_through`]).
fn episodes_up_to(season: u64, episode: u64, seasons: &[serde_json::Value]) -> u64 {
    let (before, in_its_season) = episodes_around(season, seasons);
    if numbered_straight_through(episode, before, in_its_season) {
        episode
    } else {
        before.saturating_add(episode)
    }
}

/// Whether an episode's number counts every episode of the show rather than its season's: it is
/// above its season's count, and above the episodes of the seasons before, as the number of a later
/// season's episode is when a show is numbered straight through. Episode 8 of a season of 5, after
/// a season of 20, is not: it is read season by season.
fn numbered_straight_through(episode: u64, before: u64, in_its_season: Option<u64>) -> bool {
    in_its_season.is_some_and(|count| episode > count) && episode > before
}

/// The season of `last`, whether `seasons` lists more of its episodes than have aired, and whether
/// it lists the season after it. The episodes aired in it are the last one's number, or, numbered
/// straight through, that number less the episodes of the seasons before. Season 0, with none to
/// come, when no episode has aired. `None` when TMDB does not list the last episode's season or
/// gives it no episode count, and when the last episode was a special.
fn season_of_last_aired(last: LastAired, seasons: &[serde_json::Value]) -> Option<LastSeason> {
    let listed = |season: u64| seasons.iter().any(|s| season_number(s) == season);
    let (season, episode) = match last {
        LastAired::Nothing => {
            return Some(LastSeason {
                season: 0,
                more_to_air: false,
                next_season_listed: listed(1),
            })
        }
        LastAired::BeforeNext { .. } => return None,
        LastAired::Episode { season, episode } => (season, episode),
    };
    let (before, in_its_season) = episodes_around(season, seasons);
    let count = in_its_season?;
    let aired_in_it = if numbered_straight_through(episode, before, in_its_season) {
        episode.saturating_sub(before)
    } else {
        episode
    };
    Some(LastSeason {
        season: u32::try_from(season).ok()?,
        more_to_air: aired_in_it < count,
        next_season_listed: listed(season.saturating_add(1)),
    })
}

/// Where `season` stands among a show's `seasons`: the episodes TMDB lists in the seasons above 0
/// before it, and the episodes it lists in `season` itself (`None` when it does not list it).
fn episodes_around(season: u64, seasons: &[serde_json::Value]) -> (u64, Option<u64>) {
    let before = seasons
        .iter()
        .filter(|s| (1..season).contains(&season_number(s)))
        .filter_map(season_episode_count)
        .sum();
    let in_it = seasons
        .iter()
        .find(|s| season_number(s) == season)
        .and_then(season_episode_count);
    (before, in_it)
}

/// Parse the `episodes` array from a TMDB `/tv/{id}/season/{season}` response into a
/// `Vec<EpisodeAirDate>`. Elements missing a numeric `episode_number` are skipped.
/// `air_date` values that are null, missing, empty, or unparseable yield `None`.
pub(crate) fn parse_season_air_dates(v: &serde_json::Value, season: u32) -> Vec<EpisodeAirDate> {
    let Some(episodes) = v.get("episodes").and_then(|e| e.as_array()) else {
        return Vec::new();
    };
    episodes
        .iter()
        .filter_map(|ep| {
            let episode = u32::try_from(ep.get("episode_number")?.as_u64()?).ok()?;
            let air_date = ep
                .get("air_date")
                .and_then(|d| d.as_str())
                .filter(|s| !s.is_empty())
                .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
            Some(EpisodeAirDate {
                season,
                episode,
                air_date,
            })
        })
        .collect()
}

/// Parse the `episodes` array from a TMDB `/tv/{id}/season/{season}` response into each episode's
/// id and number. An element missing either is skipped. `None` when there is no array.
fn parse_season_episodes(v: &serde_json::Value, season: u32) -> Option<Vec<SeasonEpisode>> {
    let episodes = v.get("episodes")?.as_array()?;
    let read = episodes
        .iter()
        .filter_map(|ep| {
            Some(SeasonEpisode {
                id: ep.get("id")?.as_u64()?,
                season,
                episode: u32::try_from(ep.get("episode_number")?.as_u64()?).ok()?,
            })
        })
        .collect();
    Some(read)
}

/// Parse the `seasons` array from a TMDB `/tv/{id}` details response into (season, episode count),
/// sorted by season, season 0 included. A season TMDB gives no count counts 0, and an entry with
/// no season number is skipped. `None` when there is no array.
fn parse_season_counts(v: &serde_json::Value) -> Option<Vec<(u32, u32)>> {
    let seasons = v.get("seasons")?.as_array()?;
    let mut counts: Vec<(u32, u32)> = seasons
        .iter()
        .filter_map(|s| {
            let season = u32::try_from(s.get("season_number")?.as_u64()?).ok()?;
            let count = season_episode_count(s).unwrap_or(0);
            Some((season, u32::try_from(count).ok()?))
        })
        .collect();
    counts.sort_unstable();
    Some(counts)
}

/// Parse the `seasons` array from a TMDB `/tv/{id}` details response into season numbers.
/// Season 0 (TMDB "Specials") is excluded; entries with a missing or non-numeric
/// `season_number` are skipped. The result is sorted ascending and de-duplicated.
pub(crate) fn parse_season_numbers(v: &serde_json::Value) -> Vec<u32> {
    let Some(seasons) = v.get("seasons").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    let mut nums: Vec<u32> = seasons
        .iter()
        .filter_map(|s| u32::try_from(s.get("season_number")?.as_u64()?).ok())
        .filter(|&n| n != 0)
        .collect();
    nums.sort_unstable();
    nums.dedup();
    nums
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MediaType;

    /// With no key, every request that needs one fails at once with an error that says no key is
    /// set and holds no key, without a request reaching TMDB, and a search counts as a failed one
    /// (not as "no such title"). A key set afterwards is the one the next request sends, and a
    /// blank key is no key.
    #[tokio::test]
    async fn a_request_with_no_key_fails_without_a_request() {
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let client = TmdbClient::with_base_url("old-key".into(), server.base_url.clone()).unwrap();
        assert!(client.has_api_key());
        client.set_api_key(None);
        assert!(!client.has_api_key());

        let refused = |e: reqwest::Error| {
            let shown = e.to_string();
            assert_eq!(
                e.status(),
                Some(reqwest::StatusCode::UNAUTHORIZED),
                "{shown}"
            );
            assert!(shown.contains("no TMDB key is set"), "{shown}");
            assert!(!shown.contains("old-key"), "{shown}");
            assert!(
                !error_is_permanent(&e),
                "no key says nothing about the title"
            );
        };
        refused(client.details(1, MediaType::Movie).await.unwrap_err());
        refused(client.title_card(1, MediaType::Show).await.unwrap_err());
        refused(client.find_by_imdb("tt0000001").await.unwrap_err());
        refused(
            client
                .external_imdb_id(1, MediaType::Movie)
                .await
                .unwrap_err(),
        );
        refused(client.show_status(1).await.unwrap_err());
        refused(client.season_air_dates(1, 1).await.unwrap_err());
        refused(client.show_season_numbers(1).await.unwrap_err());
        refused(client.season_episodes(1, 1).await.unwrap_err());
        refused(client.show_season_counts(1).await.unwrap_err());
        refused(client.collection(1).await.unwrap_err());
        refused(client.search_collections("Films").await.unwrap_err());
        for tv in [false, true] {
            let (outcome, failed) = track_search_failures(async {
                if tv {
                    client.search_tv("Show", None).await
                } else {
                    client.search_movie("Film", Some("2001")).await
                }
            })
            .await;
            assert!(matches!(outcome, SearchOutcome::Unavailable), "tv {tv}");
            assert!(failed, "tv {tv}: a search with no key is a failed search");
        }
        assert!(server.requests().is_empty(), "{:?}", server.requests());

        client.set_api_key(Some("new-key".into()));
        assert!(client.has_api_key());
        let _ = client.details(1, MediaType::Movie).await;
        assert_eq!(
            server.requests(),
            vec!["/movie/1?api_key=new-key".to_string()]
        );

        client.set_api_key(Some("  ".into()));
        assert!(!client.has_api_key(), "a blank key is no key");
    }

    /// `check_key` asks `/authentication` with the key, once: TMDB's 200 is `Ok`, its 401 for a
    /// key it does not know is the error's status, which is not retried. With no key nothing is
    /// sent.
    #[tokio::test]
    async fn check_key_asks_the_authentication_endpoint_with_the_key() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/authentication?api_key=good-key-11",
                Reply::json(r#"{"success":true,"status_code":1,"status_message":"Success."}"#),
            ),
            (
                "/authentication?api_key=bad-key-55",
                Reply {
                    status: 401,
                    headers: Vec::new(),
                    body: r#"{"status_code":7,"status_message":"Invalid API key","success":false}"#
                        .to_string(),
                },
            ),
        ])
        .await;
        let at =
            |key: &str| TmdbClient::with_base_url(key.into(), server.base_url.clone()).unwrap();

        at("good-key-11").check_key().await.unwrap();
        let e = at("bad-key-55").check_key().await.unwrap_err();
        assert_eq!(e.status(), Some(reqwest::StatusCode::UNAUTHORIZED));
        assert!(!e.to_string().contains("bad-key-55"), "{e}");
        let e = at("").check_key().await.unwrap_err();
        assert_eq!(e.status(), Some(reqwest::StatusCode::UNAUTHORIZED));
        assert_eq!(
            server.requests(),
            vec![
                "/authentication?api_key=good-key-11".to_string(),
                "/authentication?api_key=bad-key-55".to_string()
            ]
        );
    }

    #[test]
    fn parse_title_card_reads_a_show() {
        let v = serde_json::json!({"name":"Game of Thrones","first_air_date":"2011-04-17","status":"Ended","overview":"Nine noble families.",
            "poster_path":"/abc.jpg","external_ids":{"imdb_id":"tt0944947"},
            "seasons":[{"season_number":0,"episode_count":50},{"season_number":1,"episode_count":10},{"season_number":2,"episode_count":10}]});
        let c = parse_title_card(&v, MediaType::Show);
        assert_eq!(
            (c.title.as_str(), c.year.as_deref(), c.status),
            ("Game of Thrones", Some("2011"), Some(ShowStatus::Ended))
        );
        assert_eq!(
            (
                c.poster_path.as_deref(),
                c.imdb_id.as_deref(),
                c.episode_count
            ),
            (Some("/abc.jpg"), Some("tt0944947"), Some(20))
        );
        assert_eq!((c.next_episode, c.trailer_key), (None, None));
    }

    /// A show's card counts the regular episodes that have aired, from `last_episode_to_air` and
    /// each season's `episode_count`, while `episode_count` stays every regular episode TMDB lists.
    #[test]
    fn parse_title_card_counts_the_regular_episodes_that_have_aired() {
        let season = |number: u64, count: u64| serde_json::json!({"season_number":number,"episode_count":count});
        let episode = |season: u64, episode: u64| serde_json::json!({"season_number":season,"episode_number":episode});
        let card = |seasons: Vec<serde_json::Value>, last: serde_json::Value| {
            let c = parse_title_card(
                &serde_json::json!({"name":"Show","seasons":seasons,"last_episode_to_air":last}),
                MediaType::Show,
            );
            (c.aired_episode_count, c.episode_count)
        };

        // The show the owner reported (TMDB's tv 108545): season 1 of 8 aired in March 2024, and
        // season 2 of 6 first airs on 13 January 2027.
        let reported = parse_title_card(
            &serde_json::json!({"name":"Show","status":"Returning Series",
                "seasons":[{"season_number":1,"episode_count":8,"air_date":"2024-03-07"},
                           {"season_number":2,"episode_count":6,"air_date":"2027-01-13"}],
                "last_episode_to_air":{"season_number":1,"episode_number":8,"air_date":"2024-03-28"},
                "next_episode_to_air":{"season_number":2,"episode_number":1,"air_date":"2027-01-13"}}),
            MediaType::Show,
        );
        assert_eq!(
            (reported.aired_episode_count, reported.episode_count),
            (Some(8), Some(14))
        );
        // A season in progress: all of season 1 and three of season 2.
        assert_eq!(
            card(vec![season(1, 10), season(2, 10)], episode(2, 3)),
            (Some(13), Some(20))
        );
        // Numbered straight through: episode 20 of season 2 is the 20th episode.
        assert_eq!(
            card(vec![season(1, 12), season(2, 12)], episode(2, 20)),
            (Some(20), Some(24))
        );
        // A count that would pass the total is the total: an episode number past its season's
        // count and past every episode TMDB lists, and a season TMDB does not list.
        assert_eq!(card(vec![season(1, 8)], episode(1, 10)), (Some(8), Some(8)));
        assert_eq!(
            card(vec![season(1, 10), season(2, 10)], episode(3, 5)),
            (Some(20), Some(20))
        );
        // Nothing has aired when TMDB lists no last episode.
        assert_eq!(
            card(vec![season(1, 8)], serde_json::Value::Null),
            (Some(0), Some(8))
        );
        let no_key = parse_title_card(
            &serde_json::json!({"name":"Show","seasons":[season(1, 8)]}),
            MediaType::Show,
        );
        assert_eq!(
            (no_key.aired_episode_count, no_key.episode_count),
            (Some(0), Some(8))
        );
        // A last episode that cannot be read gives no count: no episode number, no season
        // number, or a special, which says nothing of the regular episodes.
        for last in [
            serde_json::json!({"season_number":1}),
            serde_json::json!({"episode_number":3}),
            serde_json::json!({"season_number":1,"episode_number":null}),
            episode(0, 2),
        ] {
            assert_eq!(
                card(vec![season(1, 8)], last.clone()),
                (None, Some(8)),
                "{last}"
            );
        }
        // Specials are in neither number.
        assert_eq!(
            card(
                vec![season(0, 50), season(1, 8), season(2, 6)],
                episode(1, 8)
            ),
            (Some(8), Some(14))
        );
        assert_eq!(
            card(
                vec![season(0, 3), season(1, 12), season(2, 12)],
                episode(2, 20)
            ),
            (Some(20), Some(24))
        );
        // A show that lists no seasons has neither number, and a movie never has one.
        let no_seasons = parse_title_card(
            &serde_json::json!({"name":"Show","last_episode_to_air":episode(1, 2)}),
            MediaType::Show,
        );
        assert_eq!(
            (no_seasons.aired_episode_count, no_seasons.episode_count),
            (None, None)
        );
        let movie = parse_title_card(
            &serde_json::json!({"title":"Film","seasons":[season(1, 8)],"last_episode_to_air":episode(1, 2)}),
            MediaType::Movie,
        );
        assert_eq!(
            (movie.aired_episode_count, movie.episode_count),
            (None, None)
        );
    }

    /// When the last episode to air is a special, the count runs to the episode before the next
    /// one to air. An episode number is read as numbered straight through only when it is above
    /// the episodes of the seasons before its own.
    #[test]
    fn parse_title_card_counts_past_a_special_and_reads_straight_through_numbers_with_care() {
        let season = |number: u64, count: u64| serde_json::json!({"season_number":number,"episode_count":count});
        let episode = |season: u64, episode: u64| serde_json::json!({"season_number":season,"episode_number":episode});
        let aired =
            |seasons: Vec<serde_json::Value>, last: serde_json::Value, next: serde_json::Value| {
                parse_title_card(
                    &serde_json::json!({"name":"Show","seasons":seasons,
                    "last_episode_to_air":last,"next_episode_to_air":next}),
                    MediaType::Show,
                )
                .aired_episode_count
            };
        let with_specials = || vec![season(0, 3), season(1, 8), season(2, 6)];

        // A special aired between seasons 1 and 2, and season 2 starts next: all of season 1.
        assert_eq!(
            aired(with_specials(), episode(0, 3), episode(2, 1)),
            Some(8)
        );
        // A special aired during season 1, and its episode 5 is next.
        assert_eq!(
            aired(with_specials(), episode(0, 3), episode(1, 5)),
            Some(4)
        );
        // Never above the total: the next episode is in a season TMDB does not list.
        assert_eq!(
            aired(with_specials(), episode(0, 3), episode(3, 1)),
            Some(14)
        );
        // With no next episode, one that cannot be read, or another special, there is no count.
        for next in [
            serde_json::Value::Null,
            serde_json::json!({"season_number":2}),
            episode(0, 4),
        ] {
            assert_eq!(
                aired(with_specials(), episode(0, 3), next.clone()),
                None,
                "{next}"
            );
        }
        // Seasons of 20 and 5, with episode 8 of season 2 the last to air: 8 is above the
        // season's count but not above the 20 before it, so it is read season by season (28),
        // and never above the 25 listed.
        assert_eq!(
            aired(
                vec![season(1, 20), season(2, 5)],
                episode(2, 8),
                serde_json::Value::Null
            ),
            Some(25)
        );
    }

    /// A show's card holds the season of its last episode to air and whether that season lists
    /// episodes that have not aired, from the same `last_episode_to_air` as the aired count.
    #[test]
    fn parse_title_card_reads_the_season_of_the_last_episode_to_air() {
        let season = |number: u64, count: u64| serde_json::json!({"season_number":number,"episode_count":count});
        let episode = |season: u64, episode: u64| serde_json::json!({"season_number":season,"episode_number":episode});
        let last_season = |v: serde_json::Value| parse_title_card(&v, MediaType::Show).last_season;
        let card = |seasons: Vec<serde_json::Value>, last: serde_json::Value| {
            last_season(
                serde_json::json!({"name":"Show","seasons":seasons,"last_episode_to_air":last}),
            )
        };
        // The season, whether more of it is to air, and whether TMDB lists the season after it.
        let at = |season: u32, more_to_air: bool, next_season_listed: bool| {
            Some(LastSeason {
                season,
                more_to_air,
                next_season_listed,
            })
        };

        // TMDB's tv 108545: season 1 of 8 aired, season 2 first airs on 14 January 2027.
        assert_eq!(
            last_season(
                serde_json::json!({"name":"Show","status":"Returning Series",
                "seasons":[{"season_number":1,"episode_count":8},{"season_number":2,"episode_count":6}],
                "last_episode_to_air":{"season_number":1,"episode_number":8,"air_date":"2024-03-28"},
                "next_episode_to_air":{"season_number":2,"episode_number":1,"air_date":"2027-01-14"}})
            ),
            at(1, false, true)
        );
        // TMDB's tv 118642: season 1 of 8 aired, season 2 listed with no episode and no date.
        assert_eq!(
            last_season(
                serde_json::json!({"name":"Show","status":"Returning Series",
                "seasons":[{"season_number":1,"episode_count":8},
                           {"season_number":2,"episode_count":0,"air_date":null}],
                "last_episode_to_air":{"season_number":1,"episode_number":8,"air_date":"2024-05-02"},
                "next_episode_to_air":null})
            ),
            at(1, false, true)
        );
        // A season under way, and one numbered straight through, under way and finished.
        assert_eq!(card(vec![season(1, 10)], episode(1, 3)), at(1, true, false));
        assert_eq!(
            card(vec![season(1, 10), season(2, 10)], episode(2, 3)),
            at(2, true, false)
        );
        assert_eq!(
            card(vec![season(1, 12), season(2, 12)], episode(2, 20)),
            at(2, true, false)
        );
        assert_eq!(
            card(vec![season(1, 12), season(2, 12)], episode(2, 24)),
            at(2, false, false)
        );
        // An episode number above its season's count but not above the seasons before is read
        // season by season: episode 8 of a season of 5 has none more to air.
        assert_eq!(
            card(vec![season(1, 20), season(2, 5)], episode(2, 8)),
            at(2, false, false)
        );
        // All four listed episodes aired, and the next season listed or not.
        assert_eq!(
            card(vec![season(1, 4), season(2, 0)], episode(1, 4)),
            at(1, false, true)
        );
        assert_eq!(card(vec![season(1, 4)], episode(1, 4)), at(1, false, false));
        // Specials are not a season here.
        assert_eq!(
            card(vec![season(0, 5), season(1, 8)], episode(1, 8)),
            at(1, false, false)
        );
        // Nothing aired is season 0, with nothing more of it to air; season 1 comes after it.
        assert_eq!(
            card(vec![season(1, 8)], serde_json::Value::Null),
            at(0, false, true)
        );
        // The record cannot tell: a last episode that cannot be read, one in a season TMDB does
        // not list or lists with no episode count, a show that lists no seasons, and a movie.
        assert_eq!(
            card(
                vec![season(1, 8), serde_json::json!({"season_number":2})],
                episode(2, 1)
            ),
            None
        );
        for last in [
            serde_json::json!({"season_number":1}),
            serde_json::json!({"episode_number":3}),
            episode(0, 2),
            episode(3, 1),
        ] {
            assert_eq!(card(vec![season(1, 8)], last.clone()), None, "{last}");
        }
        assert_eq!(
            last_season(serde_json::json!({"name":"Show","last_episode_to_air":episode(1, 2)})),
            None
        );
        let movie = parse_title_card(
            &serde_json::json!({"title":"Film","seasons":[season(1, 8)],"last_episode_to_air":episode(1, 2)}),
            MediaType::Movie,
        );
        assert_eq!(movie.last_season, None);
    }

    /// `next_episode_to_air` gives a show's next episode when it has a season, an episode and a
    /// real date. A movie has none, whatever the response holds.
    #[test]
    fn parse_title_card_reads_the_next_episode_of_a_show() {
        let next = |v: serde_json::Value| {
            parse_title_card(
                &serde_json::json!({"name":"Show","next_episode_to_air":v}),
                MediaType::Show,
            )
            .next_episode
        };
        let full =
            serde_json::json!({"season_number":1,"episode_number":5,"air_date":"2026-11-30"});
        assert_eq!(
            next(full.clone()),
            Some(NextEpisode {
                season: 1,
                episode: 5,
                air_date: "2026-11-30".into()
            })
        );
        for gap in [
            serde_json::Value::Null,
            serde_json::json!({"season_number":1,"episode_number":5,"air_date":null}),
            serde_json::json!({"season_number":1,"episode_number":5,"air_date":"soon"}),
            serde_json::json!({"season_number":1,"episode_number":5,"air_date":"2026-13-40"}),
            serde_json::json!({"season_number":1,"air_date":"2026-11-30"}),
            serde_json::json!({"episode_number":5,"air_date":"2026-11-30"}),
        ] {
            assert_eq!(next(gap.clone()), None, "{gap}");
        }
        let movie = parse_title_card(
            &serde_json::json!({"title":"Film","next_episode_to_air":full}),
            MediaType::Movie,
        );
        assert_eq!(movie.next_episode, None);
    }

    /// The trailer is the first official YouTube trailer TMDB lists, else the first YouTube
    /// trailer. Other sites, other kinds of video and a key that is no YouTube id are passed over.
    #[test]
    fn parse_title_card_picks_the_official_youtube_trailer() {
        let key = |videos: serde_json::Value| {
            parse_title_card(
                &serde_json::json!({"title":"Film","videos":{"results":videos}}),
                MediaType::Movie,
            )
            .trailer_key
        };
        let video = |site: &str, kind: &str, key: &str, official: bool| serde_json::json!({"site":site,"type":kind,"key":key,"official":official});
        assert_eq!(
            key(serde_json::json!([
                video("YouTube", "Teaser", "teaser00001", true),
                video("Vimeo", "Trailer", "12345678", true),
                video("YouTube", "Trailer", "fanmade0001", false),
                video("YouTube", "Trailer", "official_-1", true),
                video("YouTube", "Trailer", "official002", true),
            ]))
            .as_deref(),
            Some("official_-1")
        );
        assert_eq!(
            key(serde_json::json!([
                video("YouTube", "Featurette", "feature0001", true),
                video("YouTube", "Trailer", "fanmade0001", false),
                video("YouTube", "Trailer", "fanmade0002", false),
            ]))
            .as_deref(),
            Some("fanmade0001")
        );
        for bad in [
            "",
            "a b",
            "x\"y",
            "abc?list=1",
            "a/b",
            "waytoolongforayoutubeid",
        ] {
            assert_eq!(
                key(serde_json::json!([video("YouTube", "Trailer", bad, true)])),
                None,
                "{bad}"
            );
        }
        assert_eq!(key(serde_json::json!([])), None);
        let none = parse_title_card(&serde_json::json!({"title":"Film"}), MediaType::Movie);
        assert_eq!(none.trailer_key, None);
    }

    #[test]
    fn parse_title_card_reads_a_movie_and_tolerates_gaps() {
        let v = serde_json::json!({"title":"Sintel","release_date":"2010-09-27","status":"Released",
            "overview":"A girl.","poster_path":null,"external_ids":{"imdb_id":""}});
        let c = parse_title_card(&v, MediaType::Movie);
        assert_eq!(
            (c.title.as_str(), c.year.as_deref()),
            ("Sintel", Some("2010"))
        );
        assert_eq!((c.status, c.episode_count), (None, None));
        assert_eq!((c.poster_path, c.imdb_id), (None, None));
        let empty = parse_title_card(&serde_json::json!({}), MediaType::Show);
        assert_eq!((empty.year, empty.episode_count), (None, None));
    }

    #[tokio::test]
    async fn title_card_makes_one_request_with_external_ids_and_videos() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![(
            "/movie/45745?api_key=k&append_to_response=external_ids%2Cvideos",
            Reply::json(r#"{"title":"Sintel","release_date":"2010-09-27","external_ids":{"imdb_id":"tt1727587"},
                "videos":{"results":[{"site":"YouTube","type":"Trailer","key":"eRsGyueVLvQ","official":true}]}}"#),
        )])
        .await;
        let c = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let card = c.title_card(45745, MediaType::Movie).await.unwrap();
        assert_eq!(card.imdb_id.as_deref(), Some("tt1727587"));
        assert_eq!(card.trailer_key.as_deref(), Some("eRsGyueVLvQ"));
        assert_eq!(server.requests().len(), 1);
    }

    /// A film's card holds the collection TMDB names for it, when that has an id and a name. A
    /// show has none, whatever its answer holds.
    #[test]
    fn parse_title_card_reads_the_collection_of_a_film() {
        let of = |answer: &str, kind: MediaType| {
            parse_title_card(&serde_json::from_str(answer).unwrap(), kind).collection
        };
        let in_one = r#"{"title":"Eagles of the Republic",
            "belongs_to_collection":{"id":1729197,"name":"The Cairo Trilogy"}}"#;
        assert_eq!(
            of(in_one, MediaType::Movie),
            Some(CollectionRef {
                id: 1729197,
                name: "The Cairo Trilogy".into()
            })
        );
        assert_eq!(of(in_one, MediaType::Show), None);
        for in_none in [
            r#"{"title":"A","belongs_to_collection":null}"#,
            r#"{"title":"A"}"#,
            r#"{"title":"A","belongs_to_collection":{"id":7,"name":"  "}}"#,
            r#"{"title":"A","belongs_to_collection":{"id":7}}"#,
            r#"{"title":"A","belongs_to_collection":{"name":"The Cairo Trilogy"}}"#,
        ] {
            assert_eq!(of(in_none, MediaType::Movie), None, "{in_none}");
        }
    }

    /// The collection 7 a client reads when TMDB answers `body` for it.
    async fn collection_from(body: &str) -> Result<Collection, reqwest::Error> {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![("/collection/7?api_key=k", Reply::json(body))]).await;
        TmdbClient::with_base_url("k".into(), server.base_url.clone())
            .unwrap()
            .collection(7)
            .await
    }

    fn film_ids(collection: &Collection) -> Vec<u64> {
        collection.films.iter().map(|f| f.id).collect()
    }

    /// A collection's films come in order of release whatever order TMDB lists them in, those with
    /// no date last. Films of one date, or with none, keep TMDB's order among themselves.
    #[tokio::test]
    async fn a_collections_films_come_in_order_of_release() {
        let cairo = collection_from(
            r#"{"id":7,"name":"The Cairo Trilogy","overview":"Three films.","poster_path":"/c.jpg",
                "parts":[
                {"id":4,"title":"Eagles of the Republic","release_date":"2025-08-15","media_type":"movie"},
                {"id":9,"title":"The Fourth","release_date":"","media_type":"movie"},
                {"id":1,"title":"The Nile Hilton Incident","release_date":"2017-08-25","media_type":"movie"},
                {"id":3,"title":"Cairo Conspiracy","release_date":"2022-05-20","media_type":"movie"}]}"#,
        )
        .await
        .unwrap();
        assert_eq!(film_ids(&cairo), [1, 3, 4, 9]);
        assert_eq!(
            (cairo.id, cairo.name.as_str(), cairo.overview.as_str()),
            (7, "The Cairo Trilogy", "Three films.")
        );
        assert_eq!(cairo.poster_path.as_deref(), Some("/c.jpg"));

        let undated = collection_from(
            r#"{"id":7,"name":"C","overview":null,"poster_path":null,"parts":[
                {"id":8,"title":"Later","release_date":null},
                {"id":2,"title":"Sooner"},
                {"id":5,"title":"Dated","release_date":"2020-01-01"}]}"#,
        )
        .await
        .unwrap();
        assert_eq!(film_ids(&undated), [5, 8, 2]);
        assert_eq!((undated.overview.as_str(), undated.poster_path), ("", None));

        let same_day = collection_from(
            r#"{"id":7,"name":"C","parts":[
                {"id":8,"title":"B","release_date":"2020-01-01"},
                {"id":5,"title":"C","release_date":"2020-01-01"},
                {"id":6,"title":"A","release_date":"2020-01-01"},
                {"id":9,"title":"D","release_date":"2019-12-31"}]}"#,
        )
        .await
        .unwrap();
        assert_eq!(film_ids(&same_day), [9, 8, 5, 6]);
    }

    /// Of what TMDB lists in a collection, only a film with a name counts, and each film once.
    #[tokio::test]
    async fn a_part_with_no_name_a_repeat_or_a_show_is_left_out() {
        let collection = collection_from(
            r#"{"id":7,"name":"C","parts":[
                {"id":1,"title":"A","media_type":"movie"},
                {"id":1,"title":"A","media_type":"movie"},
                {"id":2,"title":null,"media_type":"movie"},
                {"id":3,"name":"C","media_type":"tv"},
                {"id":4,"title":"D","media_type":"movie"},
                {"id":5,"title":" ","media_type":"movie"},
                {"id":6,"media_type":"movie"}]}"#,
        )
        .await
        .unwrap();
        assert_eq!(film_ids(&collection), [1, 4]);
    }

    /// TMDB's 404 for a number it has no collection for is a verdict on that number: it is asked
    /// once, and the caller can tell it from an outage.
    #[tokio::test]
    async fn a_collection_tmdb_does_not_know_is_a_permanent_error() {
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let e = tmdb.collection(7).await.unwrap_err();
        assert!(error_is_permanent(&e), "{e}");
        assert_eq!(server.requests(), ["/collection/7?api_key=k"]);
    }

    /// An answer with no list in it is a failed read, for a collection and for a search, so it
    /// never passes for a collection of no films or a search that found nothing.
    #[tokio::test]
    async fn a_collection_answer_with_no_list_is_an_error_and_an_empty_list_is_not() {
        use crate::test_loopback::routes::{spawn, Reply};
        let e = collection_from(r#"{"id":7,"name":"C"}"#).await.unwrap_err();
        assert!(!error_is_permanent(&e), "{e}");
        let empty = collection_from(r#"{"id":7,"name":"C","parts":[]}"#).await;
        assert!(empty.unwrap().films.is_empty());

        let server = spawn(vec![
            ("/search/collection?api_key=k&query=a", Reply::json("{}")),
            (
                "/search/collection?api_key=k&query=b",
                Reply::json(r#"{"results":[]}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let e = tmdb.search_collections("a").await.unwrap_err();
        assert!(!error_is_permanent(&e), "{e}");
        assert!(tmdb.search_collections("b").await.unwrap().is_empty());
    }

    /// A search for collections asks TMDB once, with the words as they are given, and keeps
    /// TMDB's order. A result with no name or no id is left out.
    #[tokio::test]
    async fn a_search_for_collections_reads_its_first_page() {
        use crate::test_loopback::routes::{spawn, Reply};
        let target = "/search/collection?api_key=k&query=cairo+trilogy";
        let server = spawn(vec![(
            target,
            Reply::json(
                r#"{"page":1,"total_pages":2,"total_results":23,"results":[
                    {"id":1729197,"name":"The Cairo Trilogy","poster_path":"/c.jpg"},
                    {"id":11,"name":" ","poster_path":null},
                    {"name":"No number"},
                    {"id":12,"name":"Cairo Trilogy","poster_path":null}]}"#,
            ),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let found = tmdb.search_collections("cairo trilogy").await.unwrap();
        assert_eq!(
            found,
            [
                CollectionFound {
                    id: 1729197,
                    name: "The Cairo Trilogy".into(),
                    poster_path: Some("/c.jpg".into()),
                },
                CollectionFound {
                    id: 12,
                    name: "Cairo Trilogy".into(),
                    poster_path: None,
                },
            ]
        );
        assert_eq!(server.requests(), [target]);
    }

    #[tokio::test]
    async fn poster_fetches_bytes_and_errors_on_a_bad_status() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![("/w185/abc.jpg", Reply::json("IMG"))]).await;
        let mut c = TmdbClient::offline().await;
        c.image_base = server.base_url.clone();
        assert_eq!(&c.poster("w185", "abc.jpg").await.unwrap()[..], b"IMG");
        assert!(c.poster("w185", "missing.jpg").await.is_err());
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_poster_over_the_size_limit_is_refused() {
        use crate::test_loopback::routes::{spawn, Reply};
        let at_limit = "x".repeat(MAX_POSTER_BYTES);
        let over = "x".repeat(MAX_POSTER_BYTES + 1);
        let server = spawn(vec![
            ("/w185/ok.jpg", Reply::json(&at_limit)),
            ("/w185/big.jpg", Reply::json(&over)),
        ])
        .await;
        let mut c = TmdbClient::offline().await;
        c.image_base = server.base_url.clone();
        assert_eq!(
            c.poster("w185", "ok.jpg").await.unwrap().len(),
            MAX_POSTER_BYTES
        );
        assert!(c.poster("w185", "big.jpg").await.is_err());
    }

    /// A reply with no `Content-Length` is read only up to the limit.
    #[tokio::test]
    async fn a_poster_with_no_length_stops_being_read_past_the_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                        .await;
                    // Writes until the client hangs up.
                    let chunk = vec![b'x'; 64 * 1024];
                    while sock.write_all(&chunk).await.is_ok() {}
                });
            }
        });
        let mut c = TmdbClient::offline().await;
        c.image_base = base;
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            c.poster("w185", "endless.jpg"),
        )
        .await;
        assert!(read.expect("the read stopped at the limit").is_err());
    }

    #[tokio::test]
    async fn an_oversized_poster_is_reported_as_too_large() {
        use crate::test_loopback::routes::{spawn, Reply};
        let over = "x".repeat(MAX_POSTER_BYTES + 1);
        let server = spawn(vec![("/w185/big.jpg", Reply::json(&over))]).await;
        let mut c = TmdbClient::offline().await;
        c.image_base = server.base_url.clone();
        let error = c.poster("w185", "big.jpg").await.unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
        let missing = c.poster("w185", "none.jpg").await.unwrap_err();
        assert!(!missing.to_string().contains("too large"), "{missing}");
    }

    #[tokio::test]
    async fn poster_refuses_a_path_that_could_leave_the_image_directory() {
        use crate::test_loopback::routes::spawn;
        let server = spawn(Vec::new()).await;
        let mut c = TmdbClient::offline().await;
        c.image_base = server.base_url.clone();
        for (size, file) in [
            ("w185", "../x.jpg"),
            ("w185", "a/b.jpg"),
            ("w185", "a.jpg?x=1"),
            ("../w185", "a.jpg"),
            ("w/185", "a.jpg"),
            ("w185", ""),
        ] {
            assert!(c.poster(size, file).await.is_err(), "{size} {file}");
        }
        assert!(server.requests().is_empty());
    }

    /// `track_search_failures` tells a failed search (here a `404`) from a genuine empty result, and
    /// a search outside its scope (or in another task) is not counted.
    #[tokio::test]
    async fn track_search_failures_reports_a_failed_search_but_not_an_empty_result() {
        use crate::test_loopback::routes::{spawn, Reply};
        let ok = spawn(vec![(
            "/search/movie?api_key=k&query=Zzqx",
            Reply::json(r#"{"results":[]}"#),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), ok.base_url.clone()).unwrap();
        let (out, failed) = track_search_failures(tmdb.search_movie("Zzqx", None)).await;
        assert!(matches!(out, SearchOutcome::Results(ref v) if v.is_empty()));
        assert!(!failed, "an empty result is a genuine no-match");

        let (out, failed) = track_search_failures(tmdb.search_tv("Zzqx", None)).await;
        assert!(matches!(out, SearchOutcome::Unavailable));
        assert!(failed, "an unanswered search is a failure");

        // Outside a scope a failure is simply not tracked (and must not panic).
        assert!(matches!(
            tmdb.search_tv("Zzqx", None).await,
            SearchOutcome::Unavailable
        ));
        assert_eq!(ok.hits("/search/movie"), 1);
    }

    #[test]
    fn tmdb_response_drops_a_malformed_row_but_keeps_valid_results() {
        // One bad element (missing `id`, or a `vote_count` that isn't a non-negative int) must NOT
        // sink the whole page: the valid rows survive and identification still sees the good match.
        let json = r#"{"results":[
            {"title":"Good","id":42},
            {"title":"NoIdRow","popularity":9.9},
            {"id":9,"title":"NullVotes","vote_count":null,"vote_average":null},
            {"id":11,"title":"BadVotes","vote_count":-1},
            {"id":7,"title":"AlsoGood","vote_count":100,"vote_average":8.1}
        ]}"#;
        let resp: TmdbResponse = serde_json::from_str(json).unwrap();
        let ids: Vec<u64> = resp.results.iter().map(|r| r.id).collect();
        // 42 & 7 (fully valid) and 9 (null votes → Option::None) survive; the id-less row and the
        // negative-vote_count row (11) are dropped rather than failing the whole page.
        assert_eq!(ids, vec![42, 9, 7]);
    }

    #[test]
    fn search_outcome_into_results_flags_only_unavailable() {
        // A genuine (possibly empty) result set leaves the flag untouched — an empty vec is a real
        // "no match", not an outage, so identification keeps trying its fallback stages.
        let mut flag = false;
        assert!(SearchOutcome::Results(Vec::new())
            .into_results(&mut flag)
            .is_empty());
        assert!(!flag, "an empty result set is NOT unavailable");

        let one = SearchOutcome::Results(vec![TmdbSearchResult {
            id: 42,
            title: "X".into(),
            original_title: None,
            release_date: None,
            popularity: 0.0,
            vote_average: None,
            vote_count: None,
            poster_path: None,
            overview: None,
        }]);
        assert_eq!(one.into_results(&mut flag).len(), 1);
        assert!(!flag);

        // A failed request sets the flag (so `identify_name` short-circuits the rest of its ladder)
        // and still yields an empty result set. Once set, a later Results must not clear it.
        assert!(SearchOutcome::Unavailable
            .into_results(&mut flag)
            .is_empty());
        assert!(flag, "a failed search must flag unavailable");
        let _ = SearchOutcome::Results(Vec::new()).into_results(&mut flag);
        assert!(flag, "the unavailable flag is sticky across later searches");
    }

    #[tokio::test]
    async fn find_by_imdb_rejects_a_malformed_id_without_a_request() {
        // A malformed id short-circuits to Ok(None) before any request — no path interpolation.
        // The client points at a loopback server, which must see no request at all.
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let c = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        assert_eq!(c.find_by_imdb("../evil").await.unwrap(), None);
        assert_eq!(c.find_by_imdb("").await.unwrap(), None);
        // Prefix but no digits.
        assert_eq!(c.find_by_imdb("tt").await.unwrap(), None);
        // Non-digit tail.
        assert_eq!(c.find_by_imdb("tt12a34").await.unwrap(), None);
        assert_eq!(server.requests(), Vec::<String>::new(), "no TMDB request");
        // Well-formed ids pass the shape gate (this asserts the guard, not the network round-trip).
        assert!(is_well_formed_imdb_id("tt0111161"));
        assert!(is_well_formed_imdb_id("tt15239678"));
    }

    /// A page of a search carries TMDB's totals beside its titles. The first page is asked for
    /// with no page number, as identification has always asked, and a later one by its number; a
    /// year goes to each kind's own filter. A search TMDB does not answer gives no page, and counts
    /// as a failed search.
    #[tokio::test]
    async fn a_search_page_reads_tmdbs_totals_and_asks_for_a_later_page_by_number() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/search/movie?api_key=k&query=Family",
                Reply::json(
                    r#"{"page":1,"total_pages":151,"total_results":3004,
                    "results":[{"id":1,"title":"Family One"},{"id":2,"title":"Family Two"}]}"#,
                ),
            ),
            (
                "/search/movie?api_key=k&query=Family&page=3",
                Reply::json(
                    r#"{"page":3,"total_pages":151,"total_results":3004,
                    "results":[{"id":41,"title":"Family Forty-One"}]}"#,
                ),
            ),
            (
                "/search/movie?api_key=k&query=Family&primary_release_year=2024",
                Reply::json(
                    r#"{"page":1,"total_pages":8,"total_results":146,
                    "results":[{"id":979356,"title":"Family"}]}"#,
                ),
            ),
            (
                "/search/tv?api_key=k&query=Family&first_air_date_year=2024&page=2",
                Reply::json(r#"{"page":2,"total_pages":2,"total_results":27,"results":[]}"#),
            ),
            (
                "/search/tv?api_key=k&query=Old",
                Reply::json(r#"{"results":[{"id":5,"name":"Old Show"}]}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();

        let first = tmdb
            .search_page(MediaType::Movie, "Family", None, 1)
            .await
            .expect("an answer");
        assert_eq!((first.total_pages, first.total_results), (151, 3004));
        let ids: Vec<u64> = first.results.iter().map(|r| r.id).collect();
        assert_eq!(ids, [1, 2]);
        let third = tmdb
            .search_page(MediaType::Movie, "Family", None, 3)
            .await
            .expect("an answer");
        assert_eq!(third.results[0].title, "Family Forty-One");
        let year = tmdb
            .search_page(MediaType::Movie, "Family", Some("2024"), 1)
            .await
            .expect("an answer");
        assert_eq!((year.total_pages, year.total_results), (8, 146));
        assert_eq!(year.results[0].id, 979356);
        let shows = tmdb
            .search_page(MediaType::Show, "Family", Some("2024"), 2)
            .await
            .expect("an answer");
        assert_eq!((shows.total_pages, shows.total_results), (2, 27));
        // An answer without TMDB's totals has none: no further page is known of.
        let bare = tmdb
            .search_page(MediaType::Show, "Old", None, 1)
            .await
            .expect("an answer");
        assert_eq!((bare.total_pages, bare.total_results), (0, 0));
        assert_eq!(bare.results[0].title, "Old Show");

        let (none, failed) =
            track_search_failures(tmdb.search_page(MediaType::Show, "Nobody", None, 1)).await;
        assert!(none.is_none());
        assert!(failed, "an unanswered page is a failed search");
        assert_eq!(server.requests().len(), 6, "{:?}", server.requests());
    }

    /// `find_title_by_imdb` asks TMDB's find once and gives the film or show it names, with what a
    /// card needs: its name, date, poster and overview. A film wins over a show, a number TMDB
    /// knows no title for gives none, and a malformed one is refused without a request.
    #[tokio::test]
    async fn find_title_by_imdb_gives_the_title_a_number_names() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/find/tt30334316?api_key=k&external_source=imdb_id",
                Reply::json(
                    r#"{"movie_results":[{"id":1686046,"title":"Aval","release_date":"2026-01-30",
                    "poster_path":"/aval.jpg","overview":"A film.","popularity":0.19}],
                    "person_results":[],"tv_results":[],"tv_episode_results":[]}"#,
                ),
            ),
            (
                "/find/tt0944947?api_key=k&external_source=imdb_id",
                Reply::json(
                    r#"{"movie_results":[],"tv_results":[{"id":1399,"name":"Game of Thrones",
                    "first_air_date":"2011-04-17","poster_path":"/got.jpg"}]}"#,
                ),
            ),
            (
                "/find/tt0000002?api_key=k&external_source=imdb_id",
                Reply::json(r#"{"movie_results":[],"person_results":[{"id":3}],"tv_results":[]}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let (kind, film) = tmdb
            .find_title_by_imdb("tt30334316")
            .await
            .unwrap()
            .expect("a film");
        assert_eq!(kind, MediaType::Movie);
        assert_eq!((film.id, film.title.as_str()), (1686046, "Aval"));
        assert_eq!(film.release_date.as_deref(), Some("2026-01-30"));
        assert_eq!(film.poster_path.as_deref(), Some("/aval.jpg"));
        assert_eq!(film.overview.as_deref(), Some("A film."));
        let (kind, show) = tmdb
            .find_title_by_imdb("tt0944947")
            .await
            .unwrap()
            .expect("a show");
        assert_eq!(kind, MediaType::Show);
        assert_eq!((show.id, show.title.as_str()), (1399, "Game of Thrones"));
        assert_eq!(show.release_date.as_deref(), Some("2011-04-17"));
        assert!(tmdb
            .find_title_by_imdb("tt0000002")
            .await
            .unwrap()
            .is_none());
        assert!(tmdb.find_title_by_imdb("tt12a").await.unwrap().is_none());
        // A number TMDB answers with an error is an error, not "no such title".
        assert!(tmdb.find_title_by_imdb("tt0000003").await.is_err());
        assert_eq!(server.requests().len(), 4, "{:?}", server.requests());
    }

    #[test]
    fn synthetic_exhausted_error_is_a_bad_gateway_error_not_a_panic() {
        // Actually executes the exhausted-retries fallback (the source-grep test below only
        // checks the text). It must return an error carrying 502, never panic.
        let err = synthetic_exhausted_error();
        assert!(err.is_status());
        assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_GATEWAY));
        // The log line names the cause, not reqwest's placeholder URL.
        let shown = err.to_string();
        assert!(shown.contains("all attempts exhausted"), "{shown}");
        assert!(!shown.contains("no.url.provided"), "{shown}");
    }

    #[test]
    fn fetch_with_retry_no_panic_on_exhausted_retries() {
        // Verify that the old `.expect()` panic path has been replaced with
        // a synthetic error. If someone reintroduces the pattern in the retry
        // loop fallback, this test will fail.
        // Split the search string so this test doesn't self-match.
        let needle = ["last_error", ".expect("].concat();
        let source = include_str!("tmdb_client.rs");
        assert!(
            !source.contains(&needle),
            "tmdb_client.rs fetch_with_retry must not use .expect() on last_error — \
             use a synthetic error response instead to avoid panicking when all \
             attempts are exhausted by retryable status codes"
        );
    }

    /// Loopback server that replies to every request with `status` and counts the requests it saw.
    async fn spawn_counting_status(
        status: u16,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = counter.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..12 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let head = format!("HTTP/1.1 {} STATUS\r\nContent-Length: 0\r\n\r\n", status);
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        (format!("http://{}/", addr), counter)
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_with_retry_surfaces_real_5xx_status_after_exhaustion() {
        // A persistent retryable 5xx must, on exhaustion, surface the REAL status (503) rather
        // than the synthetic 502 fallback — otherwise a sustained TMDB outage would be
        // misattributed as a bad gateway. `start_paused` auto-advances the backoff sleeps so the
        // 10 attempts complete instantly. Mirrors rd_client's analogous regression test.
        let (url, counter) = spawn_counting_status(503).await;
        let client = TmdbClient::new("k".into()).unwrap();
        let r: Result<serde_json::Value, _> =
            client.fetch_with_retry(|_| client.client.get(&url)).await;
        let err = r.expect_err("a persistent 503 must surface as an error");
        assert_eq!(
            err.status(),
            Some(reqwest::StatusCode::SERVICE_UNAVAILABLE),
            "the surfaced error must carry the real 503, not the synthetic 502 fallback"
        );
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            10,
            "a retryable 5xx must be retried for the full attempt budget"
        );
    }

    /// TMDB is waited for however long it asks, up to five minutes a time. The refusal that then
    /// comes is logged with the attempt it ended.
    #[tokio::test(start_paused = true)]
    async fn a_long_retry_after_waits_five_minutes_and_a_refusal_is_logged_with_its_attempt() {
        use crate::test_loopback::{serve, Reply, Step};
        let throttled = Reply::json(429, "").header("Retry-After", "900");
        let server = serve(vec![Step::Reply(throttled), Step::status(401)], None).await;
        let client = TmdbClient::with_base_url("k".into(), server.base.clone()).unwrap();
        let asked = Instant::now();
        let (answer, logs) =
            crate::test_log::capture_async(tracing::Level::WARN, client.check_key()).await;
        assert_eq!(
            answer.unwrap_err().status(),
            Some(reqwest::StatusCode::UNAUTHORIZED)
        );
        let waited = asked.elapsed();
        assert!(
            (Duration::from_secs(300)..Duration::from_secs(301)).contains(&waited),
            "{waited:?}"
        );
        assert!(
            logs.contains("TMDB API client error (attempt 2/10)"),
            "{logs}"
        );
    }

    #[test]
    fn tmdb_response_deserializes_without_results_field() {
        // TMDB might return a response without a results key (e.g., error responses
        // that happen to return 200, or API format changes). With #[serde(default)],
        // this deserializes with an empty results vec instead of failing.
        let json = r#"{}"#;
        let resp: super::TmdbResponse = serde_json::from_str(json).unwrap();
        assert!(resp.results.is_empty());
    }

    #[test]
    fn tmdb_response_tolerates_null_popularity_and_missing_title() {
        // A present `popularity: null` (or a result missing title/name) must NOT fail the whole
        // page decode — it defaults, so every other result on the page survives.
        let json = r#"{"results": [
            {"id": 1, "title": "Good", "popularity": null},
            {"id": 2, "popularity": 12.5}
        ]}"#;
        let resp: super::TmdbResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            resp.results.len(),
            2,
            "no result lost to a null/missing field"
        );
        assert_eq!(resp.results[0].popularity, 0.0, "null popularity → default");
        assert_eq!(
            resp.results[1].title, "",
            "missing title → empty (ignored), not a decode error"
        );
    }

    #[test]
    fn tmdb_search_result_handles_missing_optional_fields() {
        // TMDB results may have null or missing optional fields
        let json = r#"{"id": 456, "title": "Minimal"}"#;
        let result: super::TmdbSearchResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.id, 456);
        assert_eq!(result.title, "Minimal");
        assert!(result.original_title.is_none());
        assert!(result.release_date.is_none());
        assert_eq!(result.popularity, 0.0);
        assert!(result.vote_average.is_none());
        assert!(result.vote_count.is_none());
    }

    #[test]
    fn tmdb_search_result_ignores_unknown_fields() {
        // TMDB may add new fields. Verify serde ignores them.
        let json = r#"{
            "id": 789,
            "title": "Test",
            "adult": false,
            "genre_ids": [28, 12],
            "backdrop_path": "/some/path.jpg"
        }"#;
        let result: super::TmdbSearchResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.id, 789);
        assert_eq!(result.title, "Test");
    }

    #[test]
    fn parse_find_response_extracts_tmdb_id_and_kind() {
        let json = serde_json::json!({ "movie_results": [{"id": 27205}], "tv_results": [] });
        assert_eq!(
            super::parse_find_response(&json),
            Some((27205, crate::vfs::MediaType::Movie))
        );
        let json2 = serde_json::json!({ "movie_results": [], "tv_results": [{"id": 1396}] });
        assert_eq!(
            super::parse_find_response(&json2),
            Some((1396, crate::vfs::MediaType::Show))
        );
        let empty = serde_json::json!({"movie_results": [], "tv_results": []});
        assert_eq!(super::parse_find_response(&empty), None);
    }

    #[test]
    fn parse_external_ids_extracts_imdb() {
        let json = serde_json::json!({"imdb_id": "tt0816692"});
        assert_eq!(
            super::parse_external_ids(&json),
            Some("tt0816692".to_string())
        );
        let none = serde_json::json!({"imdb_id": serde_json::Value::Null});
        assert_eq!(super::parse_external_ids(&none), None);
        let empty = serde_json::json!({"imdb_id": ""});
        assert_eq!(super::parse_external_ids(&empty), None);
    }

    #[test]
    fn parse_details_movie_and_show() {
        let m = serde_json::json!({"title": "Inception", "release_date": "2010-07-16", "original_language": "en"});
        assert_eq!(
            super::parse_details(&m, crate::vfs::MediaType::Movie),
            super::TitleDetails {
                title: "Inception".into(),
                year: Some("2010".into()),
                original_language: Some("en".into()),
                spoken_languages: vec![],
            }
        );
        let s = serde_json::json!({"name": "Breaking Bad", "first_air_date": "2008-01-20", "original_language": "en"});
        assert_eq!(
            super::parse_details(&s, crate::vfs::MediaType::Show),
            super::TitleDetails {
                title: "Breaking Bad".into(),
                year: Some("2008".into()),
                original_language: Some("en".into()),
                spoken_languages: vec![],
            }
        );
    }

    #[test]
    fn parse_details_captures_spoken_languages() {
        // A film whose TMDB original_language is `fi` but whose dialogue is mostly English — the spoken
        // languages list carries that, so `AUDIO_LANGUAGE=original` can accept an English release.
        let v = serde_json::json!({
            "title": "Film",
            "release_date": "2026-07-01",
            "original_language": "fi",
            "spoken_languages": [
                {"english_name": "English", "iso_639_1": "en", "name": "English"},
                {"iso_639_1": "FI"},
                {"iso_639_1": "es"}
            ]
        });
        let d = super::parse_details(&v, crate::vfs::MediaType::Movie);
        assert_eq!(d.original_language.as_deref(), Some("fi"));
        assert_eq!(d.spoken_languages, vec!["en", "fi", "es"]);
        // Missing key → empty (behaves exactly as before: original language only).
        let none = serde_json::json!({"title": "X", "original_language": "fi"});
        assert!(super::parse_details(&none, crate::vfs::MediaType::Movie)
            .spoken_languages
            .is_empty());
        // Empty / missing / non-string iso codes are dropped rather than becoming a bogus "" want.
        let junk = serde_json::json!({
            "name": "Y",
            "spoken_languages": [{"iso_639_1": ""}, {"iso_639_1": null}, {"name": "?"}, {"iso_639_1": " it "}]
        });
        assert_eq!(
            super::parse_details(&junk, crate::vfs::MediaType::Show).spoken_languages,
            vec!["it"]
        );
    }

    // --- ShowStatus tests ---

    #[test]
    fn parse_show_status_table_driven() {
        use super::{parse_show_status, ShowStatus};

        let cases: &[(&str, ShowStatus)] = &[
            ("Ended", ShowStatus::Ended),
            ("Returning Series", ShowStatus::Returning),
            ("Canceled", ShowStatus::Ended),
            ("Cancelled", ShowStatus::Ended),
            ("In Production", ShowStatus::Returning),
            ("Planned", ShowStatus::Other),
            ("  Ended  ", ShowStatus::Ended),
            // missing status field
        ];

        for (status_str, expected) in cases {
            let v = serde_json::json!({ "status": status_str });
            assert_eq!(
                parse_show_status(&v),
                *expected,
                "status {:?} should map to {:?}",
                status_str,
                expected
            );
        }

        // Missing status field → Other
        let missing = serde_json::json!({});
        assert_eq!(
            parse_show_status(&missing),
            ShowStatus::Other,
            "missing status → Other"
        );

        // Mixed-case: "ended" (all lower) → Ended
        let lower = serde_json::json!({ "status": "ended" });
        assert_eq!(
            parse_show_status(&lower),
            ShowStatus::Ended,
            "lowercase 'ended' → Ended"
        );

        // Mixed-case: "CANCELED" (all upper) → Ended
        let upper = serde_json::json!({ "status": "CANCELED" });
        assert_eq!(
            parse_show_status(&upper),
            ShowStatus::Ended,
            "uppercase 'CANCELED' → Ended"
        );
    }

    // --- EpisodeAirDate / parse_season_air_dates tests ---

    #[test]
    fn parse_season_air_dates_mixed_episodes() {
        use super::{parse_season_air_dates, EpisodeAirDate};

        let v = serde_json::json!({
            "episodes": [
                { "episode_number": 1, "air_date": "2022-03-15" },
                { "episode_number": 2, "air_date": serde_json::Value::Null },
                { "episode_number": 3 },                              // missing air_date key
                { "episode_number": 4, "air_date": "not-a-date" },   // unparseable
                { "air_date": "2022-03-20" },                         // no episode_number → skipped
            ]
        });

        let result = parse_season_air_dates(&v, 2);

        assert_eq!(result.len(), 4);

        assert_eq!(
            result[0],
            EpisodeAirDate {
                season: 2,
                episode: 1,
                air_date: Some(chrono::NaiveDate::from_ymd_opt(2022, 3, 15).unwrap()),
            }
        );
        assert_eq!(
            result[1],
            EpisodeAirDate {
                season: 2,
                episode: 2,
                air_date: None
            }
        );
        assert_eq!(
            result[2],
            EpisodeAirDate {
                season: 2,
                episode: 3,
                air_date: None
            }
        );
        assert_eq!(
            result[3],
            EpisodeAirDate {
                season: 2,
                episode: 4,
                air_date: None
            }
        );
        // All entries carry the threaded season value
        assert!(result.iter().all(|e| e.season == 2));
    }

    #[test]
    fn parse_season_air_dates_absent_episodes_array() {
        use super::parse_season_air_dates;

        // Missing `episodes` key → empty vec
        let no_key = serde_json::json!({});
        assert!(parse_season_air_dates(&no_key, 1).is_empty());

        // Explicit null → empty vec
        let null_array = serde_json::json!({ "episodes": serde_json::Value::Null });
        assert!(parse_season_air_dates(&null_array, 1).is_empty());

        // Empty array → empty vec
        let empty_array = serde_json::json!({ "episodes": [] });
        assert!(parse_season_air_dates(&empty_array, 1).is_empty());
    }

    /// Each episode of a season comes with TMDB's id for it, specials included, and an entry
    /// without an id or a number is skipped.
    #[tokio::test]
    async fn season_episodes_reads_the_ids() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/tv/71446/season/2?api_key=k",
                Reply::json(
                    r#"{"id": 9, "episodes": [
                        {"id": 1782115, "episode_number": 1, "season_number": 2},
                        {"id": null, "episode_number": 2},
                        {"id": 1782117},
                        {"id": 1782118, "episode_number": 4}
                    ]}"#,
                ),
            ),
            (
                "/tv/71446/season/0?api_key=k",
                Reply::json(r#"{"episodes": [{"id": 77, "episode_number": 3}]}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let episode = |id, season, episode| SeasonEpisode {
            id,
            season,
            episode,
        };
        assert_eq!(
            tmdb.season_episodes(71446, 2).await.unwrap(),
            [episode(1782115, 2, 1), episode(1782118, 2, 4)]
        );
        assert_eq!(
            tmdb.season_episodes(71446, 0).await.unwrap(),
            [episode(77, 0, 3)]
        );
        assert!(tmdb.season_episodes(71446, 9).await.is_err());
    }

    /// The counts keep the specials, in the seasons' order. A season with no count has none
    /// counted, and an entry with no season number is skipped.
    #[tokio::test]
    async fn show_season_counts_keeps_the_specials() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![(
            "/tv/71446?api_key=k",
            Reply::json(
                r#"{"seasons": [
                    {"season_number": 1, "episode_count": 15},
                    {"season_number": 0, "episode_count": 4},
                    {"season_number": 3, "episode_count": null},
                    {"episode_count": 7},
                    {"season_number": 2, "episode_count": 16}
                ]}"#,
            ),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        assert_eq!(
            tmdb.show_season_counts(71446).await.unwrap(),
            [(0, 4), (1, 15), (2, 16), (3, 0)]
        );
    }

    /// An answer with no list in it is an error that a later try may clear, so it never passes for
    /// a season with no episode or a show with no season. An empty list is such a season or show.
    #[tokio::test]
    async fn an_answer_with_no_list_is_an_error_and_an_empty_list_is_not() {
        use crate::test_loopback::routes::{spawn, Reply};
        for body in ["{}", r#"{"episodes": null, "seasons": null}"#] {
            let server = spawn(vec![
                ("/tv/1/season/1?api_key=k", Reply::json(body)),
                ("/tv/1?api_key=k", Reply::json(body)),
            ])
            .await;
            let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
            let episodes = tmdb.season_episodes(1, 1).await.unwrap_err();
            assert!(episodes.to_string().contains("no episodes"), "{episodes}");
            assert!(!error_is_permanent(&episodes), "{body}");
            let seasons = tmdb.show_season_counts(1).await.unwrap_err();
            assert!(seasons.to_string().contains("no seasons"), "{seasons}");
            assert!(!error_is_permanent(&seasons), "{body}");
        }
        let body = r#"{"episodes": [], "seasons": []}"#;
        let server = spawn(vec![
            ("/tv/1/season/1?api_key=k", Reply::json(body)),
            ("/tv/1?api_key=k", Reply::json(body)),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        assert!(tmdb.season_episodes(1, 1).await.unwrap().is_empty());
        assert!(tmdb.show_season_counts(1).await.unwrap().is_empty());
    }

    // --- parse_season_numbers tests ---

    #[test]
    fn parse_season_numbers_excludes_specials_and_sorts() {
        use super::parse_season_numbers;
        // seasons arrive out of order and include season 0 (Specials), which must be dropped.
        let v = serde_json::json!({
            "seasons": [
                { "season_number": 2 },
                { "season_number": 0 }, // Specials → excluded
                { "season_number": 1 },
            ]
        });
        assert_eq!(parse_season_numbers(&v), vec![1, 2]);
    }

    #[test]
    fn parse_season_numbers_missing_key_is_empty() {
        use super::parse_season_numbers;
        assert_eq!(
            parse_season_numbers(&serde_json::json!({})),
            Vec::<u32>::new()
        );
        // An explicit empty seasons array must also yield an empty vec.
        assert_eq!(
            parse_season_numbers(&serde_json::json!({ "seasons": [] })),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn parse_season_numbers_skips_non_numeric_and_dedups() {
        use super::parse_season_numbers;
        let v = serde_json::json!({
            "seasons": [
                { "season_number": 1 },
                { "season_number": "x" }, // non-numeric → skipped
                { "name": "no number" },  // missing season_number → skipped
                { "season_number": 1 },   // duplicate → de-duped
                { "season_number": 3 },
            ]
        });
        assert_eq!(parse_season_numbers(&v), vec![1, 3]);
    }

    fn http_status_error(status: u16) -> reqwest::Error {
        reqwest::Response::from(
            hyper::Response::builder()
                .status(status)
                .body(hyper::body::Bytes::new())
                .unwrap(),
        )
        .error_for_status()
        .unwrap_err()
    }

    /// A per-request refusal (an unknown id) is permanent. A rejected key (401/403) is not: it fails
    /// every request until `TMDB_API_KEY` is fixed, so it says nothing about the title.
    #[tokio::test]
    async fn tmdb_error_permanence_classification() {
        assert!(error_is_permanent(&http_status_error(404)));
        assert!(error_is_permanent(&http_status_error(400)));
        for transient in [401, 403, 429, 500, 502] {
            assert!(
                !error_is_permanent(&http_status_error(transient)),
                "{transient} must be transient"
            );
        }
        // No HTTP status (transport / decode failure) → transient.
        let decode = reqwest::Response::from(
            hyper::Response::builder()
                .status(200)
                .body(hyper::body::Bytes::from_static(b"not json"))
                .unwrap(),
        )
        .json::<serde_json::Value>()
        .await
        .unwrap_err();
        assert!(decode.status().is_none());
        assert!(!error_is_permanent(&decode));
    }
}
