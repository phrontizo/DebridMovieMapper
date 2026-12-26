//! The fixtures of the browser suite in `ui-tests/`, and the one ignored test that runs it.
//!
//! The suite runs Playwright in its Docker image and loads the pages in Chromium, Firefox and
//! WebKit. The pages it loads are served from here: each scenario is the real [`UiService`] on a
//! loopback port, over an in-memory store built in code as the page tests build theirs, with every
//! outside service a stub on loopback: TMDB and its image host, the release search, Jellyfin, and
//! the debrid service and TMDB that a connection's test reaches. Every provider client and release
//! search a save builds goes to the stubs as well (`Connections::send_to`,
//! `Connections::send_search_to`), so no save a spec makes without typing an address gives a
//! fixture a client that reaches an outside service. A save that types an address, Jellyfin's or
//! the release search's proxy, reaches what was typed. Nothing here reads the
//! environment or `.env`, or holds a real token. `every_client_of_a_scenario_sends_to_loopback_only`
//! reads where each client sends before it sends anything, then checks it again after each save a
//! spec can make without typing an address.
//!
//! The specs ask the control endpoint for a fresh scenario, once for each spec file in each
//! worker, so each file starts from a known state whatever ran before it and in whichever
//! browser: `POST /scenario/household`, `POST /scenario/household-jellyfin`,
//! `POST /scenario/household-moved`, `POST /scenario/setup` or `POST /scenario/setup-reading`
//! starts one and answers its address and
//! what the specs need to know of it, as JSON. `POST /end/{port}` ends the scenario whose pages are
//! on that port, closing every port it opened, so that the walk that presses every control, which
//! starts a scenario for each press, does not keep them all.

use crate::acquire::{AcquisitionEngine, HttpProber, TmdbTitleValidator};
use crate::app_state::{AppState, FirstScan};
use crate::config::{ConfigHandle, EnvOnly};
use crate::connections::Connections;
use crate::provider::{DebridProvider, MockProvider};
use crate::release::QualitySummary;
use crate::scraper::{MediaKind, Scraper, TorrentioScraper};
use crate::settings::Settings;
use crate::setup::SetupStep;
use crate::store::{movie_slot, AcquireRequest, OwnedStatus, Store};
use crate::titles::{utc_date, TitleRecord, TITLE_DETAILS_VERSION};
use crate::tmdb_client::{LastSeason, NextEpisode, ShowStatus, TmdbClient};
use crate::torrents::{Origin, TitleCopy};
use crate::ui::test_support::{person, put_draft, session};
use crate::ui::{is_ui_path, UiService};
use crate::users::{Role, UserRecord};
use crate::vfs::{MediaMetadata, MediaType};
use crate::watch_state::{ItemWatch, WatchUpdate};
use crate::watchlist::{new_entry, EntryOrigin, LeftReason, ListChange};
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// The tag the suite's image is built under. The run uses the image's id, so two checkouts that
/// build at once each run their own specs.
const IMAGE: &str = "dmm-ui-tests";

/// A day, in seconds.
const DAY: u64 = 86_400;

/// The account the debrid service stub says every `tb…` token belongs to, but
/// [`ANOTHER_ACCOUNT_TOKEN`].
const ACCOUNT: &str = "7340001";

/// A TorBox token the stub says belongs to another account than [`ACCOUNT`], so that saving it
/// asks to confirm a move of the library, which the survey visits and never confirms.
const ANOTHER_ACCOUNT_TOKEN: &str = "tbmove-another";

/// The account [`ANOTHER_ACCOUNT_TOKEN`] belongs to.
const ANOTHER_ACCOUNT: &str = "7340002";

// ── loopback servers ─────────────────────────────────────────────────────────

/// What a scenario started on loopback: the task that listens on each of its ports, and the task
/// that serves each connection one of them accepted.
#[derive(Default)]
struct Started {
    listeners: Vec<tokio::task::AbortHandle>,
    connections: Vec<tokio::task::AbortHandle>,
}

tokio::task_local! {
    /// What the scenario being started has started so far, while [`start`] builds it.
    static STARTED: Arc<Mutex<Started>>;
}

/// Serve every connection on a new loopback port with `handler`, until the test ends or, for a
/// scenario the control endpoint started, until [`end`] ends the scenario. Returns
/// `http://127.0.0.1:<port>`.
async fn serve<H, F, B>(handler: H) -> String
where
    H: Fn(Request<Incoming>) -> F + Clone + Send + Sync + 'static,
    F: Future<Output = Response<B>> + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let started = STARTED.try_with(Arc::clone).ok();
    let kept = started.clone();
    let listening = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = handler.clone();
            let connection = tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let answer = handler(req);
                    async move { Ok::<_, Infallible>(answer.await) }
                });
                // A browser that goes away mid-answer is no failure of the page.
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
            if let Some(started) = &kept {
                started
                    .lock()
                    .unwrap()
                    .connections
                    .push(connection.abort_handle());
            }
        }
    });
    if let Some(started) = started {
        started
            .lock()
            .unwrap()
            .listeners
            .push(listening.abort_handle());
    }
    base
}

/// A stub of an outside service on loopback: its address, and the target (path and query) of
/// each request it was sent, so a test can see who reached it.
#[derive(Clone)]
struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    /// Start a stub that answers with `handler`.
    async fn start<H, F>(handler: H) -> Stub
    where
        H: Fn(Request<Incoming>) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = Response<Full<Bytes>>> + Send + 'static,
    {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let base = serve(move |req: Request<Incoming>| {
            log.lock().unwrap().push(req.uri().to_string());
            handler(req)
        })
        .await;
        Stub { base, seen }
    }

    /// The targets of the requests sent so far.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// An answer of `status` with `body` as `content_type`.
fn reply(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(body.into()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static(content_type),
    );
    resp
}

/// The JSON answer of a stub.
fn json_reply(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
    reply(status, "application/json", body.to_string())
}

/// The query pairs of `req`.
fn query_of(req: &Request<Incoming>) -> Vec<(String, String)> {
    form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

// ── the posters ──────────────────────────────────────────────────────────────

/// A PNG of `width` by `height` pixels, all of one colour, its image data in stored (uncompressed)
/// deflate blocks, so no crate is needed to make it.
fn png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let pixels = usize::try_from(width).unwrap() * 3;
    let row: Vec<u8> = std::iter::once(0)
        .chain(rgb.iter().copied().cycle().take(pixels))
        .collect();
    let raw = row.repeat(usize::try_from(height).unwrap());
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(usize::from(u16::MAX)).collect();
    for (i, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(i + 1 == blocks.len()));
        let len = u16::try_from(block.len()).unwrap();
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    // 8 bits a channel, RGB, deflate, the standard filters, no interlace.
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", header), (b"IDAT", zlib), (b"IEND", Vec::new())] {
        out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(&data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    out
}

/// The CRC-32 a PNG chunk ends with.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The Adler-32 a zlib stream ends with.
fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in bytes {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// The muted colours the stub posters are drawn in.
const POSTER_COLOURS: [[u8; 3]; 8] = [
    [0x4a, 0x6f, 0x8a],
    [0x8a, 0x5a, 0x44],
    [0x5b, 0x7a, 0x4f],
    [0x6d, 0x5a, 0x8a],
    [0x8a, 0x7a, 0x3e],
    [0x3e, 0x7a, 0x7a],
    [0x7a, 0x45, 0x5c],
    [0x55, 0x60, 0x70],
];

/// The stub of TMDB's image host: every poster a plain rectangle in a colour its file name picks,
/// and `missing.jpg` a 404, as a poster whose address fails.
async fn image_host() -> Stub {
    Stub::start(|req: Request<Incoming>| async move {
        let file = req
            .uri()
            .path()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        if file == "missing.jpg" {
            return reply(StatusCode::NOT_FOUND, "text/plain", "Not found");
        }
        let pick = file.bytes().map(usize::from).sum::<usize>() % POSTER_COLOURS.len();
        // Each colour's poster is drawn once for the run: the walk loads every page afresh from a
        // scenario of its own, many times over.
        let poster = POSTERS
            .lock()
            .unwrap()
            .entry(pick)
            .or_insert_with(|| Bytes::from(png(100, 150, POSTER_COLOURS[pick])))
            .clone();
        reply(StatusCode::OK, "image/png", poster)
    })
    .await
}

/// The posters the image host has drawn, by their colour's place in [`POSTER_COLOURS`].
static POSTERS: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, Bytes>>> =
    std::sync::LazyLock::new(Mutex::default);

// ── the TMDB stub ────────────────────────────────────────────────────────────

/// What the TMDB stub could say of a title: the titles a search finds, and the titles with no
/// title record, the library's Low Tide among them, whose details a page or a list add asks for.
struct Known {
    media_type: MediaType,
    id: u64,
    name: &'static str,
    year: &'static str,
    poster: Option<&'static str>,
    /// The page of TMDB's answer it is on when the search that finds several titles finds it, in
    /// TMDB's order among the titles of its kind on that page; `None` when that search does not.
    found: Option<u32>,
    /// TMDB answers its details: the titles the library does not hold, and those whose releases an
    /// admin's page lists, which the search reads first.
    details: bool,
}

const KNOWN: [Known; 13] = [
    Known {
        media_type: MediaType::Movie,
        id: 101,
        name: "The Quiet Harbour",
        year: "2019",
        poster: Some("/quiet-harbour.png"),
        found: Some(1),
        details: false,
    },
    Known {
        media_type: MediaType::Movie,
        id: 103,
        name: "Paper Kites",
        year: "2021",
        poster: Some("/paper-kites.png"),
        found: None,
        details: true,
    },
    Known {
        media_type: MediaType::Movie,
        id: 104,
        name: "Lost Signal",
        year: "2003",
        poster: Some("/lost-signal.png"),
        found: None,
        details: true,
    },
    Known {
        media_type: MediaType::Show,
        id: 201,
        name: "Harbour Lights",
        year: "2014",
        poster: Some("/harbour-lights.png"),
        found: Some(1),
        details: false,
    },
    Known {
        media_type: MediaType::Movie,
        id: 301,
        name: "Harbour Master",
        year: "2018",
        poster: Some("/harbour-master.png"),
        found: Some(1),
        details: true,
    },
    Known {
        media_type: MediaType::Show,
        id: 302,
        name: "A Harbour in Winter",
        year: "2020",
        poster: Some("/harbour-in-winter.png"),
        found: Some(1),
        details: true,
    },
    Known {
        media_type: MediaType::Movie,
        id: 303,
        name: "Harbour of Glass",
        year: "1998",
        poster: None,
        found: Some(1),
        details: true,
    },
    // The one title of a second page, so that the search's first page has "More results"; the
    // stub gives no more than that, since the walk loads every poster of a page before each press.
    Known {
        media_type: MediaType::Movie,
        id: 304,
        name: "Harbour Bells",
        year: "2011",
        poster: Some("/harbour-bells.png"),
        found: Some(2),
        details: true,
    },
    // The film the library holds with no title record, whose details DMM has not read yet: TMDB
    // knows it, as it knows any title DMM identified, so a list add or its page reads them.
    Known {
        media_type: MediaType::Movie,
        id: 111,
        name: "Low Tide",
        year: "2017",
        poster: None,
        found: None,
        details: true,
    },
    // The film and the show whose releases an admin's page lists, and the film with a pick on its
    // way ([`hold_releases`]).
    Known {
        media_type: MediaType::Movie,
        id: RELEASES_FILM.1,
        name: "Zwart Hall",
        year: "2015",
        poster: Some("/zwart-hall.png"),
        found: None,
        details: true,
    },
    Known {
        media_type: MediaType::Show,
        id: RELEASES_SHOW.1,
        name: "Zwin Estuary",
        year: "2020",
        poster: Some("/zwin-estuary.png"),
        found: None,
        details: true,
    },
    Known {
        media_type: MediaType::Movie,
        id: PICKED_FILM.1,
        name: "Zwolle Point",
        year: "2013",
        poster: Some("/zwolle-point.png"),
        found: None,
        details: true,
    },
    // The show the search numbers differently, whose releases an admin's page lists
    // ([`hold_numbered`]).
    Known {
        media_type: MediaType::Show,
        id: NUMBERED_SHOW.1,
        name: "Zyrn Fjord",
        year: "2018",
        poster: Some("/zyrn-fjord.png"),
        found: None,
        details: true,
    },
];

/// The search that finds several titles, the one that finds none, and the one TMDB refuses.
const SEARCH_SEVERAL: &str = "harbour";
const SEARCH_NONE: &str = "zzzz";
const SEARCH_FAILING: &str = "fail";

/// A search that finds on its first page what [`SEARCH_SEVERAL`] finds there, and whose second
/// page TMDB refuses, so that its view of two pages falls back to the first and says that TMDB
/// gave no answer for more (finding 47 of the follow-up).
const SEARCH_MORE_FAILING: &str = "harbours";

/// The one collection the TMDB stub knows: its number, its name, its poster, and its films in the
/// order TMDB lists them, which is not that of their release. Alex lists The Quiet Harbour (101).
const COLLECTION: u64 = 9001;
const COLLECTION_NAME: &str = "Harbour Collection";
const COLLECTION_POSTER: &str = "/harbour-collection.png";
const COLLECTION_FILMS: [u64; 4] = [301, 101, 303, 304];

/// The search that finds the collection, and with it one film, Harbour Master. No other search
/// finds the collection, so that the pages of [`SEARCH_SEVERAL`] stay those of a search that finds
/// none.
const SEARCH_COLLECTION: &str = "harbour collection";
const SEARCH_COLLECTION_FILM: u64 = 301;

/// The collection TMDB refuses to answer for.
const COLLECTION_FAILING: u64 = 9002;

/// What TMDB answers for [`COLLECTION`].
fn collection_answer() -> Value {
    let parts: Vec<Value> = COLLECTION_FILMS
        .iter()
        .filter_map(|id| {
            KNOWN
                .iter()
                .find(|k| k.media_type == MediaType::Movie && k.id == *id)
        })
        .map(|known| {
            let mut part = result_of(known);
            part["media_type"] = json!("movie");
            part
        })
        .collect();
    json!({
        "id": COLLECTION,
        "name": COLLECTION_NAME,
        "overview": "Four films set in one harbour town over twenty years, each about another \
                     family that lives by the sea and the work it brings.",
        "poster_path": COLLECTION_POSTER,
        "backdrop_path": null,
        "parts": parts,
    })
}

/// A title's IMDB id in the stubs.
fn imdb_of(id: u64) -> String {
    format!("tt{id:07}")
}

/// The keys TMDB gives a film's or a show's name and first date, as its results and details
/// carry them.
fn name_and_date_keys(media_type: &MediaType) -> (&'static str, &'static str) {
    match media_type {
        MediaType::Movie => ("title", "release_date"),
        MediaType::Show => ("name", "first_air_date"),
    }
}

/// What TMDB answers for `known`'s details: the movie or show, with its external ids and videos
/// appended, as `TmdbClient::title_card` and `TmdbClient::details` read them.
fn details_of(known: &Known) -> Value {
    let (name_key, date_key) = name_and_date_keys(&known.media_type);
    let mut body = json!({
        "id": known.id,
        name_key: known.name,
        date_key: format!("{}-04-12", known.year),
        "overview": format!("What happens in {}.", known.name),
        "poster_path": known.poster,
        "original_language": "en",
        "spoken_languages": [{"iso_639_1": "en"}],
        "external_ids": {"imdb_id": imdb_of(known.id)},
        "videos": {"results": []},
    });
    if known.media_type == MediaType::Show {
        body["status"] = json!("Ended");
        body["seasons"] = json!([{"season_number": 1, "episode_count": 6}]);
        body["last_episode_to_air"] = json!({"season_number": 1, "episode_number": 6});
        body["next_episode_to_air"] = Value::Null;
    } else if COLLECTION_FILMS.contains(&known.id) {
        body["belongs_to_collection"] = json!({
            "id": COLLECTION,
            "name": COLLECTION_NAME,
            "poster_path": COLLECTION_POSTER,
            "backdrop_path": null,
        });
    }
    body
}

/// A title of [`KNOWN`] as a search result or TMDB's find gives it.
fn result_of(known: &Known) -> Value {
    let (name_key, date_key) = name_and_date_keys(&known.media_type);
    json!({
        "id": known.id,
        name_key: known.name,
        date_key: format!("{}-04-12", known.year),
        "poster_path": known.poster,
        "overview": format!("What happens in {}.", known.name),
    })
}

/// The stub of TMDB's API. A search for [`SEARCH_SEVERAL`] finds the [`KNOWN`] titles marked
/// found, on the page each is marked with, with TMDB's totals; with TMDB's year filter it finds
/// those of that year, all on one page. One for [`SEARCH_FAILING`] is refused with a 401 (a
/// client error, which the client does not retry), one for [`SEARCH_MORE_FAILING`] finds what the
/// first finds, with its totals, but has every page past its first refused the same way, one for
/// [`SEARCH_COLLECTION`] finds one film, and any other finds nothing. A search for collections
/// finds [`COLLECTION`] for [`SEARCH_COLLECTION`] and none for any other words. TMDB's find gives
/// the title of [`KNOWN`] whose IMDB number it is asked for, and nothing for any other number. The
/// details of a title with no title record come from [`KNOWN`], and so do the episodes of such
/// a show's season 1 and of its specials, season 0. Of the collections it knows [`COLLECTION`], and
/// it refuses [`COLLECTION_FAILING`] with a 401. Anything else answers 404,
/// which a page reads as TMDB having no newer record. The key check (`/authentication`) passes a
/// key that starts with `k`, as the fixtures' do.
async fn tmdb_stub() -> Stub {
    Stub::start(|req: Request<Incoming>| async move {
        let path = req.uri().path().to_string();
        let query = query_of(&req);
        let value = |name: &str| {
            query
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        if path == "/authentication" {
            return match value("api_key") {
                Some(key) if key.starts_with('k') => {
                    json_reply(StatusCode::OK, &json!({"success": true, "status_code": 1}))
                }
                _ => json_reply(
                    StatusCode::UNAUTHORIZED,
                    &json!({"status_code": 7, "status_message": "Invalid API key"}),
                ),
            };
        }
        let searched = value("query").map(|q| q.to_lowercase());
        if path == "/search/collection" {
            let found: Vec<Value> = (searched.as_deref() == Some(SEARCH_COLLECTION))
                .then(|| {
                    json!({
                        "id": COLLECTION,
                        "name": COLLECTION_NAME,
                        "poster_path": COLLECTION_POSTER,
                    })
                })
                .into_iter()
                .collect();
            return json_reply(StatusCode::OK, &json!({"page": 1, "results": found}));
        }
        let search = match path.as_str() {
            "/search/movie" => Some(MediaType::Movie),
            "/search/tv" => Some(MediaType::Show),
            _ => None,
        };
        if let Some(media_type) = search {
            if searched.as_deref() == Some(SEARCH_FAILING) {
                return json_reply(
                    StatusCode::UNAUTHORIZED,
                    &json!({"status_code": 7, "status_message": "Invalid API key"}),
                );
            }
            let page: u32 = value("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            if searched.as_deref() == Some(SEARCH_MORE_FAILING) && page > 1 {
                return json_reply(
                    StatusCode::UNAUTHORIZED,
                    &json!({"status_code": 7, "status_message": "Invalid API key"}),
                );
            }
            let year = value("primary_release_year").or(value("first_air_date_year"));
            // The titles the search finds, each with the page it is on: with a year, those of
            // them of that year, on the first page.
            let finds = [Some(SEARCH_SEVERAL), Some(SEARCH_MORE_FAILING)];
            let found: Vec<(&Known, u32)> = KNOWN
                .iter()
                .filter(|k| k.media_type == media_type)
                .filter(|k| year.as_deref().is_none_or(|y| y == k.year))
                .filter_map(|k| {
                    let on = if searched.as_deref() == Some(SEARCH_COLLECTION) {
                        (k.id == SEARCH_COLLECTION_FILM).then_some(1)?
                    } else if finds.contains(&searched.as_deref()) {
                        k.found?
                    } else {
                        return None;
                    };
                    Some((k, if year.is_some() { 1 } else { on }))
                })
                .collect();
            let results: Vec<Value> = found
                .iter()
                .filter(|(_, on)| *on == page)
                .map(|(k, _)| result_of(k))
                .collect();
            let total_pages = found.iter().map(|(_, on)| *on).max().unwrap_or(0);
            return json_reply(
                StatusCode::OK,
                &json!({
                    "page": page,
                    "results": results,
                    "total_pages": total_pages,
                    "total_results": found.len(),
                }),
            );
        }
        if let Some(number) = path.strip_prefix("/find/") {
            let title = KNOWN.iter().find(|k| imdb_of(k.id) == number);
            let of = |media_type: MediaType| -> Vec<Value> {
                title
                    .filter(|k| k.media_type == media_type)
                    .map(result_of)
                    .into_iter()
                    .collect()
            };
            return json_reply(
                StatusCode::OK,
                &json!({
                    "movie_results": of(MediaType::Movie),
                    "person_results": [],
                    "tv_results": of(MediaType::Show),
                    "tv_episode_results": [],
                    "tv_season_results": [],
                }),
            );
        }
        if path == format!("/collection/{COLLECTION}") {
            return json_reply(StatusCode::OK, &collection_answer());
        }
        if path == format!("/collection/{COLLECTION_FAILING}") {
            return json_reply(
                StatusCode::UNAUTHORIZED,
                &json!({"status_code": 7, "status_message": "Invalid API key"}),
            );
        }
        let mut parts = path.trim_start_matches('/').split('/');
        let media_type = match parts.next() {
            Some("movie") => MediaType::Movie,
            Some("tv") => MediaType::Show,
            _ => return json_reply(StatusCode::NOT_FOUND, &json!({"status_code": 34})),
        };
        let id: Option<u64> = parts.next().and_then(|id| id.parse().ok());
        let known = KNOWN
            .iter()
            .find(|k| k.details && k.media_type == media_type && Some(k.id) == id);
        match (known, parts.next()) {
            (Some(k), None) => json_reply(StatusCode::OK, &details_of(k)),
            (Some(k), Some("external_ids")) => {
                json_reply(StatusCode::OK, &json!({"imdb_id": imdb_of(k.id)}))
            }
            // A show's seasons, as a correction to one of its episodes reads them: season 1 has
            // the six episodes its details count, and season 0, its specials, has two.
            (Some(k), Some("season")) if k.media_type == MediaType::Show => {
                let episodes = match parts.next().and_then(|n| n.parse::<u32>().ok()) {
                    Some(0) => 2,
                    Some(1) => 6,
                    _ => return json_reply(StatusCode::NOT_FOUND, &json!({"status_code": 34})),
                };
                let listed: Vec<Value> = (1..=episodes)
                    .map(|e| json!({"episode_number": e, "air_date": format!("{}-04-{:02}", k.year, e)}))
                    .collect();
                json_reply(StatusCode::OK, &json!({"episodes": listed}))
            }
            _ => json_reply(StatusCode::NOT_FOUND, &json!({"status_code": 34})),
        }
    })
    .await
}

// ── the debrid service and the release search ──────────────────────────────────

/// The stub of the debrid service that a token's test and a new provider client reach. A TorBox
/// token that starts with `tb` belongs to the account [`ACCOUNT`], which holds nothing, and so
/// does a Real-Debrid token that starts with `rd`, whose account read is Real-Debrid's `/user`;
/// [`ANOTHER_ACCOUNT_TOKEN`] belongs to [`ANOTHER_ACCOUNT`], which holds nothing either; any other
/// token is refused.
async fn torbox_stub() -> Stub {
    Stub::start(|req: Request<Incoming>| async move {
        let bearer = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let path = req.uri().path().to_string();
        if bearer.starts_with("Bearer rd") && path == "/user" {
            return json_reply(
                StatusCode::OK,
                &json!({"id": ACCOUNT.parse::<u64>().unwrap(), "type": "premium"}),
            );
        }
        if !bearer.starts_with("Bearer tb") {
            return json_reply(
                StatusCode::UNAUTHORIZED,
                &json!({"success": false, "error": "BAD_TOKEN", "detail": "", "data": null}),
            );
        }
        let account = if bearer == format!("Bearer {ANOTHER_ACCOUNT_TOKEN}") {
            ANOTHER_ACCOUNT
        } else {
            ACCOUNT
        };
        match path.as_str() {
            "/user/me" => json_reply(
                StatusCode::OK,
                &json!({"success": true, "data": {"id": account.parse::<u64>().unwrap()}}),
            ),
            p if p.starts_with("/torrents/mylist") => {
                json_reply(StatusCode::OK, &json!({"success": true, "data": []}))
            }
            _ => json_reply(StatusCode::NOT_FOUND, &json!({})),
        }
    })
    .await
}

/// The release a search finds for any title: one 1080p WEB-DL.
fn release_stream() -> Value {
    json!({
        "name": "Torrentio\n1080p",
        "title": "Some.Title.2021.1080p.WEB-DL.x264\nRD+",
        "infoHash": "c".repeat(40),
        "fileIdx": 0,
        "behaviorHints": {"filename": "Some.Title.2021.1080p.WEB-DL.x264.mkv"},
    })
}

/// The film and the show whose releases an admin's page lists, and the film with a pick on its way
/// ([`hold_releases`]).
const RELEASES_FILM: (MediaType, u64) = (MediaType::Movie, 121);
const RELEASES_SHOW: (MediaType, u64) = (MediaType::Show, 211);
const PICKED_FILM: (MediaType, u64) = (MediaType::Movie, 122);

/// The hash of the `n`th release of [`releases_of`], none a copy of the household's.
fn release_hash(n: u64) -> String {
    format!("{:08x}{n:032x}", 0x5e1e_a5e0_u32)
}

/// A search result as the release search gives it: `name`, which the stub also gives its file,
/// its sources and size, under `hash`, and "RD+" when the debrid service holds it ready.
fn stream(name: &str, hash: &str, sources: u32, size: &str, ready: bool) -> Value {
    let ready = if ready { "\nRD+" } else { "" };
    json!({
        "name": "Torrentio",
        "title": format!("{name}\n👤 {sources} 💾 {size}{ready}"),
        "infoHash": hash,
        "fileIdx": 0,
        "behaviorHints": {"filename": format!("{name}.mkv")},
    })
}

/// What the release search finds for a stream address `path`: seven releases of [`RELEASES_FILM`]
/// (the copy the library holds, one not ready, one that failed a check, one turned away, a camera
/// recording, one at 2160p and one in Dolby Vision only, both kinds the household has on "Never"),
/// three of the episode of [`RELEASES_SHOW`] an admin's page asks for (the episode, a pack of its
/// season and a release of several seasons), and [`release_stream`] for any other title.
fn releases_of(path: &str) -> Vec<Value> {
    if path.contains(&imdb_of(RELEASES_FILM.1)) {
        vec![
            stream(
                "Zwart.Hall.2015.1080p.BluRay.x264",
                &hash_of(&RELEASES_FILM),
                40,
                "8 GB",
                true,
            ),
            stream(
                "Zwart.Hall.2015.1080p.WEB-DL.x265",
                &release_hash(1),
                25,
                "4.2 GB",
                false,
            ),
            stream(
                "Zwart.Hall.2015.1080p.BluRay.x265.HDR",
                &release_hash(2),
                12,
                "11 GB",
                true,
            ),
            stream(
                "Zwart.Hall.2015.1080p.WEB.x264",
                &release_hash(3),
                9,
                "3 GB",
                true,
            ),
            stream(
                "Zwart.Hall.2015.HDCAM.x264",
                &release_hash(4),
                80,
                "1.4 GB",
                false,
            ),
            stream(
                "Zwart.Hall.2015.2160p.REMUX.HEVC",
                &release_hash(5),
                15,
                "58 GB",
                true,
            ),
            stream(
                "Zwart.Hall.2015.1080p.WEB-DL.DV.x265",
                &release_hash(10),
                21,
                "5 GB",
                true,
            ),
        ]
    } else if path.contains(&imdb_of(RELEASES_SHOW.1)) {
        vec![
            stream(
                "Zwin.Estuary.S01E02.1080p.WEB.x265",
                &release_hash(6),
                30,
                "1.6 GB",
                true,
            ),
            stream(
                "Zwin.Estuary.S01.1080p.BluRay.x265",
                &release_hash(7),
                22,
                "14 GB",
                true,
            ),
            stream(
                "Zwin.Estuary.S01-S03.1080p.BluRay.x265",
                &release_hash(8),
                18,
                "40 GB",
                true,
            ),
        ]
    } else {
        vec![release_stream()]
    }
}

/// The stub of the release search: an addon whose searches find [`releases_of`]. The scenarios'
/// settings record names it as the release search address and as its proxy, which it answers as
/// well: a request for the stub sent through it as a proxy carries the stub's address in full,
/// and its path is the same. Every client a save builds is sent here too
/// (`Connections::send_search_to`), so a save that clears the address or the proxy still
/// searches here.
async fn search_stub() -> Stub {
    Stub::start(|req: Request<Incoming>| async move {
        let path = req.uri().path();
        if path.starts_with("/stream/") && path.ends_with(".json") {
            json_reply(StatusCode::OK, &json!({"streams": releases_of(path)}))
        } else if path == "/manifest.json" {
            json_reply(
                StatusCode::OK,
                &json!({"id": "stub", "resources": ["stream"]}),
            )
        } else {
            json_reply(StatusCode::NOT_FOUND, &json!({}))
        }
    })
    .await
}

// ── Jellyfin ─────────────────────────────────────────────────────────────────

/// The id the Jellyfin stub gives its server, which the settings record of the household with
/// Jellyfin names, as a save of the connection leaves it.
const JELLYFIN_SERVER: &str = "jf-stub-server";

/// A Jellyfin account name of thirty characters, the longest the stub lists, which James is linked
/// to: the select that links a user to an account, and the linked name drawn as words above it,
/// must hold it without widening the users table past its breakpoint.
/// It has no hyphen or space, so a line cannot break inside it where the page does not allow it,
/// and its capitals make it wider than the select's greatest width.
const LONG_JELLYFIN_NAME: &str = "FamilyLivingRoomTelevision2026";

/// The accounts the Jellyfin stub lists, as its id and its name: one for each user of the
/// household, one with a long name, and `guest`, whose name is no user's, so that a new user can be
/// linked to it.
const JELLYFIN_ACCOUNTS: [(&str, &str); 5] = [
    ("jf-alex", "alex"),
    ("jf-jo", "jo"),
    ("jf-james", "james"),
    ("jf-long", LONG_JELLYFIN_NAME),
    ("jf-guest", "guest"),
];

/// How long the Jellyfin stub takes over each page of an item listing, which a link reads twice
/// (the user's items, then the series), so that pressing "Link" waits as it waits on a real server.
const JELLYFIN_SLOW: std::time::Duration = std::time::Duration::from_millis(1_000);

/// What a Jellyfin stub serves: the accounts it lists, as id and name, the films an account has
/// played, as the account's id and the film's TMDB id, and how long it takes over each page of an
/// item listing.
#[derive(Clone, Copy)]
struct JellyfinServes {
    accounts: &'static [(&'static str, &'static str)],
    played: &'static [(&'static str, u64)],
    slow: std::time::Duration,
}

/// The households' Jellyfin server: [`JELLYFIN_ACCOUNTS`], nothing played, and an item listing that
/// answers slowly ([`JELLYFIN_SLOW`]).
const HOUSEHOLD_JELLYFIN: JellyfinServes = JellyfinServes {
    accounts: &JELLYFIN_ACCOUNTS,
    played: &[],
    slow: JELLYFIN_SLOW,
};

/// The [`setup`] scenario's Jellyfin server: Sam's account, which the setup walk links its admin to,
/// first, and Robin's; Sam has played film 1, Northern Lights; and it answers at once.
const SETUP_JELLYFIN: JellyfinServes = JellyfinServes {
    accounts: &[("jf-sam", "sam"), ("jf-robin", "robin")],
    played: &[("jf-sam", 1)],
    slow: std::time::Duration::ZERO,
};

/// The stub of a Jellyfin server that serves `serves`: its accounts, its id and version, and an
/// item listing in which each account has played its films and nothing else, which takes
/// `serves.slow` over each page. It refuses every sign-in, so no password a spec types is taken
/// for a Jellyfin one.
async fn jellyfin_stub(serves: JellyfinServes) -> Stub {
    Stub::start(move |req: Request<Incoming>| async move {
        match (req.method().clone(), req.uri().path()) {
            (Method::GET, "/Users") => json_reply(
                StatusCode::OK,
                &Value::Array(
                    serves
                        .accounts
                        .iter()
                        .map(|(id, name)| json!({"Id": id, "Name": name}))
                        .collect(),
                ),
            ),
            (Method::GET, "/System/Info") => json_reply(
                StatusCode::OK,
                &json!({"Id": JELLYFIN_SERVER, "Version": "10.10.7"}),
            ),
            (Method::GET, "/Items") => {
                tokio::time::sleep(serves.slow).await;
                let query = query_of(&req);
                let has = |k: &str, v: &str| query.iter().any(|(a, b)| a == k && b == v);
                let items: Vec<Value> = serves
                    .played
                    .iter()
                    .filter(|(account, _)| {
                        has("userId", account) && has("includeItemTypes", "Movie,Episode")
                    })
                    .map(|(_, tmdb_id)| {
                        json!({
                            "Id": format!("jf-item-{tmdb_id}"),
                            "Type": "Movie",
                            "ProviderIds": {"Tmdb": tmdb_id.to_string()},
                            "UserData": {
                                "Played": true,
                                "PlaybackPositionTicks": 0,
                                "LastPlayedDate": "2026-11-01T20:00:00Z",
                            },
                        })
                    })
                    .collect();
                json_reply(
                    StatusCode::OK,
                    &json!({"TotalRecordCount": items.len(), "Items": items}),
                )
            }
            (Method::POST, "/Users/AuthenticateByName") => {
                json_reply(StatusCode::UNAUTHORIZED, &json!({}))
            }
            _ => json_reply(StatusCode::NOT_FOUND, &json!({})),
        }
    })
    .await
}

/// `settings` with the stubs' Jellyfin server named, as a save of the connection leaves it: its
/// address, a key, the library folder and the server id.
fn name_jellyfin(settings: &mut Settings, stubs: &Stubs) {
    settings.jellyfin.url = Some(stubs.jellyfin.base.clone());
    settings.jellyfin.api_key = Some("jf".into());
    settings.jellyfin.rclone_mount_path = Some("/media".into());
    settings.identity.jellyfin_server = Some(JELLYFIN_SERVER.into());
}

// ── the app ──────────────────────────────────────────────────────────────────

/// The stubs a scenario's clients send to. Every scenario starts a Jellyfin stub; the households'
/// serves [`HOUSEHOLD_JELLYFIN`], and only the household with Jellyfin names it in its settings
/// record, while the [`setup`] scenario's serves [`SETUP_JELLYFIN`] and is named.
#[derive(Clone)]
struct Stubs {
    tmdb: Stub,
    images: Stub,
    torbox: Stub,
    search: Stub,
    jellyfin: Stub,
    /// What the Jellyfin stub serves.
    jellyfin_serves: JellyfinServes,
}

impl Stubs {
    async fn start() -> Stubs {
        Stubs::start_with(HOUSEHOLD_JELLYFIN).await
    }

    /// The stubs, with a Jellyfin stub that serves `jellyfin`.
    async fn start_with(jellyfin: JellyfinServes) -> Stubs {
        Stubs {
            tmdb: tmdb_stub().await,
            images: image_host().await,
            torbox: torbox_stub().await,
            search: search_stub().await,
            jellyfin: jellyfin_stub(jellyfin).await,
            jellyfin_serves: jellyfin,
        }
    }
}

/// The settings record an environment with the stubs' connections seeds: TorBox's token `tb`, the
/// TMDB key `k`, and the release search stub as the release search's address and its proxy, every
/// other value at its default.
fn seeded(stubs: &Stubs) -> Settings {
    let mut s = Settings::default();
    s.debrid.provider = Some("torbox".into());
    s.debrid.token = Some("tb".into());
    s.debrid.scraper_addon_url = Some(format!("{}/manifest.json", stubs.search.base));
    s.debrid.scraper_proxy_url = Some(stubs.search.base.clone());
    s.tmdb.api_key = Some("k".into());
    s
}

/// The environment-only values of a scenario: none set.
fn no_environment() -> EnvOnly {
    EnvOnly::from_parts(None, None, None, None, None)
}

/// The service's state over `store` with `settings` stored, built as the service builds it: the
/// configuration from the record, and one set of clients, held in `Connections`, that the jobs, the
/// engine and the pages share. The provider is a `MockProvider` for account [`ACCOUNT`]; TMDB, its
/// image host and the release search are the stubs. A connection's test, every provider client and
/// every release search client a save builds go to the stubs too (`Connections::send_to`,
/// `Connections::send_search_to`), so no save made without typing an address, whatever it keeps or
/// clears, gives the scenario a client that reaches past loopback. Cinemeta is a loopback server
/// that knows no title (`CinemetaClient::offline`). A save that types an address,
/// Jellyfin's or the release search's proxy, reaches what was typed. The Jellyfin client is the
/// one `settings` names, as the service builds it, or none. The one search of the pages and the
/// engine asks for an episode by the search's number (`NumberedScraper`). Setup is left as
/// `settings` and the store say, and the first read of the library is done.
async fn fixture_app(store: Store, settings: &Settings, stubs: &Stubs) -> AppState {
    crate::settings::save(&store, settings).await.unwrap();
    let env = no_environment();
    let config = ConfigHandle::new(settings.to_config(&env));
    let built = config.get();
    let tmdb = Arc::new(
        TmdbClient::with_base_url(
            built.tmdb_api_key.clone().unwrap_or_default(),
            stubs.tmdb.base.clone(),
        )
        .unwrap()
        .with_image_base(stubs.images.base.clone()),
    );
    let mock = MockProvider::default();
    *mock.account_id.lock().unwrap() = Some(ACCOUNT.to_string());
    let search = TorrentioScraper::from_base_url(
        stubs.search.base.clone(),
        crate::scraper::build_http_client(built.acquisition.scraper_proxy_url.as_deref()).unwrap(),
    )
    .with_min_interval(std::time::Duration::from_millis(
        built.acquisition.scraper_min_interval_ms,
    ));
    let jellyfin = built
        .jellyfin
        .as_ref()
        .and_then(crate::jellyfin_client::JellyfinClient::from_config)
        .map(Arc::new);
    let connections = Arc::new(Connections::with_clients(
        &built,
        Some(Arc::new(mock)),
        tmdb.clone(),
        Some(Arc::new(search)),
        jellyfin,
    ));
    connections.send_to(Some(&stubs.torbox.base), Some(&stubs.tmdb.base));
    connections.send_search_to(Some(&stubs.search.base));
    let provider: Arc<dyn DebridProvider> = connections.provider.clone();
    // Every search asks for an episode by the search's number, as `AppState::build` has it.
    let scraper: Arc<dyn Scraper> = Arc::new(crate::scraper::NumberedScraper {
        inner: connections.scraper.clone(),
        store: store.clone(),
    });
    let engine = Arc::new(AcquisitionEngine::new(
        provider.clone(),
        scraper.clone(),
        Arc::new(TmdbTitleValidator { tmdb: tmdb.clone() }),
        Arc::new(HttpProber {
            http: reqwest::Client::new(),
        }),
        store.clone(),
        config.clone(),
    ));
    let first_scan = Arc::new(FirstScan::default());
    first_scan.done.store(true, Ordering::SeqCst);
    AppState {
        provider: provider.clone(),
        tmdb_client: tmdb,
        cinemeta: Arc::new(crate::cinemeta::CinemetaClient::offline().await),
        vfs: Arc::new(tokio::sync::RwLock::new(crate::vfs::DebridVfs::new())),
        store,
        repair_manager: Arc::new(crate::repair::RepairManager::new(provider)),
        config,
        jellyfin_client: connections.jellyfin.clone(),
        connections,
        env: Arc::new(env),
        http_client: reqwest::Client::new(),
        scraper,
        engine,
        read_activity: Arc::new(crate::read_activity::ReadActivity::without_startup_grace()),
        reconcile_nudge: tokio::sync::watch::channel(0).0,
        pick_nudge: tokio::sync::watch::channel(0).0,
        scan_nudge: tokio::sync::watch::channel(0).0,
        run_gate: Arc::new(crate::account_move::RunGate::default()),
        jellyfin_gate: Arc::new(crate::account_move::RunGate::default()),
        redundant_removal: Arc::new(tokio::sync::Mutex::new(())),
        jellyfin_events: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        dedup_wait_said: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        first_scan,
        env_moved: Arc::from([]),
    }
}

// ── the scenarios ────────────────────────────────────────────────────────────

/// A scenario: the UI to serve, the state under it, its stored settings and stubs, and what the
/// specs need to know of it.
struct Scenario {
    ui: UiService,
    app: AppState,
    settings: Settings,
    stubs: Stubs,
    json: Value,
}

/// A title record fetched at `now` with this build's details, so no page asks TMDB for it again.
fn record(
    name: &str,
    year: &str,
    poster: Option<&str>,
    imdb: Option<String>,
    now: u64,
) -> TitleRecord {
    TitleRecord {
        title: name.into(),
        year: Some(year.into()),
        overview: format!("What happens in {name}."),
        poster_path: poster.map(str::to_string),
        imdb_id: imdb,
        fetched_at: now,
        details_version: TITLE_DETAILS_VERSION,
        ..Default::default()
    }
}

/// A copy's quality: 1080p from a Blu-ray.
fn hd() -> QualitySummary {
    QualitySummary {
        cached: true,
        source_tier: 6_000,
        resolution: 1080,
        unverified: false,
        ..Default::default()
    }
}

/// The hash of the one copy of `title` the household holds.
fn hash_of(title: &(MediaType, u64)) -> String {
    let show = if title.0 == MediaType::Show {
        1u64 << 32
    } else {
        0
    };
    household_hash(show + title.1)
}

/// A hash of the household's whose first 16 characters, the id of its copy's page, are `n` in hex,
/// so no two of its copies share a page's address.
fn household_hash(n: u64) -> String {
    format!("{n:016x}{:024x}", 0)
}

/// A video file of a copy, selected, of `bytes`.
fn video(id: u32, path: String, bytes: u64) -> crate::rd_client::TorrentFile {
    crate::rd_client::TorrentFile {
        id,
        path,
        bytes,
        selected: 1,
    }
}

/// One copy of a title, and whether the debrid service lists it.
struct Copy {
    status: OwnedStatus,
    provides: Vec<(u32, u32)>,
    listed: bool,
    origin: Origin,
}

impl Copy {
    /// A checked copy the debrid service lists, which a user added there.
    fn held() -> Self {
        Copy {
            status: OwnedStatus::Verified,
            provides: Vec::new(),
            listed: true,
            origin: Origin::AddedDirectly,
        }
    }
}

/// Put `copy` of `title`, known as `name`, in the library, with one film file, or one file for each
/// episode it provides.
async fn hold(store: &Store, title: (MediaType, u64), name: &str, copy: Copy, now: u64) {
    let hash = hash_of(&title);
    hold_as(store, hash, title, name, copy, now).await;
}

/// The hash of a second copy of the show `id`, beside the one [`hash_of`] names.
fn second_hash_of(id: u64) -> String {
    household_hash((2u64 << 32) + id)
}

/// [`hold`], under `hash`, for a title the library holds more than one copy of.
async fn hold_as(
    store: &Store,
    hash: String,
    title: (MediaType, u64),
    name: &str,
    copy: Copy,
    now: u64,
) {
    let release = format!("{}.1080p.BluRay.x264", name.replace(' ', "."));
    let meta = MediaMetadata {
        title: name.into(),
        year: None,
        media_type: title.0.clone(),
        external_id: Some(format!("tmdb:{}", title.1)),
    };
    let files = if title.0 == MediaType::Movie {
        vec![video(1, format!("/{release}.mkv"), 8_000_000_000)]
    } else {
        (1..)
            .zip(&copy.provides)
            .map(|(id, (s, e))| {
                let file = name.replace(' ', ".");
                video(
                    id,
                    format!("/{file}.S{s:02}E{e:02}.1080p.BluRay.x264.mkv"),
                    1_500_000_000,
                )
            })
            .collect()
    };
    let rec = TitleCopy {
        request: AcquireRequest {
            imdb_id: imdb_of(title.1),
            tmdb_id: title.1,
            kind: match title.0 {
                MediaType::Movie => MediaKind::Movie,
                MediaType::Show => MediaKind::Series,
            },
            season: None,
            episode: None,
            original_language: None,
            spoken_languages: Some(vec![]),
            metadata: meta.clone(),
        },
        origin: copy.origin,
        added_at: now.saturating_sub(20 * DAY),
        status: copy.status,
        provides: copy.provides,
        quality: Some(hd()),
    };
    store.put_owned(hash.clone(), rec).await.unwrap();
    if copy.listed {
        let info = crate::rd_client::TorrentInfo {
            id: format!("id-{hash}"),
            hash: hash.clone(),
            filename: release,
            bytes: files.iter().map(|f| f.bytes).sum(),
            status: "downloaded".into(),
            progress: 100.0,
            files,
            ..Default::default()
        };
        store
            .put_matches(vec![(format!("id-{hash}"), info, meta)])
            .await
            .unwrap();
    }
}

/// Put in the library a set the debrid service lists: one torrent DMM fetched for the first of
/// `films`, each `(TMDB id, name, year)`, that holds them all, each in a 1080p BluRay file of its
/// own.
async fn hold_set(store: &Store, films: &[(u64, &str, &str)]) {
    use crate::torrents::fixtures::{fetched, film, film_file};
    let hash = hash_of(&(MediaType::Movie, films[0].0));
    let path = |name: &str, year: &str| {
        format!(
            "/Lighthouse.Trilogy/{}.{year}.1080p.BluRay.x264.mkv",
            name.replace(' ', ".")
        )
    };
    let titles: Vec<_> = films
        .iter()
        .map(|(id, name, year)| film(*id, name, year))
        .collect();
    let files = films
        .iter()
        .map(|(id, name, year)| crate::torrents::FileRecord {
            quality: Some(hd()),
            ..film_file(&path(name, year), 8_000_000_000, *id)
        })
        .collect();
    store
        .put_torrent(hash.clone(), fetched(&titles[0], titles.clone(), files))
        .await
        .unwrap();
    let videos: Vec<_> = (1..)
        .zip(films)
        .map(|(n, (_, name, year))| video(n, path(name, year), 8_000_000_000))
        .collect();
    let info = crate::rd_client::TorrentInfo {
        id: format!("id-{hash}"),
        hash: hash.clone(),
        filename: "Lighthouse.Trilogy.1080p.BluRay.x264".into(),
        bytes: videos.iter().map(|f| f.bytes).sum(),
        status: "downloaded".into(),
        progress: 100.0,
        files: videos,
        ..Default::default()
    };
    // The listing is cached as the scan caches it; the record above already names its titles.
    store
        .put_infos(vec![(format!("id-{hash}"), info)])
        .await
        .unwrap();
}

/// The hash of the copy [`hold_corrected`] writes. Its first 16 characters, which name its page,
/// are no other copy's: those of [`household_hash`] are a small number in hex, led by zeros.
const CORRECTED_HASH: &str = "c0dec0dec0dec0dec0dec0dec0dec0dec0dec0de";

/// The hash of the item DMM could not identify.
const UNMATCHED_HASH: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// Put in the library a copy of the film `id`, known as `name` of `year`, added at the debrid
/// service, that holds the film's file and a commentary DMM read as a file beside the film, which
/// `by` said at `at` is not a film or an episode. The record, the listing and the correction are
/// written as a correction leaves them (rule 42 of the re-match design).
async fn hold_corrected(
    store: &Store,
    (id, name, year): (u64, &str, &str),
    by: &UserRecord,
    at: u64,
) {
    use crate::corrections::{Correction, Scope};
    use crate::torrents::fixtures::{added_directly, film, film_file, unplaced};
    use crate::torrents::{FileRecord, Placement, TitleRef};
    let hash = CORRECTED_HASH.to_string();
    let release = format!("{}.1080p.BluRay.x264", name.replace(' ', "."));
    let main = format!("/{release}.mkv");
    // A name DMM treats as a video file: an extras folder would set it aside before any placing.
    let extra = format!("/{}.Director.Commentary.mkv", name.replace(' ', "."));
    let (main_bytes, extra_bytes) = (8_000_000_000, 400_000_000);
    let held = film(id, name, year);
    let rec = crate::torrents::TorrentRecord {
        added_at: at.saturating_sub(20 * DAY),
        ..added_directly(
            vec![held.clone()],
            vec![
                FileRecord {
                    quality: Some(hd()),
                    ..film_file(&main, main_bytes, id)
                },
                unplaced(&extra, extra_bytes),
            ],
        )
    };
    store.put_torrent(hash.clone(), rec).await.unwrap();
    let files = vec![
        video(1, main, main_bytes),
        video(2, extra.clone(), extra_bytes),
    ];
    let info = crate::rd_client::TorrentInfo {
        id: format!("id-{hash}"),
        hash: hash.clone(),
        filename: release,
        bytes: files.iter().map(|f| f.bytes).sum(),
        status: "downloaded".into(),
        progress: 100.0,
        files,
        ..Default::default()
    };
    store
        .put_infos(vec![(format!("id-{hash}"), info)])
        .await
        .unwrap();
    let correction = Correction {
        path: extra,
        bytes: extra_bytes,
        to: Placement::Nothing { beside: None },
        numbering: Default::default(),
        title: None,
        was: Placement::Nothing {
            beside: Some(TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: id,
            }),
        },
        was_title: Some(held),
        scope: Scope::File,
        by: by.id.clone(),
        by_name: by.name.clone(),
        at,
        origin: Origin::AddedDirectly,
        fetched_for: None,
    };
    store.put_corrections(hash, vec![correction]).await.unwrap();
}

/// Put in the library a set the debrid service lists that DMM could not split (ruling 23 of the
/// torrent-holds-files plan): a torrent added there that holds `film`, `(TMDB id, name, year)`,
/// and `other`, a second film, whose names give no year, so DMM reads it as `film` with the second
/// film's file beside it, each a 1080p BluRay file.
async fn hold_unsplit_set(store: &Store, film: (u64, &str, &str), other: &str) {
    use crate::torrents::fixtures::{added_directly, beside, film as held, film_file};
    let (id, name, year) = film;
    let hash = hash_of(&(MediaType::Movie, id));
    let folder = format!("{}.1080p.BluRay.x264", name.replace(' ', "."));
    let path = |name: &str| format!("/{folder}/{}.1080p.BluRay.x264.mkv", name.replace(' ', "."));
    let files = vec![
        crate::torrents::FileRecord {
            quality: Some(hd()),
            ..film_file(&path(name), 8_000_000_000, id)
        },
        crate::torrents::FileRecord {
            quality: Some(hd()),
            ..beside(&path(other), 7_000_000_000, MediaKind::Movie, id)
        },
    ];
    store
        .put_torrent(
            hash.clone(),
            added_directly(vec![held(id, name, year)], files),
        )
        .await
        .unwrap();
    let videos = vec![
        video(1, path(name), 8_000_000_000),
        video(2, path(other), 7_000_000_000),
    ];
    let info = crate::rd_client::TorrentInfo {
        id: format!("id-{hash}"),
        hash: hash.clone(),
        filename: folder,
        bytes: videos.iter().map(|f| f.bytes).sum(),
        status: "downloaded".into(),
        progress: 100.0,
        files: videos,
        ..Default::default()
    };
    store
        .put_infos(vec![(format!("id-{hash}"), info)])
        .await
        .unwrap();
}

/// A film and a show that `member` lists and has started, each in a copy added at the debrid
/// service whose files DMM has read, which the served tree serves, so that the member's pages offer
/// the change of a title on their own list (rules 29 and 36 of the re-match design): the member
/// stopped the film half an hour in, watched the show's S01E01 to the end and stopped S01E02. The
/// served tree holds only these two copies, as the household's other pages read none. They are
/// named to come after Zuma Point, so the cards above stay where they were. The titles, each with
/// its page's address and its name, for the specs.
async fn hold_own_changes(app: &AppState, member: &UserRecord, now: u64) -> Value {
    use crate::torrents::fixtures::{
        added_directly, episode_file, film as held_film, film_file, show as held_show,
    };
    use crate::torrents::{FileRecord, Files, TorrentRecord};
    let store = &app.store;
    let ago = |days: u64| now.saturating_sub(days * DAY);
    let film = (MediaType::Movie, 120);
    let show = (MediaType::Show, 210);
    store
        .put_title(
            film.0.clone(),
            film.1,
            record(
                "Zuni Mesa",
                "2016",
                Some("/zuni-mesa.png"),
                Some(imdb_of(120)),
                now,
            ),
        )
        .await
        .unwrap();
    store
        .put_title(
            show.0.clone(),
            show.1,
            TitleRecord {
                status: Some(ShowStatus::Ended),
                episode_count: Some(3),
                aired_episode_count: Some(3),
                ..record(
                    "Zurich Blue",
                    "2021",
                    Some("/zurich-blue.png"),
                    Some(imdb_of(210)),
                    now,
                )
            },
        )
        .await
        .unwrap();
    let hd_file = |file: FileRecord| FileRecord {
        quality: Some(hd()),
        ..file
    };
    let film_copy = added_directly(
        vec![held_film(120, "Zuni Mesa", "2016")],
        vec![hd_file(film_file(
            "/Zuni.Mesa.2016.1080p.BluRay.x264.mkv",
            8_000_000_000,
            120,
        ))],
    );
    let show_copy = added_directly(
        vec![held_show(210, "Zurich Blue", "2021")],
        (1..=3)
            .map(|e| {
                hd_file(episode_file(
                    &format!("/Zurich.Blue.S01.1080p.BluRay.x264/Zurich.Blue.S01E0{e}.1080p.BluRay.x264.mkv"),
                    1_500_000_000,
                    210,
                    &[(1, e)],
                ))
            })
            .collect(),
    );
    let mut shown = Vec::new();
    for (title, rec, name) in [
        (&film, film_copy, "Zuni Mesa"),
        (&show, show_copy, "Zurich Blue"),
    ] {
        let hash = hash_of(title);
        let rec = TorrentRecord {
            added_at: ago(20),
            ..rec
        };
        let Files::Read(files) = rec.files.clone() else {
            unreachable!("the copy's files are read");
        };
        let info = crate::rd_client::TorrentInfo {
            id: format!("id-{hash}"),
            hash: hash.clone(),
            filename: format!("{}.1080p.BluRay.x264", name.replace(' ', ".")),
            bytes: files.iter().map(|f| f.bytes).sum(),
            status: "downloaded".into(),
            progress: 100.0,
            files: (1..)
                .zip(&files)
                .map(|(id, f)| video(id, f.path.clone(), f.bytes))
                .collect(),
            ..Default::default()
        };
        store.put_torrent(hash.clone(), rec.clone()).await.unwrap();
        store
            .put_infos(vec![(info.id.clone(), info.clone())])
            .await
            .unwrap();
        shown.push(crate::vfs::ShownTorrent {
            info,
            placed: crate::torrents::Placed {
                titles: rec.titles.clone(),
                files,
            },
            fallback: MediaMetadata {
                title: name.into(),
                year: None,
                media_type: title.0.clone(),
                external_id: None,
            },
        });
    }
    let selection = store.all_selection().await.into_iter().collect();
    *app.vfs.write().await =
        crate::vfs::DebridVfs::build_placed(shown, &selection, crate::vfs::EpisodeNames::Original);
    list(store, member, &film, EntryOrigin::Ui, false, ago(3)).await;
    list(store, member, &show, EntryOrigin::Ui, false, ago(3)).await;
    let play =
        |title: &(MediaType, u64), (season, episode): (u32, u32), played: bool| WatchUpdate {
            media_type: title.0.clone(),
            tmdb_id: title.1,
            item: ItemWatch {
                season,
                episode,
                played,
                position_secs: if played { 0 } else { 30 * 60 },
                last_played_at: Some(ago(1)),
            },
        };
    store
        .merge_watch(
            member.id.clone(),
            vec![
                play(&film, (0, 0), false),
                play(&show, (1, 1), true),
                play(&show, (1, 2), false),
            ],
        )
        .await
        .unwrap();
    json!({
        "film": title_json(&film, "Zuni Mesa"),
        "show": title_json(&show, "Zurich Blue"),
    })
}

/// Every episode of `seasons`, each `(season, episodes in it)`.
fn episodes(seasons: &[(u32, u32)]) -> Vec<(u32, u32)> {
    seasons
        .iter()
        .flat_map(|&(season, n)| (1..=n).map(move |e| (season, e)))
        .collect()
}

/// Put `title` on `user`'s list at `at`, made by `origin`, kept forever with `keep`.
async fn list(
    store: &Store,
    user: &UserRecord,
    title: &(MediaType, u64),
    origin: EntryOrigin,
    keep: bool,
    at: u64,
) {
    let mut entry = new_entry(&user.id, title.0.clone(), title.1, origin, at, false);
    entry.keep_forever = keep;
    store
        .apply_list_changes(vec![ListChange::Add(entry)], at)
        .await
        .unwrap();
}

/// Record that `user` watched `items` of `title` to the end at `at`.
async fn watched(
    store: &Store,
    user: &UserRecord,
    title: &(MediaType, u64),
    items: &[(u32, u32)],
    at: u64,
) {
    let updates = items
        .iter()
        .map(|&(season, episode)| WatchUpdate {
            media_type: title.0.clone(),
            tmdb_id: title.1,
            item: ItemWatch {
                season,
                episode,
                played: true,
                position_secs: 0,
                last_played_at: Some(at),
            },
        })
        .collect();
    store.merge_watch(user.id.clone(), updates).await.unwrap();
}

/// One title of the household, for the specs: its page and its name.
fn title_json(title: &(MediaType, u64), name: &str) -> Value {
    json!({"path": crate::ui::html::title_path(title), "name": name})
}

/// The titles of the household whose releases an admin's page lists, and the one with a pick on
/// its way, which James lists, so that the admin's and Jo's lists stay as they were, named to come
/// after Zurich Blue, so that the cards above stay where they were:
/// - [`RELEASES_FILM`], Zwart Hall, which the library holds in one of the seven releases the search
///   finds ([`releases_of`]). One of the others failed a check two days ago, and Alex turned
///   another away three days ago for its picture.
/// - [`RELEASES_SHOW`], Zwin Estuary, which James lists, so that a release can be picked for it,
///   and which the library does not hold, whose second episode the search finds in its own
///   release, in a pack of its first season, and in a release of its first three seasons.
/// - [`PICKED_FILM`], Zwolle Point, which the library holds, and whose pick Alex made an hour ago
///   is being fetched, 42 percent of the way.
///
/// The paths of their pages, and their names.
async fn hold_releases(app: &AppState, alex: &UserRecord, james: &UserRecord, now: u64) -> Value {
    use crate::picking::{PickRequest, PickScope, PickState};
    use crate::torrents::TitleRef;
    use crate::turned_away::{Reason, Scope, TurnedAwayRow};
    let store = &app.store;
    let ago = |days: u64| now.saturating_sub(days * DAY);
    let film_ref = |id| TitleRef {
        kind: MediaKind::Movie,
        tmdb_id: id,
    };
    for (title, name, year, poster) in [
        (&RELEASES_FILM, "Zwart Hall", "2015", "/zwart-hall.png"),
        (&RELEASES_SHOW, "Zwin Estuary", "2020", "/zwin-estuary.png"),
        (&PICKED_FILM, "Zwolle Point", "2013", "/zwolle-point.png"),
    ] {
        store
            .put_title(
                title.0.clone(),
                title.1,
                record(name, year, Some(poster), Some(imdb_of(title.1)), now),
            )
            .await
            .unwrap();
    }

    hold(store, RELEASES_FILM, "Zwart Hall", Copy::held(), now).await;
    list(store, james, &RELEASES_FILM, EntryOrigin::Ui, false, ago(9)).await;
    store
        .blacklist_add(
            MediaKind::Movie,
            RELEASES_FILM.1,
            release_hash(2),
            "BadAudio",
            ago(2),
        )
        .await
        .unwrap();
    store
        .turn_away(vec![TurnedAwayRow {
            hash: release_hash(3),
            name: Some("Zwart.Hall.2015.1080p.WEB.x264".into()),
            scope: Scope::Everything,
            titles: vec![film_ref(RELEASES_FILM.1)],
            reason: Reason::PoorPicture,
            by: alex.id.clone(),
            by_name: alex.name.clone(),
            at: ago(3),
        }])
        .await
        .unwrap();

    list(
        store,
        james,
        &RELEASES_SHOW,
        EntryOrigin::Ui,
        false,
        ago(11),
    )
    .await;

    hold(store, PICKED_FILM, "Zwolle Point", Copy::held(), now).await;
    list(store, james, &PICKED_FILM, EntryOrigin::Ui, false, ago(12)).await;
    let picked = release_hash(9);
    let on_its_way = Copy {
        status: OwnedStatus::Pending,
        listed: false,
        origin: Origin::Fetched,
        ..Copy::held()
    };
    hold_as(
        store,
        picked.clone(),
        PICKED_FILM,
        "Zwolle Point",
        on_its_way,
        now,
    )
    .await;
    app.engine.note_download_progress(&picked, 42.0);
    store
        .put_pick_request(PickRequest {
            scope: PickScope {
                title: film_ref(PICKED_FILM.1),
                episode: None,
            },
            hash: picked,
            holds: crate::release::Holds::Film,
            passed_over: vec![hash_of(&PICKED_FILM)],
            by: alex.id.clone(),
            by_name: alex.name.clone(),
            at: now.saturating_sub(3_600),
            state: PickState::Fetching {
                since: now.saturating_sub(3_000),
            },
            fetch_retakes: 0,
            check_put_off_at: None,
        })
        .await
        .unwrap();

    json!({
        "film": title_json(&RELEASES_FILM, "Zwart Hall"),
        "show": title_json(&RELEASES_SHOW, "Zwin Estuary"),
        "picked": title_json(&PICKED_FILM, "Zwolle Point"),
    })
}

/// The film and the show whose copies an admin marked as bad ([`hold_marked_bad`]).
const MARKED_FILM: (MediaType, u64) = (MediaType::Movie, 123);
const MARKED_SHOW: (MediaType, u64) = (MediaType::Show, 212);

/// The copies of the household an admin marked as bad, which James lists, so that the admin's and
/// Jo's lists stay as they were, named to come after Zwolle Point, so that the cards above stay
/// where they were. Each copy is added at the debrid service, its files read, and serves every slot
/// it holds:
/// - [`MARKED_FILM`], Zyl Moor, whose copy Alex marked as bad four days ago for its sound, and
///   whose search for a replacement found nothing yesterday.
/// - [`MARKED_SHOW`], Zynd Valley, made in English, whose first season is one pack of a file for
///   each of its five episodes, whose S01E02 Alex marked as bad two days ago for its language. DMM
///   read a file of each kind of the pack: S01E01 has English sound and subtitles, S01E02 Russian
///   sound, S01E03 no subtitles, and S01E04 is not read yet. S01E05 has French sound, and Alex
///   keeps it whatever its languages since three days ago; the format of its sound is not read yet.
///   S01E02 has an English commentary, and S01E03 a Russian sound track beside its English one. The
///   picture of S01E01 is Dolby Vision only, which the household rules out, and each of the others
///   that were read has one of its own.
///
/// The titles, each with its page's address and its name, and the pages of the two copies.
async fn hold_marked_bad(app: &AppState, alex: &UserRecord, james: &UserRecord, now: u64) -> Value {
    use crate::store::{episode_slot, SelectionEntry};
    use crate::torrents::fixtures::{added_directly, episode_file, film, film_file, show};
    use crate::torrents::{FileRecord, Files, TitleRef, TorrentRecord};
    use crate::turned_away::{Reason, Scope, TurnedAwayRow};
    let store = &app.store;
    let ago = |days: u64| now.saturating_sub(days * DAY);
    store
        .put_title(
            MARKED_FILM.0.clone(),
            MARKED_FILM.1,
            record(
                "Zyl Moor",
                "2017",
                Some("/zyl-moor.png"),
                Some(imdb_of(MARKED_FILM.1)),
                now,
            ),
        )
        .await
        .unwrap();
    store
        .put_title(
            MARKED_SHOW.0.clone(),
            MARKED_SHOW.1,
            TitleRecord {
                status: Some(ShowStatus::Ended),
                episode_count: Some(5),
                aired_episode_count: Some(5),
                ..record(
                    "Zynd Valley",
                    "2019",
                    Some("/zynd-valley.png"),
                    Some(imdb_of(MARKED_SHOW.1)),
                    now,
                )
            },
        )
        .await
        .unwrap();
    let hd_file = |file: FileRecord| FileRecord {
        quality: Some(hd()),
        ..file
    };
    let film_name = "Zyl.Moor.2017.1080p.WEB-DL.x264";
    let film_copy = added_directly(
        vec![film(MARKED_FILM.1, "Zyl Moor", "2017")],
        vec![hd_file(film_file(
            &format!("/{film_name}.mkv"),
            6_000_000_000,
            MARKED_FILM.1,
        ))],
    );
    let pack_name = "Zynd.Valley.S01.1080p.BluRay.x264";
    let pack_file = |e: u32| format!("/{pack_name}/Zynd.Valley.S01E0{e}.1080p.BluRay.x264.mkv");
    let pack_copy = added_directly(
        vec![crate::languages::fixtures::in_english(show(
            MARKED_SHOW.1,
            "Zynd Valley",
            "2019",
        ))],
        (1..=5)
            .map(|e| {
                hd_file(episode_file(
                    &pack_file(e),
                    1_500_000_000,
                    MARKED_SHOW.1,
                    &[(1, e)],
                ))
            })
            .collect(),
    );
    let (film_hash, pack_hash) = (hash_of(&MARKED_FILM), hash_of(&MARKED_SHOW));
    for (hash, rec, name) in [
        (&film_hash, film_copy, film_name),
        (&pack_hash, pack_copy, pack_name),
    ] {
        let rec = TorrentRecord {
            added_at: ago(30),
            ..rec
        };
        let Files::Read(files) = rec.files.clone() else {
            unreachable!("the copy's files are read");
        };
        let info = crate::rd_client::TorrentInfo {
            id: format!("id-{hash}"),
            hash: hash.clone(),
            filename: name.to_string(),
            bytes: files.iter().map(|f| f.bytes).sum(),
            status: "downloaded".into(),
            progress: 100.0,
            files: (1..)
                .zip(&files)
                .map(|(id, f)| video(id, f.path.clone(), f.bytes))
                .collect(),
            ..Default::default()
        };
        store.put_torrent(hash.clone(), rec).await.unwrap();
        store
            .put_infos(vec![(info.id.clone(), info)])
            .await
            .unwrap();
        for file in &files {
            let slots: Vec<String> = match &file.placement {
                crate::torrents::Placement::Film { tmdb_id } => vec![movie_slot(*tmdb_id)],
                crate::torrents::Placement::Episodes { tmdb_id, episodes } => episodes
                    .iter()
                    .map(|&(s, e)| episode_slot(*tmdb_id, s, e))
                    .collect(),
                crate::torrents::Placement::Nothing { .. } => Vec::new(),
            };
            for slot in slots {
                store
                    .put_selection(
                        slot,
                        SelectionEntry {
                            hash: hash.clone(),
                            file_path: file.path.clone(),
                        },
                    )
                    .await
                    .unwrap();
            }
        }
    }
    let mark = |hash: &str, name: &str, scope, titles, reason, at| TurnedAwayRow {
        hash: hash.to_string(),
        name: Some(name.to_string()),
        scope,
        titles,
        reason,
        by: alex.id.clone(),
        by_name: alex.name.clone(),
        at,
    };
    store
        .turn_away(vec![
            mark(
                &film_hash,
                film_name,
                Scope::Everything,
                vec![TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: MARKED_FILM.1,
                }],
                Reason::PoorSound,
                ago(4),
            ),
            mark(
                &pack_hash,
                pack_name,
                Scope::Episode {
                    show: MARKED_SHOW.1,
                    season: 1,
                    episode: 2,
                },
                Vec::new(),
                Reason::WrongLanguage,
                ago(2),
            ),
        ])
        .await
        .unwrap();
    store
        .record_fetch_miss(movie_slot(MARKED_FILM.1), ago(1))
        .await
        .unwrap();
    use crate::points::{Codec, Picture, Sound};
    // The third has a Russian track beside its English one.
    let read = [
        (
            1,
            vec!["eng"],
            vec!["eng"],
            Some((Sound::DtsHdMa, 8)),
            Codec::Hevc,
            Picture::DolbyVisionOnly,
        ),
        (
            2,
            vec!["rus", "eng commentary"],
            vec!["eng"],
            Some((Sound::DdPlus, 6)),
            Codec::H264,
            Picture::Sdr,
        ),
        (
            3,
            vec!["eng", "rus"],
            vec![],
            Some((Sound::Lossless, 2)),
            Codec::Hevc,
            Picture::DolbyVisionWithHdr10,
        ),
        (
            5,
            vec!["fre"],
            vec!["eng"],
            None,
            Codec::Hevc,
            Picture::Hdr10,
        ),
    ];
    for (e, languages, subtitles, sound, codec, picture) in read {
        let mut tracks = crate::languages::fixtures::mkv(&languages, &subtitles);
        (tracks[0].format, tracks[0].channels) = sound.unzip();
        let probed = crate::probe::Probed {
            tracks,
            video: crate::probe::Video {
                codec: Some(codec),
                picture: Some(picture),
                width: 1920,
                height: 1080,
                ..Default::default()
            },
        };
        store
            .put_reading(
                pack_hash.clone(),
                pack_file(e),
                1_500_000_000,
                probed,
                ago(1),
            )
            .await
            .unwrap();
    }
    // S01E05 was read by a build that did not read the sound.
    let mut readings = store.all_readings().await;
    let mut before = readings.remove(&pack_hash).unwrap()[&pack_file(5)].clone();
    before.sound_read = false;
    let key = format!("{pack_hash}|{}", pack_file(5));
    let row = serde_json::to_vec(&before).unwrap();
    store.put_raw_row("file_languages", &key, &row);
    let kept = crate::languages::Keep {
        by: alex.id.clone(),
        by_name: alex.name.clone(),
        at: ago(3),
        bytes: 1_500_000_000,
        ended_for: Vec::new(),
        slots: Vec::new(),
    };
    store
        .keep_files(pack_hash.clone(), vec![(pack_file(5), kept)])
        .await
        .unwrap();
    list(store, james, &MARKED_FILM, EntryOrigin::Ui, false, ago(15)).await;
    list(store, james, &MARKED_SHOW, EntryOrigin::Ui, false, ago(14)).await;
    json!({
        "film": title_json(&MARKED_FILM, "Zyl Moor"),
        "show": title_json(&MARKED_SHOW, "Zynd Valley"),
        "film_copy": crate::ui::pages::copy::copy_path(&film_hash),
        "pack": crate::ui::pages::copy::copy_path(&pack_hash),
    })
}

/// The show the search numbers differently ([`hold_numbered`]).
const NUMBERED_SHOW: (MediaType, u64) = (MediaType::Show, 213);

/// The episode of [`NUMBERED_SHOW`] an admin's page asks the releases of, by TMDB's number, and the
/// number the search knows it by.
const NUMBERED_ASKED: (u32, u32) = (1, 5);
const NUMBERED_AS: &str = "S02E02";

/// The show the search numbers differently, which James lists, so that the admin's and Jo's lists
/// stay as they were, named to come after Zynd Valley, so that the cards above stay where they
/// were: [`NUMBERED_SHOW`], Zyrn Fjord, whose one season of six episodes at TMDB the search splits
/// into two seasons of three, so that it knows TMDB's S01E05 as S02E02, and to which the search
/// adds a third season, an extended cut, of two episodes TMDB does not list. The library's one
/// copy of it was added at the debrid service and holds that cut, so it lost its episodes when the
/// show was placed by its translation.
///
/// The show, with its page's address and its name, the episode asked for and its number at the
/// search, and the page of the copy.
async fn hold_numbered(app: &AppState, james: &UserRecord, now: u64) -> Value {
    use crate::numbering::fixtures::{of_search, row_in_force};
    use crate::numbering::FileNumbering;
    use crate::torrents::fixtures::{added_directly, beside, show};
    use crate::torrents::{FileRecord, Files, TorrentRecord};
    let store = &app.store;
    let ago = |days: u64| now.saturating_sub(days * DAY);
    store
        .put_title(
            NUMBERED_SHOW.0.clone(),
            NUMBERED_SHOW.1,
            TitleRecord {
                status: Some(ShowStatus::Ended),
                episode_count: Some(6),
                aired_episode_count: Some(6),
                ..record(
                    "Zyrn Fjord",
                    "2018",
                    Some("/zyrn-fjord.png"),
                    Some(imdb_of(NUMBERED_SHOW.1)),
                    now,
                )
            },
        )
        .await
        .unwrap();
    let split = of_search(&[
        ((1, 1), Some((1, 1))),
        ((1, 2), Some((1, 2))),
        ((1, 3), Some((1, 3))),
        ((2, 1), Some((1, 4))),
        ((2, 2), Some((1, 5))),
        ((2, 3), Some((1, 6))),
        ((3, 1), None),
        ((3, 2), None),
    ]);
    store
        .put_numbering(
            NUMBERED_SHOW.1,
            row_in_force(&imdb_of(NUMBERED_SHOW.1), split.clone()),
        )
        .await
        .unwrap();
    let name = "Zyrn.Fjord.S03.Extended.1080p.WEB.x264";
    let cut = |e: u32| FileRecord {
        quality: Some(hd()),
        numbering: FileNumbering::NotInTmdb,
        ..beside(
            &format!("/{name}/Zyrn.Fjord.S03E0{e}.Extended.1080p.WEB.x264.mkv"),
            1_200_000_000,
            MediaKind::Series,
            NUMBERED_SHOW.1,
        )
    };
    let lost = TorrentRecord {
        added_at: ago(20),
        ..added_directly(
            vec![show(NUMBERED_SHOW.1, "Zyrn Fjord", "2018")],
            vec![cut(1), cut(2)],
        )
    };
    assert!(lost.lost_its_episodes(NUMBERED_SHOW.1));
    let hash = hash_of(&NUMBERED_SHOW);
    let Files::Read(files) = lost.files.clone() else {
        unreachable!("the copy's files are read");
    };
    let info = crate::rd_client::TorrentInfo {
        id: format!("id-{hash}"),
        hash: hash.clone(),
        filename: name.to_string(),
        bytes: files.iter().map(|f| f.bytes).sum(),
        status: "downloaded".into(),
        progress: 100.0,
        files: (1..)
            .zip(&files)
            .map(|(id, f)| video(id, f.path.clone(), f.bytes))
            .collect(),
        ..Default::default()
    };
    // The files are read as the show's placing reads them: in the translation, by which their
    // season 3 has no episode at TMDB.
    let videos: Vec<&crate::rd_client::TorrentFile> = info.files.iter().collect();
    let reading = crate::numbering::read(&info, &videos, Some(&split), None);
    for file in &files {
        assert_eq!(reading.numbering_of(&file.path), FileNumbering::NotInTmdb);
    }
    store.put_torrent(hash.clone(), lost).await.unwrap();
    store
        .put_infos(vec![(info.id.clone(), info)])
        .await
        .unwrap();
    list(
        store,
        james,
        &NUMBERED_SHOW,
        EntryOrigin::Ui,
        false,
        ago(13),
    )
    .await;
    json!({
        "show": title_json(&NUMBERED_SHOW, "Zyrn Fjord"),
        "season": NUMBERED_ASKED.0,
        "episode": NUMBERED_ASKED.1,
        "search_knows": NUMBERED_AS,
        "copy": crate::ui::pages::copy::copy_path(&hash),
    })
}

/// The household: setup is finished, and three users, the admin Alex and the members Jo and
/// James, whose names start with the same letter (finding 4 of the audit), share a library that
/// holds every state a card or a title's page can be in. A search for "harbour" finds several
/// titles, one for "zzzz" none, and one for "fail" fails; every poster is a plain coloured
/// rectangle, and `missing.jpg` answers 404; the release search finds one 1080p release for any
/// title but the two whose releases an admin's page lists ([`hold_releases`]). The settings record
/// names the account the stub's token belongs to, as setup leaves it.
async fn household() -> Scenario {
    household_of(false).await
}

/// The [`household`] with Jellyfin: its settings record names the Jellyfin stub and the server
/// the stub says it is, as a save of the connection leaves them, so the users page draws its
/// Jellyfin column, a link form in each row, the Jellyfin account in the form that adds a user,
/// and the webhook's address. James has a password of his own and is linked to the account whose
/// name is thirty characters long, so his row offers "Clear password" and draws that name as words
/// above his select; Alex and Jo are linked to none. The stub lists an account for each of them and
/// that one, and takes its time over the reading a link takes.
async fn household_jellyfin() -> Scenario {
    household_of(true).await
}

/// The household after a move of the library to another account has finished, 3 releases brought
/// over and 1 given up, as the move leaves its state (`account_move::save_state`), so the Settings
/// page draws the move's line and the "Dismiss" that takes it away, which no other scenario draws.
async fn household_moved() -> Scenario {
    let s = household_of(false).await;
    let finished = crate::account_move::MoveState {
        waiting: Vec::new(),
        brought_over: 3,
        given_up: 1,
    };
    crate::account_move::save_state(&s.app.store, &finished)
        .await
        .unwrap();
    s
}

/// The household, with Jellyfin when `jellyfin` is set.
async fn household_of(jellyfin: bool) -> Scenario {
    let now = crate::now_unix_secs();
    let store = Store::in_memory();
    crate::tasks::test_support::finish_setup(&store).await;
    let stubs = Stubs::start().await;
    let mut settings = seeded(&stubs);
    settings.identity.debrid_account = Some(ACCOUNT.to_string());
    // English subtitles are wanted, so a file without them is drawn as one that fails the check.
    settings.quality.subtitle_language = "en".to_string();
    // Beside 2160p and 1440p, which start on "Never", one kind more is marked so: a release of Zwart
    // Hall and a file of Zynd Valley's pack are of it. Another release of Zwart Hall is at 2160p.
    let mut points = crate::points::Points::default();
    points.dolby_vision_only.never = true;
    settings.points = Some(points);
    if jellyfin {
        name_jellyfin(&mut settings, &stubs);
    }
    let app = fixture_app(store.clone(), &settings, &stubs).await;

    let alex = person(&store, "Alex", Role::Admin).await;
    let jo = person(&store, "Jo", Role::User).await;
    let james = person(&store, "James", Role::User).await;
    if jellyfin {
        crate::users::link_jellyfin(
            &store,
            &james.id,
            Some(("jf-long".into(), LONG_JELLYFIN_NAME.into())),
            now,
        )
        .await
        .unwrap();
        store
            .set_ui_setting(
                crate::jellyfin_sync::WEBHOOK_SECRET,
                "0f1e2d3c4b5a6978".into(),
            )
            .await
            .unwrap();
    }
    let ago = |days: u64| now.saturating_sub(days * DAY);
    let movie = |id| (MediaType::Movie, id);
    let show = |id| (MediaType::Show, id);
    let put = |title: (MediaType, u64), rec: TitleRecord| {
        let store = store.clone();
        async move { store.put_title(title.0, title.1, rec).await.unwrap() }
    };
    let film = |id: u64, name: &'static str, year: &'static str, poster: Option<&'static str>| {
        put(
            movie(id),
            record(name, year, poster, Some(imdb_of(id)), now),
        )
    };
    let mut titles = serde_json::Map::new();

    // A film the library holds that all three list. Its copy also holds a commentary, which Alex
    // said two days ago is not a film or an episode, so the copy's page has a corrected file and
    // the removal of a correction to confirm.
    let listed = movie(101);
    film(101, "The Quiet Harbour", "2019", Some("/quiet-harbour.png")).await;
    hold_corrected(&store, (101, "The Quiet Harbour", "2019"), &alex, ago(2)).await;
    list(&store, &alex, &listed, EntryOrigin::Ui, false, ago(10)).await;
    list(&store, &jo, &listed, EntryOrigin::Setup, false, ago(12)).await;
    list(
        &store,
        &james,
        &listed,
        EntryOrigin::StartedWatching,
        false,
        ago(3),
    )
    .await;
    titles.insert("listed".into(), title_json(&listed, "The Quiet Harbour"));

    // One the library holds that Alex took off their list yesterday, so it is on no list and
    // leaving, and is in Alex's "Left your list in the last 7 days".
    let leaving = movie(102);
    film(102, "Northern Lights", "2016", Some("/northern-lights.png")).await;
    hold(
        &store,
        leaving.clone(),
        "Northern Lights",
        Copy::held(),
        now,
    )
    .await;
    list(&store, &alex, &leaving, EntryOrigin::Ui, false, ago(10)).await;
    store
        .apply_list_changes(
            vec![ListChange::Remove {
                user_id: alex.id.clone(),
                media_type: leaving.0.clone(),
                tmdb_id: leaving.1,
                reason: LeftReason::Removed,
            }],
            ago(1),
        )
        .await
        .unwrap();
    titles.insert("leaving".into(), title_json(&leaving, "Northern Lights"));

    // One Jo listed that the library does not hold yet, so it waits for the next run, which
    // looks for it.
    let waiting = movie(103);
    film(103, "Paper Kites", "2021", Some("/paper-kites.png")).await;
    list(&store, &jo, &waiting, EntryOrigin::Ui, false, ago(2)).await;
    titles.insert("waiting".into(), title_json(&waiting, "Paper Kites"));

    // One a search has not found twice, the last yesterday, so DMM looks again in six days.
    let not_found = movie(104);
    film(104, "Lost Signal", "2003", Some("/lost-signal.png")).await;
    list(&store, &alex, &not_found, EntryOrigin::Ui, false, ago(6)).await;
    for at in [ago(3), ago(1)] {
        store.record_fetch_miss(movie_slot(104), at).await.unwrap();
    }
    titles.insert("not_found".into(), title_json(&not_found, "Lost Signal"));

    // A show on Alex's list and Jo's that has no IMDB id anywhere, which the episode monitor
    // found yesterday when it tried its first episode, so DMM cannot fetch it (finding 34 of the
    // follow-up). Jo's entry makes its card on Alex's own list name another list after a state
    // that holds a colon (round 1 of task 9, W-I1).
    let cannot_fetch = show(206);
    put(
        cannot_fetch.clone(),
        TitleRecord {
            status: Some(ShowStatus::Ended),
            episode_count: Some(6),
            aired_episode_count: Some(6),
            ..record("Far Meadow", "2019", Some("/far-meadow.png"), None, now)
        },
    )
    .await;
    list(&store, &alex, &cannot_fetch, EntryOrigin::Ui, false, ago(2)).await;
    list(&store, &jo, &cannot_fetch, EntryOrigin::Ui, false, ago(3)).await;
    store
        .record_no_imdb_id(crate::store::episode_slot(206, 1, 1), ago(1))
        .await
        .unwrap();
    titles.insert(
        "cannot_fetch".into(),
        title_json(&cannot_fetch, "Far Meadow"),
    );

    // One Alex keeps forever.
    let kept = movie(105);
    film(105, "Evergreen", "2012", Some("/evergreen.png")).await;
    hold(&store, kept.clone(), "Evergreen", Copy::held(), now).await;
    list(&store, &alex, &kept, EntryOrigin::Ui, true, ago(40)).await;
    titles.insert("kept".into(), title_json(&kept, "Evergreen"));

    // A set of three films DMM fetched for the one James lists; the two that came with it are on
    // no list, and the set keeps them (rule 57 of the torrent-holds-files design).
    let set_films = [
        (106, "The Lighthouse Keeper", "2001"),
        (116, "Return to the Lighthouse", "2003"),
        (117, "The Last Lighthouse", "2005"),
    ];
    for (id, name, year) in set_films {
        let poster = format!("/{}.png", name.to_lowercase().replace(' ', "-"));
        put(
            movie(id),
            record(name, year, Some(&poster), Some(imdb_of(id)), now),
        )
        .await;
    }
    hold_set(&store, &set_films).await;
    list(&store, &james, &movie(106), EntryOrigin::Ui, false, ago(7)).await;
    titles.insert(
        "set_kept".into(),
        title_json(&movie(106), "The Lighthouse Keeper"),
    );
    titles.insert(
        "in_a_set".into(),
        title_json(&movie(116), "Return to the Lighthouse"),
    );

    // A film added at the debrid service in one torrent with a second film, whose names give no
    // year, so DMM reads the torrent as this film with the other beside it: a set DMM could not
    // split. It is on no list and its delay ran out long ago, and it stays, since DMM never removes
    // such a set (ruling 23 of the torrent-holds-files plan).
    let unsplit = movie(118);
    film(118, "Tidal Shift", "2010", Some("/tidal-shift.png")).await;
    hold_unsplit_set(&store, (118, "Tidal Shift", "2010"), "Tidal Shift Returns").await;
    store
        .set_leaving_if_unlisted(vec![unsplit.clone()], ago(30))
        .await
        .unwrap();
    titles.insert("unsplit_set".into(), title_json(&unsplit, "Tidal Shift"));

    // An item DMM could not identify.
    let home_video = video(1, "/Holiday.Video.2019.mkv".into(), 900_000_000);
    store
        .put_matches(vec![(
            "id-unmatched".into(),
            crate::rd_client::TorrentInfo {
                id: "id-unmatched".into(),
                hash: UNMATCHED_HASH.into(),
                filename: "Holiday.Video.2019.mkv".into(),
                bytes: home_video.bytes,
                status: "downloaded".into(),
                progress: 100.0,
                files: vec![home_video],
                ..Default::default()
            },
            MediaMetadata {
                title: "Holiday Video 2019".into(),
                year: None,
                media_type: MediaType::Movie,
                external_id: None,
            },
        )])
        .await
        .unwrap();

    // A film with a very long name, one with no poster, and one whose poster address fails.
    let long_name = movie(107);
    let long = "The Extraordinarily Long and Winding Chronicle of the Family Who Recorded Every \
                Single Evening of Their Lives";
    film(107, long, "2017", Some("/long-chronicle.png")).await;
    hold(&store, long_name.clone(), long, Copy::held(), now).await;
    list(&store, &james, &long_name, EntryOrigin::Ui, false, ago(4)).await;
    titles.insert("long_name".into(), title_json(&long_name, long));
    let no_poster = movie(108);
    film(108, "Small Hours", "2020", None).await;
    hold(&store, no_poster.clone(), "Small Hours", Copy::held(), now).await;
    list(&store, &jo, &no_poster, EntryOrigin::Ui, false, ago(8)).await;
    titles.insert("no_poster".into(), title_json(&no_poster, "Small Hours"));
    let broken_poster = movie(109);
    film(109, "Static", "2018", Some("/missing.jpg")).await;
    hold(&store, broken_poster.clone(), "Static", Copy::held(), now).await;
    list(
        &store,
        &alex,
        &broken_poster,
        EntryOrigin::Ui,
        false,
        ago(9),
    )
    .await;
    titles.insert("broken_poster".into(), title_json(&broken_poster, "Static"));

    // Four films the library holds that James lists, named to come after Slow Rivers, so that on a
    // desktop's window the library runs to a fourth row of cards below Slow Rivers' and the page is
    // long enough to land on that card's text at the scroll's margin, which a card of the last row
    // cannot be (round 1 of task 10, C-M2).
    for (n, (id, name, year, poster)) in [
        (112, "Sparrow Hill", "2011", "/sparrow-hill.png"),
        (113, "Under the Pier", "2019", "/under-the-pier.png"),
        (114, "Vesper", "2006", "/vesper.png"),
        (115, "Yarrow", "2022", "/yarrow.png"),
    ]
    .into_iter()
    .enumerate()
    {
        film(id, name, year, Some(poster)).await;
        hold(&store, movie(id), name, Copy::held(), now).await;
        list(&store, &james, &movie(id), EntryOrigin::Ui, false, ago(3)).await;
        titles.insert(
            format!("james_film_{}", n + 1),
            title_json(&movie(id), name),
        );
    }

    // A film James lists whose one copy was settled, and whose torrent the last listing showed not
    // complete again, stuck at 63 percent: its copy is not one to watch, so DMM is fetching it
    // (rules 7 and 8 of the watchlist-fetch-states design). Named to come after Yarrow, so that the
    // cards above stay where they were.
    let unfinished = movie(119);
    film(119, "Zero Meridian", "2014", Some("/zero-meridian.png")).await;
    hold(
        &store,
        unfinished.clone(),
        "Zero Meridian",
        Copy::held(),
        now,
    )
    .await;
    list(&store, &james, &unfinished, EntryOrigin::Ui, false, ago(6)).await;
    app.engine.unfinished().note_listing(
        &[crate::rd_client::Torrent {
            id: format!("id-{}", hash_of(&unfinished)),
            hash: hash_of(&unfinished),
            status: "downloading".into(),
            progress: 63.0,
            seeders: Some(0),
            speed: Some(0),
            ..Default::default()
        }],
        ago(1),
    );
    app.engine
        .note_download_progress(&hash_of(&unfinished), 63.0);
    titles.insert(
        "unfinished".into(),
        title_json(&unfinished, "Zero Meridian"),
    );

    // A show that has ended, which Alex had watched to the end before setup put it on Alex's list:
    // the entry counts from setup, as setup writes one for a finished title, so the episode
    // monitor leaves it, and the Finished titles page offers it.
    let ended = show(201);
    let all_ten = episodes(&[(1, 5), (2, 5)]);
    put(
        ended.clone(),
        TitleRecord {
            status: Some(ShowStatus::Ended),
            episode_count: Some(10),
            aired_episode_count: Some(10),
            last_season: Some(LastSeason {
                season: 2,
                more_to_air: false,
                next_season_listed: false,
            }),
            ..record(
                "Harbour Lights",
                "2014",
                Some("/harbour-lights.png"),
                Some(imdb_of(201)),
                now,
            )
        },
    )
    .await;
    hold(
        &store,
        ended.clone(),
        "Harbour Lights",
        Copy {
            provides: all_ten.clone(),
            ..Copy::held()
        },
        now,
    )
    .await;
    watched(&store, &alex, &ended, &all_ten, ago(40)).await;
    store
        .apply_list_changes(
            vec![ListChange::Add(new_entry(
                &alex.id,
                ended.0.clone(),
                ended.1,
                EntryOrigin::Setup,
                ago(30),
                true,
            ))],
            ago(30),
        )
        .await
        .unwrap();
    titles.insert("ended".into(), title_json(&ended, "Harbour Lights"));

    // A show under way: 12 of its 16 episodes have aired, Alex has watched 6, the last an hour
    // ago, after the film Alex stopped a day ago, and the next airs in a week. Jo lists it too and
    // keeps it, and Alex does not, so its line says whose keep it is (round 1 of task 9, W-M3).
    let under_way = show(202);
    put(
        under_way.clone(),
        TitleRecord {
            status: Some(ShowStatus::Returning),
            episode_count: Some(16),
            aired_episode_count: Some(12),
            last_season: Some(LastSeason {
                season: 2,
                more_to_air: true,
                next_season_listed: false,
            }),
            next_episode: Some(NextEpisode {
                season: 2,
                episode: 5,
                air_date: utc_date(now + 7 * DAY),
            }),
            ..record(
                "Slow Rivers",
                "2022",
                Some("/slow-rivers.png"),
                Some(imdb_of(202)),
                now,
            )
        },
    )
    .await;
    hold(
        &store,
        under_way.clone(),
        "Slow Rivers",
        Copy {
            provides: episodes(&[(1, 8), (2, 4)]),
            ..Copy::held()
        },
        now,
    )
    .await;
    list(&store, &alex, &under_way, EntryOrigin::Ui, false, ago(20)).await;
    list(&store, &jo, &under_way, EntryOrigin::Ui, true, ago(15)).await;
    watched(
        &store,
        &alex,
        &under_way,
        &episodes(&[(1, 6)]),
        now.saturating_sub(3_600),
    )
    .await;
    titles.insert("under_way".into(), title_json(&under_way, "Slow Rivers"));

    // A running show whose next season has a day: Jo and James list it.
    let season_coming = show(203);
    put(
        season_coming.clone(),
        TitleRecord {
            status: Some(ShowStatus::Returning),
            episode_count: Some(8),
            aired_episode_count: Some(8),
            last_season: Some(LastSeason {
                season: 1,
                more_to_air: false,
                next_season_listed: true,
            }),
            next_episode: Some(NextEpisode {
                season: 2,
                episode: 1,
                air_date: utc_date(now + 45 * DAY),
            }),
            ..record(
                "Winter Line",
                "2023",
                Some("/winter-line.png"),
                Some(imdb_of(203)),
                now,
            )
        },
    )
    .await;
    hold(
        &store,
        season_coming.clone(),
        "Winter Line",
        Copy {
            provides: episodes(&[(1, 8)]),
            ..Copy::held()
        },
        now,
    )
    .await;
    list(&store, &jo, &season_coming, EntryOrigin::Ui, false, ago(14)).await;
    list(
        &store,
        &james,
        &season_coming,
        EntryOrigin::Ui,
        false,
        ago(11),
    )
    .await;
    titles.insert(
        "season_coming".into(),
        title_json(&season_coming, "Winter Line"),
    );

    // A show whose one copy is still coming in at the debrid service, so DMM is fetching it.
    let fetching = show(204);
    put(
        fetching.clone(),
        TitleRecord {
            status: Some(ShowStatus::Returning),
            episode_count: Some(6),
            aired_episode_count: Some(6),
            ..record(
                "Deep Field",
                "2025",
                Some("/deep-field.png"),
                Some(imdb_of(204)),
                now,
            )
        },
    )
    .await;
    hold(
        &store,
        fetching.clone(),
        "Deep Field",
        Copy {
            status: OwnedStatus::Pending,
            provides: vec![(1, 1)],
            listed: false,
            origin: Origin::Fetched,
        },
        now,
    )
    .await;
    list(&store, &alex, &fetching, EntryOrigin::Ui, false, ago(1)).await;
    app.engine.note_download_progress(&hash_of(&fetching), 42.5);
    titles.insert("fetching".into(), title_json(&fetching, "Deep Field"));

    // Three running shows whose first season the library holds and that miss episodes of the
    // second (rules 10 to 15 of the watchlist-fetch-states design), named to come after Zero
    // Meridian, so that the cards above stay where they were. A show marked for having no IMDB id
    // holds every episode its plan names back, so the four states take two shows: Zodiac Coast,
    // on Jo's list and James's, whose plan names S02E01, which a search missed, and S02E03, and
    // whose S02E02 is coming in, and Zone Seven, on Jo's list, whose plan names S02E01 and which a
    // run marked. Zuma Point, which James keeps, misses only S02E01, which is coming in, so its
    // ribbon is "Fetching" in place of "Kept".
    let season_one = episodes(&[(1, 6)]);
    let missing_show = |id: u64, name: &'static str, imdb: Option<String>| {
        put(
            show(id),
            TitleRecord {
                status: Some(ShowStatus::Returning),
                episode_count: Some(12),
                aired_episode_count: Some(9),
                ..record(
                    name,
                    "2024",
                    Some(format!("/{}.png", name.to_lowercase().replace(' ', "-")).as_str()),
                    imdb,
                    now,
                )
            },
        )
    };
    let coming = |episode: (u32, u32)| Copy {
        status: OwnedStatus::Pending,
        provides: vec![episode],
        listed: false,
        origin: Origin::Fetched,
    };
    let held_season = || Copy {
        provides: season_one.clone(),
        ..Copy::held()
    };
    let missing_episodes = show(207);
    missing_show(207, "Zodiac Coast", Some(imdb_of(207))).await;
    hold(
        &store,
        missing_episodes.clone(),
        "Zodiac Coast",
        held_season(),
        now,
    )
    .await;
    hold_as(
        &store,
        second_hash_of(207),
        missing_episodes.clone(),
        "Zodiac Coast",
        coming((2, 2)),
        now,
    )
    .await;
    list(
        &store,
        &jo,
        &missing_episodes,
        EntryOrigin::Ui,
        false,
        ago(4),
    )
    .await;
    list(
        &store,
        &james,
        &missing_episodes,
        EntryOrigin::Ui,
        false,
        ago(4),
    )
    .await;
    store
        .put_episode_plan(207, crate::store::episode_plan(&[(2, 1), (2, 3)], ago(1)))
        .await
        .unwrap();
    store
        .record_fetch_miss(crate::store::episode_slot(207, 2, 1), ago(1))
        .await
        .unwrap();
    titles.insert(
        "missing_episodes".into(),
        title_json(&missing_episodes, "Zodiac Coast"),
    );
    let missing_cannot_fetch = show(208);
    missing_show(208, "Zone Seven", None).await;
    hold(
        &store,
        missing_cannot_fetch.clone(),
        "Zone Seven",
        held_season(),
        now,
    )
    .await;
    list(
        &store,
        &jo,
        &missing_cannot_fetch,
        EntryOrigin::Ui,
        false,
        ago(4),
    )
    .await;
    store
        .put_episode_plan(208, crate::store::episode_plan(&[(2, 1)], ago(1)))
        .await
        .unwrap();
    store
        .record_no_imdb_id(crate::store::episode_slot(208, 2, 1), ago(1))
        .await
        .unwrap();
    titles.insert(
        "missing_cannot_fetch".into(),
        title_json(&missing_cannot_fetch, "Zone Seven"),
    );
    let missing_fetching = show(209);
    missing_show(209, "Zuma Point", Some(imdb_of(209))).await;
    hold(
        &store,
        missing_fetching.clone(),
        "Zuma Point",
        held_season(),
        now,
    )
    .await;
    hold_as(
        &store,
        second_hash_of(209),
        missing_fetching.clone(),
        "Zuma Point",
        coming((2, 1)),
        now,
    )
    .await;
    list(
        &store,
        &james,
        &missing_fetching,
        EntryOrigin::Ui,
        true,
        ago(4),
    )
    .await;
    titles.insert(
        "missing_fetching".into(),
        title_json(&missing_fetching, "Zuma Point"),
    );

    // A running show Alex is up to date with: all 9 of its aired episodes watched, and the next
    // airs in three days.
    let up_to_date = show(205);
    let aired = episodes(&[(1, 6), (2, 3)]);
    put(
        up_to_date.clone(),
        TitleRecord {
            status: Some(ShowStatus::Returning),
            episode_count: Some(12),
            aired_episode_count: Some(9),
            last_season: Some(LastSeason {
                season: 2,
                more_to_air: true,
                next_season_listed: false,
            }),
            next_episode: Some(NextEpisode {
                season: 2,
                episode: 4,
                air_date: utc_date(now + 3 * DAY),
            }),
            ..record(
                "Tidewater",
                "2024",
                Some("/tidewater.png"),
                Some(imdb_of(205)),
                now,
            )
        },
    )
    .await;
    hold(
        &store,
        up_to_date.clone(),
        "Tidewater",
        Copy {
            provides: aired.clone(),
            ..Copy::held()
        },
        now,
    )
    .await;
    list(&store, &alex, &up_to_date, EntryOrigin::Ui, false, ago(30)).await;
    watched(&store, &alex, &up_to_date, &aired, ago(2)).await;
    titles.insert("up_to_date".into(), title_json(&up_to_date, "Tidewater"));

    // A film Alex stopped 40 minutes in.
    let partway = movie(110);
    film(110, "Night Ferry", "2015", Some("/night-ferry.png")).await;
    hold(&store, partway.clone(), "Night Ferry", Copy::held(), now).await;
    list(&store, &alex, &partway, EntryOrigin::Ui, false, ago(5)).await;
    store
        .merge_watch(
            alex.id.clone(),
            vec![WatchUpdate {
                media_type: partway.0.clone(),
                tmdb_id: partway.1,
                item: ItemWatch {
                    season: 0,
                    episode: 0,
                    played: false,
                    position_secs: 40 * 60,
                    last_played_at: Some(ago(1)),
                },
            }],
        )
        .await
        .unwrap();
    titles.insert("partway".into(), title_json(&partway, "Night Ferry"));

    // A film added at the debrid service whose details have not been read, as when TMDB could
    // not be asked: it has no title record, its copy is identified as "Low Tide", and it went on
    // Alex's list as titles added there do. TMDB's stub knows it, so the first page or list add
    // that asks reads its details and writes its record.
    let no_record = movie(111);
    hold(&store, no_record.clone(), "Low Tide", Copy::held(), now).await;
    list(
        &store,
        &alex,
        &no_record,
        EntryOrigin::DirectAdd,
        false,
        ago(1),
    )
    .await;
    titles.insert("no_record".into(), title_json(&no_record, "Low Tide"));

    // A film the library neither holds nor lists, which only TMDB knows.
    titles.insert(
        "search_only".into(),
        title_json(&movie(301), "Harbour Master"),
    );

    // A film and a show Jo lists and has started, which she may say are something else.
    let own_changes = hold_own_changes(&app, &jo, now).await;
    // Listed titles, so `listers.spec.js` can match each initial their cards draw.
    titles.insert("own_film".into(), own_changes["film"].clone());
    titles.insert("own_show".into(), own_changes["show"].clone());
    // The titles whose releases an admin's page lists, and the one with a pick on its way.
    let releases = hold_releases(&app, &alex, &james, now).await;
    // The three James lists, whose listers `listers.spec.js` matches too.
    titles.insert("releases_film".into(), releases["film"].clone());
    titles.insert("releases_show".into(), releases["show"].clone());
    titles.insert("releases_picked".into(), releases["picked"].clone());
    // The film and the show whose copies Alex marked as bad, which James lists too.
    let marked = hold_marked_bad(&app, &alex, &james, now).await;
    titles.insert("marked_film".into(), marked["film"].clone());
    titles.insert("marked_show".into(), marked["show"].clone());
    // The show the search numbers differently, whose one copy lost its episodes, which James
    // lists too.
    let numbered = hold_numbered(&app, &james, now).await;
    titles.insert("numbered_show".into(), numbered["show"].clone());

    // Who lists each title, by name, so that a spec knows whom a card must name without reading
    // the page it checks.
    let entries = store.list_snapshot().await.unwrap().entries;
    for value in titles.values_mut() {
        let path = value["path"].as_str().unwrap().to_string();
        let mut listers: Vec<&str> = entries
            .iter()
            .filter(|e| crate::ui::html::title_path(&(e.media_type.clone(), e.tmdb_id)) == path)
            .filter_map(|e| {
                [&alex, &jo, &james]
                    .into_iter()
                    .find(|u| u.id == e.user_id)
                    .map(|u| u.name.as_str())
            })
            .collect();
        listers.sort_unstable();
        value["listers"] = json!(listers);
    }

    let mut json = json!({
        "users": {
            "admin": {"name": alex.name, "id": alex.id, "password": "password1", "session": session(&store, &alex).await},
            "member": {"name": jo.name, "id": jo.id, "password": "password1", "session": session(&store, &jo).await},
            "other": {"name": james.name, "id": james.id, "password": "password1"},
        },
        "titles": titles,
        "unmatched": "Holiday Video 2019",
        // The pages of the item DMM could not identify, of the copy with a corrected file, of the
        // film's copy marked as bad whose search found nothing else, and of the pack with an
        // episode marked as bad, which only the admin is given.
        "copies": {
            "unmatched": crate::ui::pages::copy::copy_path(UNMATCHED_HASH),
            "corrected": crate::ui::pages::copy::copy_path(CORRECTED_HASH),
            "marked_bad": marked["film_copy"].clone(),
            "pack": marked["pack"].clone(),
        },
        "searches": {
            "several": SEARCH_SEVERAL,
            "none": SEARCH_NONE,
            "failing": SEARCH_FAILING,
            "more_failing": SEARCH_MORE_FAILING,
            "collection": SEARCH_COLLECTION,
        },
        // The page of TMDB's collection of four films, one of which the admin lists, and that of the
        // one TMDB refuses.
        "collection": {
            "path": crate::ui::pages::collection::collection_path(COLLECTION),
            "name": COLLECTION_NAME,
            "failing": crate::ui::pages::collection::collection_path(COLLECTION_FAILING),
        },
        "broken_poster": "/ui/posters/w342/missing.jpg",
        "another_account_token": ANOTHER_ACCOUNT_TOKEN,
        // The member's film and show whose pages offer the change of a title on her own list.
        "own_changes": own_changes,
        // The film and the show whose releases an admin's page lists, and the film with a pick on
        // its way.
        "releases": releases,
        // The show the search numbers differently, the episode whose releases its page asks for,
        // and the page of its copy that lost its episodes.
        "numbered": numbered,
    });
    if jellyfin {
        // The account named for each user, by the user's name, who is linked to what, the longest
        // name, and an account a new user can be linked to.
        json["jellyfin"] = json!({
            "accounts": {"Alex": "alex", "Jo": "jo", "James": "james"},
            "linked": {"James": LONG_JELLYFIN_NAME},
            "longest": LONG_JELLYFIN_NAME,
            "free": "guest",
        });
    }
    Scenario {
        ui: UiService::new(app.clone()),
        app,
        settings,
        stubs,
        json,
    }
}

/// A database in which setup has not started, so that every setup screen can be walked: the
/// settings record an environment with the stubs' connections seeds, and a Jellyfin server
/// ([`SETUP_JELLYFIN`]) as a save of the connection leaves it, the first read of the library done,
/// and three films in the library. The walk links the admin to the Jellyfin account `sam`, whose
/// history has the first film played, so, walked with its suggestions, the finished titles screen
/// offers that one.
async fn setup() -> Scenario {
    let store = Store::in_memory();
    let stubs = Stubs::start_with(SETUP_JELLYFIN).await;
    let mut settings = seeded(&stubs);
    name_jellyfin(&mut settings, &stubs);
    let app = fixture_app(store.clone(), &settings, &stubs).await;
    let now = crate::now_unix_secs();
    for (id, name, year) in [
        (1, "Northern Lights", "2016"),
        (2, "Paper Kites", "2021"),
        (3, "Evergreen", "2012"),
    ] {
        crate::setup::test_support::own(&store, MediaType::Movie, id).await;
        store
            .put_title(
                MediaType::Movie,
                id,
                record(name, year, None, Some(imdb_of(id)), now),
            )
            .await
            .unwrap();
    }
    Scenario {
        ui: UiService::new(app.clone()),
        app,
        settings,
        stubs,
        json: json!({
            "jellyfin_account": SETUP_JELLYFIN.accounts[0].1,
            "finished": "Northern Lights",
        }),
    }
}

/// [`setup`] at the library step while the first read of the library runs, which is the step's
/// screen until the read is done: the admin Sam is in the draft, the connections are accepted, and
/// the read has checked 342 of 1,210.
async fn setup_reading() -> Scenario {
    let s = setup().await;
    let mut draft = crate::setup::test_support::draft(vec![crate::setup::test_support::admin()]);
    draft.step = SetupStep::Library;
    draft.settings_done = false;
    put_draft(&s.app.store, &draft).await;
    let read = &s.app.first_scan;
    read.done.store(false, Ordering::SeqCst);
    read.checked.store(342, Ordering::SeqCst);
    read.total.store(1210, Ordering::SeqCst);
    s
}

// ── the control endpoint and the run ────────────────────────────────────────

/// The scenarios the control endpoint started and has not ended, by the port of their pages.
static RUNNING: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Arc<Mutex<Started>>>>> =
    std::sync::LazyLock::new(Mutex::default);

/// Start the scenario `name` names on a port of its own, and answer its address and what the
/// specs need to know of it. Any path outside `/ui` answers 404 there, as no page links one.
async fn start(name: &str) -> Option<Value> {
    let started = Arc::new(Mutex::new(Started::default()));
    let (base, mut json) = STARTED
        .scope(started.clone(), async move {
            let scenario = match name {
                "household" => household().await,
                "household-jellyfin" => household_jellyfin().await,
                "household-moved" => household_moved().await,
                "setup" => setup().await,
                "setup-reading" => setup_reading().await,
                _ => return None,
            };
            let ui = scenario.ui;
            let base = serve(move |req: Request<Incoming>| {
                let ui = ui.clone();
                async move {
                    if is_ui_path(req.uri().path()) {
                        ui.handle(req).await
                    } else {
                        let mut resp =
                            Response::new(dav_server::body::Body::from("Not found".to_string()));
                        *resp.status_mut() = StatusCode::NOT_FOUND;
                        resp
                    }
                }
            })
            .await;
            Some((base, scenario.json))
        })
        .await?;
    let port = base.rsplit(':').next().unwrap_or_default().to_string();
    RUNNING.lock().unwrap().insert(port, started);
    json["base"] = Value::String(base);
    Some(json)
}

/// End the scenario whose pages are on `port`: stop every port it listens on, its stubs' among
/// them, and every connection those accepted, so that what it holds is freed. Returns how many
/// ports were closed, or `None` when no running scenario has its pages there.
fn end(port: &str) -> Option<usize> {
    let started = RUNNING.lock().unwrap().remove(port)?;
    let started = std::mem::take(&mut *started.lock().unwrap());
    for task in started.listeners.iter().chain(&started.connections) {
        task.abort();
    }
    Some(started.listeners.len())
}

/// The control endpoint the specs ask for a fresh scenario, `POST /scenario/{name}`, and tell that
/// they are done with one, `POST /end/{port}`, where `port` is the port of its pages.
async fn control() -> String {
    serve(|req: Request<Incoming>| async move {
        if req.method() != Method::POST {
            return reply(StatusCode::METHOD_NOT_ALLOWED, "text/plain", "POST only");
        }
        let path = req.uri().path().to_string();
        if let Some(port) = path.strip_prefix("/end/") {
            return match end(port) {
                Some(_) => reply(StatusCode::OK, "text/plain", "Ended"),
                None => reply(StatusCode::NOT_FOUND, "text/plain", "No such scenario"),
            };
        }
        let name = path.strip_prefix("/scenario/").unwrap_or_default();
        match start(name).await {
            Some(json) => json_reply(StatusCode::OK, &json),
            None => reply(StatusCode::NOT_FOUND, "text/plain", "No such scenario"),
        }
    })
    .await
}

/// Fail with one sentence unless the `docker` program runs and its daemon answers.
fn docker_answers() {
    match Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => panic!(
            "The browser suite runs in Docker, and there is no `docker` program on the PATH."
        ),
        Err(e) => {
            panic!("The browser suite runs in Docker, and `docker` could not be started: {e}")
        }
        Ok(out) if !out.status.success() => panic!(
            "The browser suite runs in Docker, and the Docker daemon did not answer \
             `docker version` ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Ok(_) => {}
    }
}

/// What `id` prints with `flag`: the invoking user's id (`-u`) or group (`-g`).
fn id(flag: &str) -> String {
    let out = Command::new("id")
        .arg(flag)
        .output()
        .unwrap_or_else(|e| panic!("`id {flag}` could not be started: {e}"));
    assert!(out.status.success(), "`id {flag}` failed ({})", out.status);
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Whether the record of every control pressed that a whole run of the suite wrote in `out`
/// (`clickthrough.md`) is the page `docs` holds. `Err` says what to do: when the run's projects
/// differ (`clickthrough-differences.txt`), where; when the run wrote no record, that the walk did
/// not run; and when the record differs from the page, how to see the difference and bring the
/// page up to date.
fn record_in_step(out: &Path, docs: &Path) -> Result<(), String> {
    if let Ok(differ) = std::fs::read_to_string(out.join("clickthrough-differences.txt")) {
        let first: Vec<&str> = differ.lines().take(20).collect();
        return Err(format!(
            "The four projects' records of every control pressed differ, so no one record stands \
             for them; target/ui-tests/clickthrough-differences.txt says where:\n{}",
            first.join("\n")
        ));
    }
    let Ok(made) = std::fs::read_to_string(out.join("clickthrough.md")) else {
        return Err(
            "The run made no record of every control pressed (target/ui-tests/clickthrough.md), \
             so the walk, clickthrough.spec.js, did not run to its end."
                .to_string(),
        );
    };
    if std::fs::read_to_string(docs).is_ok_and(|kept| kept == made) {
        return Ok(());
    }
    Err(
        "docs/clickthrough.md is out of step with this run's record of every control pressed. \
         See what changed with `diff -u docs/clickthrough.md target/ui-tests/clickthrough.md`; \
         if the pages are meant to do what the new record says, bring the page up to date with \
         `cp target/ui-tests/clickthrough.md docs/clickthrough.md` and commit it with the change."
            .to_string(),
    )
}

/// Build the suite's image from `suite` and run it on the host's network as `user`, with the
/// control endpoint at `control`, and `out` mounted for what it writes. `Err` says, in one sentence
/// with the exit status, which step failed; Docker's and Playwright's own output is passed through
/// above it.
fn run_suite(
    suite: &Path,
    out: &Path,
    control: &str,
    user: &str,
    args: &[String],
) -> Result<(), String> {
    let id_file = out.join("image-id");
    let built = Command::new("docker")
        .args(["build", "--tag", IMAGE, "--iidfile"])
        .arg(&id_file)
        .arg(suite)
        .status()
        .map_err(|e| format!("`docker build` could not be started: {e}"))?;
    if !built.success() {
        return Err(format!(
            "The suite's image did not build from {} ({built}); Docker's output is above.",
            suite.display()
        ));
    }
    let image = std::fs::read_to_string(&id_file)
        .map_err(|e| format!("The image id `docker build` wrote could not be read: {e}"))?;
    let ran = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--init",
            "--shm-size=1g",
            "--network",
            "host",
        ])
        .args(["--user", user])
        .args(["--env", "HOME=/tmp", "--env", "DMM_OUT=/out"])
        .args(["--env", &format!("DMM_CONTROL={control}")])
        .arg("--volume")
        .arg(format!("{}:/out", out.display()))
        .arg(image.trim())
        .args(["./node_modules/.bin/playwright", "test"])
        .args(args)
        .status()
        .map_err(|e| format!("`docker run` could not be started: {e}"))?;
    match ran.code() {
        Some(0) => Ok(()),
        // Docker's own: its daemon failed, or the command in the image could not run.
        Some(code @ 125..=127) => Err(format!(
            "`docker run` could not run the suite (exit status {code}); Docker's message is above."
        )),
        Some(code) => Err(format!(
            "The browser suite failed (exit status {code}); its report is \
             target/ui-tests/report/index.html."
        )),
        None => Err(format!("`docker run` was stopped ({ran}).")),
    }
}

/// Run the browser suite: build its image from `ui-tests/`, and run it on the host's network as
/// the invoking user, with the control endpoint's address. What it writes goes to
/// `target/ui-tests/`. `UI_TESTS_ARGS` holds arguments for `playwright test`, split at spaces with
/// no quotes read, such as `--project=firefox lists.spec.js`, to run part of the suite while
/// working. A whole run, with no `UI_TESTS_ARGS`, also fails when its record of every control
/// pressed differs from `docs/clickthrough.md` ([`record_in_step`]).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs Playwright in Docker: cargo test --lib ui::browser -- --ignored --show-output"]
async fn the_pages_work_in_real_browsers() {
    docker_answers();
    let user = format!("{}:{}", id("-u"), id("-g"));
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("target").join("ui-tests");
    // The screenshots, the measurements and the record of every control pressed that an earlier
    // run left must not pass for this run's.
    for earlier in ["shots", "measure"] {
        let _ = std::fs::remove_dir_all(out.join(earlier));
    }
    for earlier in ["clickthrough.md", "clickthrough-differences.txt"] {
        let _ = std::fs::remove_file(out.join(earlier));
    }
    std::fs::create_dir_all(&out).unwrap();
    let control = control().await;
    let args: Vec<String> = std::env::var("UI_TESTS_ARGS")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let whole = args.is_empty();
    let suite = root.join("ui-tests");
    let written = out.clone();
    let outcome =
        tokio::task::spawn_blocking(move || run_suite(&suite, &written, &control, &user, &args))
            .await
            .expect("the thread that runs Docker finished");
    if let Err(why) = outcome {
        panic!("{why}");
    }
    if !whole {
        println!(
            "This run was a part of the suite, so its record of every control pressed was not \
             compared with docs/clickthrough.md."
        );
        return;
    }
    if let Err(why) = record_in_step(&out, &root.join("docs").join("clickthrough.md")) {
        panic!("{why}");
    }
}

mod tests {
    use super::*;
    use crate::provider::ProviderKind;
    use crate::ui::test_support::{body_text, get, post, signed};

    async fn page_of(s: &Scenario, who: &str, path: &str) -> String {
        let token = s.json["users"][who]["session"].as_str().unwrap();
        let resp = s.ui.handle(signed(get(path), token)).await;
        assert_eq!(resp.status(), hyper::StatusCode::OK, "{path}");
        body_text(resp).await
    }

    fn path_of(s: &Scenario, title: &str) -> String {
        s.json["titles"][title]["path"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The ribbon of the first card or title page in `body`, as its class and its words.
    fn ribbon_in(body: &str) -> Option<(String, String)> {
        regex::Regex::new(r#"<span class="(ribbon ribbon-[a-z]+)"[^>]*>([^<]*)</span>"#)
            .unwrap()
            .captures(body)
            .map(|c| (c[1].to_string(), c[2].to_string()))
    }

    /// Round 1, C-I4: a title's page shows the title's state as the ribbon on its poster, the
    /// same mark, words and colour class its card carries, for each of the states and for a
    /// plain fact ("Waiting" and "Cannot be fetched" among them since findings 34 and 37 of the
    /// follow-up); a title in no state carries none, and one the library neither holds nor lists
    /// carries "Not in the library". The page's ribbon is hidden from a screen reader, since the
    /// status line under the name says the same.
    #[tokio::test]
    async fn a_titles_page_carries_the_ribbon_its_card_carries() {
        let s = household().await;
        let library = page_of(&s, "admin", "/ui/library").await;
        let poster_of = |page: &str| -> String {
            let at = page
                .find(r#"<article class="title-page">"#)
                .unwrap_or_else(|| panic!("no title page: {page}"));
            let rest = &page[at..];
            rest[..rest.find(r#"<div class="about">"#).unwrap()].to_string()
        };
        for (key, words) in [
            ("leaving", "Leaving "),
            ("not_found", "Not found yet"),
            ("kept", "Kept"),
            ("waiting", "Waiting"),
            ("fetching", "Fetching"),
            ("unfinished", "Fetching"),
            ("cannot_fetch", "Cannot be fetched"),
            ("in_a_set", "In a set"),
            ("unsplit_set", "In a set"),
            ("missing_episodes", "Not found yet"),
            ("missing_cannot_fetch", "Cannot be fetched"),
            ("missing_fetching", "Fetching"),
        ] {
            let name = s.json["titles"][key]["name"].as_str().unwrap();
            let card = crate::ui::test_support::card_of(&library, name);
            let want = ribbon_in(card).unwrap_or_else(|| panic!("{key}: no ribbon on {card}"));
            assert!(want.1.starts_with(words), "{key}: {want:?}");
            let page = page_of(&s, "admin", &path_of(&s, key)).await;
            let poster = poster_of(&page);
            assert_eq!(ribbon_in(&poster), Some(want), "{key}: {poster}");
            assert!(
                poster.contains(r#" aria-hidden="true">"#),
                "{key}: {poster}"
            );
        }
        let poster = poster_of(&page_of(&s, "admin", &path_of(&s, "search_only")).await);
        assert_eq!(
            ribbon_in(&poster),
            Some((
                "ribbon ribbon-other".to_string(),
                "Not in the library".to_string()
            )),
            "{poster}"
        );
        let poster = poster_of(&page_of(&s, "admin", &path_of(&s, "listed")).await);
        assert_eq!(ribbon_in(&poster), None, "{poster}");
    }

    /// Fix round 2 of task 7: the household lists a title with no title record, as one added at the
    /// debrid service is until its details are read, held as a copy identified as "Low Tide". Its
    /// card is drawn by that name, and a change to it comes back with a notice that names it so.
    #[tokio::test]
    async fn the_household_lists_a_title_with_no_record_and_its_notice_names_it() {
        let s = household().await;
        let title = &s.json["titles"]["no_record"];
        assert_eq!(title["name"], "Low Tide");
        assert_eq!(title["listers"], json!(["Alex"]));
        let path = title["path"].as_str().unwrap();
        let (media_type, id) = (MediaType::Movie, 111);
        assert_eq!(path, "/ui/title/m/111");
        assert!(s.app.store.get_title(media_type, id).await.is_none());
        let body = page_of(&s, "admin", "/ui/watchlist").await;
        assert!(
            body.contains(r#"<a href="/ui/title/m/111">Low Tide</a>"#),
            "{body}"
        );
        let token = s.json["users"]["admin"]["session"].as_str().unwrap();
        let resp =
            s.ui.handle(signed(
                crate::ui::test_support::post("/ui/list/remove", "media_type=m&tmdb_id=111"),
                token,
            ))
            .await;
        let to = resp.headers()["location"].to_str().unwrap().to_string();
        assert_eq!(to, "/ui/watchlist?did=removed&title=m.111");
        let body = page_of(&s, "admin", &to).await;
        assert!(body.contains("Low Tide is off your list."), "{body}");
    }

    /// A member's library offers "Add to my list" on Low Tide, and the add reads its details from
    /// TMDB, as it would for any title DMM identified, and comes back with its notice.
    #[tokio::test]
    async fn a_member_adds_the_title_with_no_record_from_the_library() {
        let s = household().await;
        let library = page_of(&s, "member", "/ui/library").await;
        let card = crate::ui::test_support::card_of(&library, "Low Tide");
        assert!(card.contains("Add to my list"), "{card}");
        let token = s.json["users"]["member"]["session"].as_str().unwrap();
        let resp =
            s.ui.handle(signed(
                crate::ui::test_support::post(
                    "/ui/list/add",
                    "media_type=m&tmdb_id=111&back=%2Fui%2Flibrary",
                ),
                token,
            ))
            .await;
        assert_eq!(resp.status(), hyper::StatusCode::SEE_OTHER);
        let to = resp.headers()["location"].to_str().unwrap().to_string();
        let body = page_of(&s, "member", &to).await;
        assert!(body.contains("Low Tide is on your list."), "{body}");
    }

    /// The household gives each filter of My watchlist titles to show, as the browser suite's
    /// specs press them: Jo's list has a title in every state, and a show, Zodiac Coast, with
    /// episodes in three, which is counted under each; Alex's has no title that waits, so its row
    /// has no "Waiting" (rules 16 to 18 of the watchlist-fetch-states design).
    #[tokio::test]
    async fn the_households_watchlists_give_each_filter_titles_to_show() {
        let s = household().await;
        let filters = |body: &str| -> Vec<String> {
            let row = body
                .split(r#"<nav class="filters" aria-label="Filter">"#)
                .nth(1)
                .and_then(|rest| rest.split("</nav>").next())
                .unwrap_or_else(|| panic!("no filters: {body}"));
            regex::Regex::new(r"<a [^>]*>([^<]*)</a>")
                .unwrap()
                .captures_iter(row)
                .map(|c| c[1].to_string())
                .collect()
        };
        let jo = page_of(&s, "member", "/ui/watchlist").await;
        assert_eq!(
            filters(&jo),
            [
                "All 10",
                "Fetching 1",
                "Waiting 2",
                "Not found yet 1",
                "Cannot be fetched 2"
            ]
        );
        let alex = page_of(&s, "admin", "/ui/watchlist").await;
        assert_eq!(
            filters(&alex),
            [
                "All 11",
                "Fetching 1",
                "Not found yet 1",
                "Cannot be fetched 1"
            ]
        );
        let waiting = page_of(&s, "member", "/ui/watchlist?show=waiting").await;
        for key in ["waiting", "missing_episodes"] {
            let name = s.json["titles"][key]["name"].as_str().unwrap();
            crate::ui::test_support::card_of(&waiting, name);
        }
        assert_eq!(waiting.matches("<article").count(), 2, "{waiting}");
        // James's "Fetching" holds four cards, the film whose pick is on its way among them, so
        // the spec that follows his filter checks the whole list's order on more than two. The show
        // whose releases are listed waits among his, and the show the search numbers differently
        // is one more of his titles.
        let james_id = s.json["users"]["other"]["id"].as_str().unwrap();
        let james = crate::users::find(&s.app.store, james_id).await.unwrap();
        let token = session(&s.app.store, &james).await;
        let resp = s.ui.handle(signed(get("/ui/watchlist"), &token)).await;
        assert_eq!(
            filters(&body_text(resp).await),
            ["All 17", "Fetching 4", "Waiting 2", "Not found yet 1"]
        );
    }

    /// Fix round 1 of task 7: the household with a finished move draws, on the Settings page, the
    /// line of that move and the "Dismiss" that takes it away, which no other scenario draws; a
    /// press of it leads back to the page without the line.
    #[tokio::test]
    async fn the_household_with_a_finished_move_draws_its_line_and_dismiss() {
        let s = household_moved().await;
        let body = page_of(&s, "admin", "/ui/settings").await;
        assert!(
            body.contains(
                "The library has moved to the new account: 3 brought over and 1 given up."
            ),
            "{body}"
        );
        assert!(
            body.contains(r#"<form class="dismiss" method="post" action="/ui/settings/move-seen"><button type="submit">Dismiss</button></form>"#),
            "{body}"
        );
        let token = s.json["users"]["admin"]["session"].as_str().unwrap();
        let resp =
            s.ui.handle(signed(
                crate::ui::test_support::post("/ui/settings/move-seen", ""),
                token,
            ))
            .await;
        assert_eq!(resp.status(), hyper::StatusCode::SEE_OTHER);
        let body = page_of(&s, "admin", "/ui/settings").await;
        assert!(!body.contains("Dismiss"), "{body}");
        assert!(!page_of(&household().await, "admin", "/ui/settings")
            .await
            .contains("Dismiss"));
    }

    /// Round 1, T-M2: the survey can reach the two confirmation pages: the one that removes a user,
    /// by its link on the users page, and the one that moves the library, by a token of the
    /// debrid service form that the stub says belongs to another account. Neither changes
    /// anything until it is confirmed.
    #[tokio::test]
    async fn the_household_reaches_both_confirmations() {
        let s = household().await;
        let users = page_of(&s, "admin", "/ui/users").await;
        let jo = s
            .app
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Jo")
            .unwrap();
        let remove = format!("/ui/users/{}/remove", jo.id);
        assert!(
            users.contains(&format!(r#"<a href="{remove}">Remove</a>"#)),
            "{users}"
        );
        let page = page_of(&s, "admin", &remove).await;
        assert!(page.contains("<h1>Remove Jo</h1>"), "{page}");

        let token = s.json["users"]["admin"]["session"].as_str().unwrap();
        let another = s.json["another_account_token"].as_str().unwrap();
        let resp =
            s.ui.handle(signed(
                // The stored release search address can hold the old token, so a new token
                // needs it typed again or cleared.
                crate::ui::test_support::post(
                    "/ui/settings/debrid",
                    &format!("provider=torbox&token={another}&scraper_addon_url_clear=on"),
                ),
                token,
            ))
            .await;
        let status = resp.status();
        let page = body_text(resp).await;
        assert_eq!(status, hyper::StatusCode::OK, "{page}");
        assert!(
            page.contains("<h1>Move the library to another account?</h1>"),
            "{page}"
        );
        assert!(s.app.store.get_user(jo.id).await.is_some());
        assert_eq!(
            s.app.provider.account_id().await.unwrap(),
            ACCOUNT,
            "nothing moved"
        );
    }

    /// The household with Jellyfin draws what the users page draws only with Jellyfin: the
    /// Jellyfin column with a link form in each row, whose choice holds the account with the
    /// longest name, "Clear password" for James alone, who has a password and a link, the Jellyfin
    /// account in the form that adds a user, and the webhook's address. A link waits on the
    /// stub's slow listing, then leads to the page that says it was made. The household without
    /// Jellyfin draws none of it.
    #[tokio::test]
    async fn the_household_with_jellyfin_draws_what_the_users_page_draws_with_jellyfin() {
        let s = household_jellyfin().await;
        let users = page_of(&s, "admin", "/ui/users").await;
        let parts = [
            "<th>Jellyfin account</th>",
            r#"aria-label="Jellyfin account of Jo""#,
            LONG_JELLYFIN_NAME,
            ">Clear password<",
            r#"<select id="jellyfin" name="jellyfin">"#,
            "/ui/api/jellyfin/webhook/0f1e2d3c4b5a6978",
        ];
        for part in parts {
            assert!(users.contains(part), "{part}: {users}");
        }
        assert_eq!(users.matches(">Clear password<").count(), 1, "{users}");
        let plain = page_of(&household().await, "admin", "/ui/users").await;
        for part in parts {
            assert!(!plain.contains(part), "{part}: {plain}");
        }

        let jo = s
            .app
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Jo")
            .unwrap();
        let token = s.json["users"]["admin"]["session"].as_str().unwrap();
        let started = std::time::Instant::now();
        let resp =
            s.ui.handle(signed(
                crate::ui::test_support::post(
                    &format!("/ui/users/{}/link", jo.id),
                    "jellyfin=jf-jo",
                ),
                token,
            ))
            .await;
        assert_eq!(resp.status(), hyper::StatusCode::SEE_OTHER);
        assert!(
            crate::ui::test_support::location(&resp)
                .starts_with(&format!("/ui/users?linked={}&", jo.id)),
            "{}",
            crate::ui::test_support::location(&resp)
        );
        assert!(started.elapsed() >= JELLYFIN_SLOW);
        assert!(s
            .stubs
            .jellyfin
            .seen()
            .iter()
            .any(|t| t.starts_with("/Items?")));
    }

    /// Rule 42 of the re-match design: the household's two copies' pages, which only the admin's
    /// library leads to, draw the screens the survey stops at, a correction to an episode among the
    /// specials included.
    #[tokio::test]
    async fn the_households_copy_pages_draw_what_the_stops_need() {
        let s = household().await;
        let unmatched = s.json["copies"]["unmatched"].as_str().unwrap();
        let corrected = s.json["copies"]["corrected"].as_str().unwrap();
        // The admin reaches the unmatched item's page from its card.
        let library = page_of(&s, "admin", "/ui/library").await;
        assert!(
            library.contains(&format!(r#"<a href="{unmatched}">Holiday Video</a>"#)),
            "{library}"
        );
        let member = page_of(&s, "member", "/ui/library").await;
        assert!(!member.contains("/ui/copy/"), "{member}");

        let page = page_of(&s, "admin", unmatched).await;
        assert!(
            page.contains("Shown as: not a film or an episode"),
            "{page}"
        );
        assert!(page.contains(">Change</a>"), "{page}");

        let page = page_of(&s, "admin", corrected).await;
        assert!(page.contains("Corrected by Alex on "), "{page}");
        assert!(
            page.contains(&format!(
                r#"<a href="{corrected}/undo?file=1">Remove this correction</a>"#
            )),
            "{page}"
        );
        // The search finds films and shows, and a film and a show each lead to their next screen.
        let search = page_of(&s, "admin", &format!("{corrected}/change?file=0&q=harbour")).await;
        assert!(search.contains("Harbour Master (2018) · Film"), "{search}");
        assert!(
            search.contains("A Harbour in Winter (2020) · Show"),
            "{search}"
        );
        let confirm = page_of(&s, "admin", &format!("{corrected}/change?file=0&to=m.301")).await;
        assert!(confirm.contains(">Change it</button>"), "{confirm}");
        // The show asks for the season and episode, which the film file's name does not give,
        // and the walk's season 1, episode 2 leads to the confirming screen.
        let asks = page_of(&s, "admin", &format!("{corrected}/change?file=0&to=s.302")).await;
        assert!(asks.contains(r#"data-busy="Checking…""#), "{asks}");
        assert!(asks.contains(r#"name="season" value="""#), "{asks}");
        let walked = page_of(
            &s,
            "admin",
            &format!("{corrected}/change?file=0&to=s.302&season=1&episode=2&last="),
        )
        .await;
        assert!(walked.contains(">Change it</button>"), "{walked}");
        let episode = page_of(
            &s,
            "admin",
            &format!("{corrected}/change?file=0&to=s.302&season=0&episode=2"),
        )
        .await;
        assert!(episode.contains(">Change it</button>"), "{episode}");
        let undo = page_of(&s, "admin", &format!("{corrected}/undo?file=1")).await;
        assert!(undo.contains(">Remove the correction</button>"), "{undo}");

        // Every line under "What the library holds" on an admin's title page leads to a page:
        // no two of the household's copies share an id.
        let link = regex::Regex::new(r#"href="(/ui/copy/[0-9a-f]{16})""#).unwrap();
        let mut copies = 0;
        for key in s.json["titles"].as_object().unwrap().keys() {
            let page = page_of(&s, "admin", &path_of(&s, key)).await;
            for found in link.captures_iter(&page) {
                page_of(&s, "admin", &found[1]).await;
                copies += 1;
            }
        }
        assert!(copies > 10, "{copies}");
    }

    /// The admin's stops of a title's releases draw what the specs check: the film's seven releases,
    /// the camera recording and the two of kinds the household has on "Never", 2160p and Dolby
    /// Vision only, greyed last, with the copy the library holds, the one that failed a check and the
    /// one turned away marked; the episode's three, the release of several seasons offering no pick;
    /// and the film whose pick is being fetched saying how far it has got. The member's page of the
    /// film lists nothing.
    #[tokio::test]
    async fn the_households_release_stops_draw_what_the_specs_check() {
        let s = household().await;
        let path = |key: &str| {
            s.json["releases"][key]["path"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let film = page_of(&s, "admin", &format!("{}?releases=1", path("film"))).await;
        assert_eq!(film.matches(r#"<li class="release">"#).count(), 4, "{film}");
        assert_eq!(
            film.matches(r#"<li class="release filtered">"#).count(),
            3,
            "{film}"
        );
        for said in [
            "7 releases found, best first.",
            r#"<span class="mark">Never fetched: Dolby Vision only</span>"#,
            "DMM replaces it when a release of a kind you allow turns up.",
            "In the library",
            "Failed a check on ",
            "Never fetched since ",
            "A camera recording",
            r#"<span class="mark">Never fetched: 2160p</span>"#,
            "Releases DMM never fetches for this title",
        ] {
            assert!(film.contains(said), "{said}: {film}");
        }
        // Each of the two of a ruled-out kind offers "Pick anyway" (rule 32 of the points design),
        // with the sentence that DMM replaces it; the camera recording offers nothing.
        assert_eq!(film.matches(">Pick anyway</button>").count(), 2, "{film}");
        let replaced = "DMM replaces it when a release of a kind you allow turns up.";
        assert_eq!(film.matches(replaced).count(), 2, "{film}");
        assert!(
            film.rfind("release filtered") > film.rfind(r#"<li class="release">"#),
            "{film}"
        );

        let show = page_of(
            &s,
            "admin",
            &format!("{}?releases=1&season=1&episode=2", path("show")),
        )
        .await;
        assert_eq!(show.matches(r#"<li class="release">"#).count(), 3, "{show}");
        // James lists the show, so its releases can be picked (ruling 25 of the releases plan).
        for said in [
            "This episode · 1080p",
            "Season 1, all 6 episodes · 1080p",
            "This release holds several seasons, so it cannot be picked.",
        ] {
            assert!(show.contains(said), "{said}: {show}");
        }
        assert_eq!(
            show.matches(">Pick this release</button>").count(),
            2,
            "{show}"
        );

        let picked = page_of(&s, "admin", &path("picked")).await;
        assert!(picked.contains("Picked: being fetched (42%)"), "{picked}");
        assert!(picked.contains(">Fetching</span>"), "{picked}");

        let member = page_of(&s, "member", &format!("{}?releases=1", path("film"))).await;
        assert!(!member.contains("Zwart.Hall"), "{member}");
        assert!(!member.contains(r#"class="box releases""#), "{member}");
    }

    /// The admin's stops of the show the search numbers differently draw what the specs check: its
    /// page lists its one copy, which lost its episodes, by its line, which leads to the copy's
    /// page, and says once under it that it lost them, as the copy's page does; the list of the
    /// episode asked for says what number the search knows it by, and the search is asked for that
    /// number. A member's page of the show says nothing of the copy.
    #[tokio::test]
    async fn the_households_numbered_show_draws_what_the_specs_check() {
        const LOST: &str = "None of the episodes in this copy is one TMDB lists, so they are not \
                            in the library. Correct it if you know which they are.";
        let s = household().await;
        let numbered = &s.json["numbered"];
        let show = numbered["show"]["path"].as_str().unwrap();
        let copy = numbered["copy"].as_str().unwrap();
        let page = page_of(&s, "admin", show).await;
        assert_eq!(page.matches(LOST).count(), 1, "{page}");
        assert!(
            page.contains(&format!(
                r#"<a href="{copy}">Episodes not known · 1080p BluRay · added directly</a><p class="lost">{LOST}</p>"#
            )),
            "{page}"
        );
        let copy_page = page_of(&s, "admin", copy).await;
        assert_eq!(copy_page.matches(LOST).count(), 1, "{copy_page}");

        let asked = format!(
            "{show}?releases=1&season={}&episode={}",
            numbered["season"], numbered["episode"]
        );
        let list = page_of(&s, "admin", &asked).await;
        let said = format!(
            "The search knows this episode as {}.",
            numbered["search_knows"].as_str().unwrap()
        );
        assert_eq!(list.matches(&said).count(), 1, "{list}");
        let imdb = imdb_of(NUMBERED_SHOW.1);
        let searched: Vec<String> = s
            .stubs
            .search
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|uri| uri.contains(&imdb))
            .cloned()
            .collect();
        assert!(
            searched
                .iter()
                .all(|uri| uri.contains(&format!("{imdb}:2:2.json"))),
            "{searched:?}"
        );
        assert!(!searched.is_empty());

        let member = page_of(&s, "member", show).await;
        assert!(!member.contains("None of the episodes"), "{member}");
        assert!(!member.contains("/ui/copy/"), "{member}");
        assert!(!member.contains("What the library holds"), "{member}");
    }

    /// The admin's stops of a mark as bad draw what the specs check: the film's copy marked as
    /// bad, whose search found nothing else since, offers no mark of its own; the pack with S01E02
    /// marked offers a mark of the whole copy and of each of its other episodes, and the form of
    /// the third asks why with five radio buttons and one filled button. Each title's page lists
    /// what was turned away for it.
    #[tokio::test]
    async fn the_households_marked_bad_copies_draw_what_the_specs_check() {
        let s = household().await;
        let film = s.json["copies"]["marked_bad"].as_str().unwrap();
        let pack = s.json["copies"]["pack"].as_str().unwrap();
        let page = page_of(&s, "admin", film).await;
        assert!(
            page.contains("Poor sound. Nothing else was found.</p>"),
            "{page}"
        );
        assert!(!page.contains("/bad"), "{page}");

        let page = page_of(&s, "admin", pack).await;
        assert!(page.contains("S01E02 marked as bad by Alex on "), "{page}");
        for href in [
            format!(r#"<a href="{pack}/bad">Mark as bad</a>"#),
            format!(
                r#"<a href="{pack}/bad?file=0" aria-label="Mark this episode as bad: S01E01">Mark this episode as bad</a>"#
            ),
            format!(
                r#"<a href="{pack}/bad?file=2" aria-label="Mark this episode as bad: S01E03">Mark this episode as bad</a>"#
            ),
            format!(
                r#"<a href="{pack}/bad?file=3" aria-label="Mark this episode as bad: S01E04">Mark this episode as bad</a>"#
            ),
            format!(
                r#"<a href="{pack}/bad?file=4" aria-label="Mark this episode as bad: S01E05">Mark this episode as bad</a>"#
            ),
        ] {
            assert!(page.contains(&href), "{href}: {page}");
        }
        assert!(!page.contains(&format!("{pack}/bad?file=1")), "{page}");

        // The stops of a keep: S01E03 lacks the wanted subtitles and is offered one, and S01E05,
        // which Alex keeps, is offered its end. S01E02, marked as bad, is offered none.
        for href in [
            format!(
                r#"<a href="{pack}/keep?file=2" aria-label="Keep this file anyway: S01E03">Keep this file anyway</a>"#
            ),
            format!(
                r#"<a href="{pack}/unkeep?file=4" aria-label="Stop keeping it: S01E05">Stop keeping it</a>"#
            ),
        ] {
            assert_eq!(page.matches(&href).count(), 1, "{href}: {page}");
        }
        assert!(!page.contains(&format!("{pack}/keep?file=1")), "{page}");
        for (path, button) in [
            (format!("{pack}/keep?file=2"), "Keep it"),
            (format!("{pack}/unkeep?file=4"), "Stop keeping it"),
        ] {
            let screen = page_of(&s, "admin", &path).await;
            assert_eq!(
                crate::ui::test_support::filled_buttons(&screen),
                [button],
                "{path}: {screen}"
            );
        }

        let form = page_of(&s, "admin", &format!("{pack}/bad?file=2")).await;
        assert_eq!(form.matches(r#"type="radio""#).count(), 5, "{form}");
        assert_eq!(
            crate::ui::test_support::filled_buttons(&form),
            ["Mark as bad"]
        );
        assert!(form.contains("S01E03 of Zynd Valley (2019)"), "{form}");

        for (key, said) in [
            ("marked_film", "Zyl.Moor.2017.1080p.WEB-DL.x264"),
            ("marked_show", "S01E02: Wrong language"),
        ] {
            let page = page_of(&s, "admin", &path_of(&s, key)).await;
            assert!(
                page.contains("Releases DMM never fetches for this title"),
                "{page}"
            );
            assert!(page.contains(said), "{said}: {page}");
            // The copy marked as bad still serves the title, which is listed and has no ribbon,
            // the film's search that found nothing included.
            assert_eq!(ribbon_in(&page), None, "{page}");
        }
    }

    /// The pack's page, which the survey of every page draws, says under each episode file what
    /// DMM read of its languages: one file passed, one has the wrong sound, one lacks the wanted
    /// subtitles, one is not checked yet, and one Alex keeps whatever its languages. The film's
    /// copy added at the debrid service is not read yet either.
    #[tokio::test]
    async fn the_households_pack_says_what_languages_each_file_has() {
        let s = household().await;
        let pack = s.json["copies"]["pack"].as_str().unwrap();
        let page = page_of(&s, "admin", pack).await;
        for line in [
            "Sound: English. Subtitles: English.",
            "Sound: Russian, English (commentary). Subtitles: English.",
            "Its sound is not in the language set. DMM replaces it when it finds a better release.",
            "Sound: English, Russian. No subtitles.",
            "It has no subtitles in the language set. DMM replaces it when it finds one that has \
             them, with as many points and no worse a source.",
            "DMM has not checked its languages yet.",
            "Sound: French. Subtitles: English.",
        ] {
            let drawn = format!(r#"<p class="languages">{line}</p>"#);
            assert_eq!(page.matches(&drawn).count(), 1, "{line}: {page}");
        }
        let kept = regex::Regex::new(
            r#"<p class="languages">Kept by Alex on \d{1,2} [A-Z][a-z]{2}, though its sound is not in the language set\.</p>"#,
        )
        .unwrap();
        assert_eq!(kept.find_iter(&page).count(), 1, "{page}");
        let film = s.json["copies"]["marked_bad"].as_str().unwrap();
        let page = page_of(&s, "admin", film).await;
        assert!(
            page.contains(r#"<p class="languages">DMM has not checked its languages yet.</p>"#),
            "{page}"
        );
    }

    /// The pack's page says under each episode file what it scores: one of a kind the household
    /// rules out, one in each of three other pictures, and one whose name is all DMM has.
    #[tokio::test]
    async fn the_households_pack_says_what_each_file_scores() {
        let s = household().await;
        let pack = s.json["copies"]["pack"].as_str().unwrap();
        let page = page_of(&s, "admin", pack).await;
        for line in [
            "1080p, BluRay, HEVC, Dolby Vision only, DTS-HD MA, 7.1: 1,155 points. You \
             ruled out this kind: Dolby Vision only.",
            "1080p, BluRay, H.264, SDR, DD+, 5.1: 1,140 points.",
            "1080p, BluRay, HEVC, Dolby Vision with an HDR10 picture, FLAC or PCM, stereo: 1,155 \
             points. DMM counts its English sound track.",
            "1080p, BluRay, H.264, SDR (not stated), sound not stated, channels not stated: 1,140 \
             points. By its name only.",
            "1080p, BluRay, HEVC, HDR10, sound not read yet, channels not read yet: 1,155 points.",
        ] {
            let drawn = format!(r#"<p class="kinds">{line}</p>"#);
            assert_eq!(page.matches(&drawn).count(), 1, "{line}: {page}");
        }
    }

    /// The member's stops of the change of a title on her own list draw what the specs press: her
    /// show's page leads to its change and to the episodes she started, that screen to each of
    /// them, and her film's change to Harbour Master confirms with one button, which changes the
    /// film and leads back to its page with the notice of what was done. The admin, who lists
    /// neither, is offered neither link, and none of it names a copy.
    #[tokio::test]
    async fn the_households_own_changes_draw_what_the_member_stops_need() {
        let s = household().await;
        let film = s.json["own_changes"]["film"]["path"].as_str().unwrap();
        let show = s.json["own_changes"]["show"]["path"].as_str().unwrap();
        // Both are listed titles, whose listers `listers.spec.js` matches on their cards.
        for key in ["own_film", "own_show"] {
            assert_eq!(s.json["titles"][key]["listers"], json!(["Jo"]), "{key}");
        }
        let page = page_of(&s, "member", show).await;
        for link in [
            format!(r#"<a href="{show}/change">This is not Zurich Blue?</a>"#),
            format!(r#"<a href="{show}/started">One episode is something else?</a>"#),
        ] {
            assert!(page.contains(&link), "{link}: {page}");
        }
        let page = page_of(&s, "member", film).await;
        assert!(
            page.contains(&format!(
                r#"<a href="{film}/change">This is not Zuni Mesa?</a>"#
            )),
            "{page}"
        );
        for path in [film, show] {
            let page = page_of(&s, "admin", path).await;
            assert!(!page.contains("This is not"), "{page}");
        }
        let started = page_of(&s, "member", &format!("{show}/started")).await;
        for item in ["S01E01", "S01E02"] {
            let link = format!(r#"<a href="{show}/change?item={item}">{item}</a>"#);
            assert!(started.contains(&link), "{link}: {started}");
            let search = page_of(
                &s,
                "member",
                &format!("{show}/change?item={item}&q=harbour"),
            )
            .await;
            assert!(search.contains("Harbour Master (2018) · Film"), "{search}");
        }
        let path = format!("{film}/change?to=m.301");
        let confirm = page_of(&s, "member", &path).await;
        assert!(confirm.contains(">Change it</button>"), "{confirm}");
        for page in [&started, &confirm] {
            assert!(!page.contains("/ui/copy/"), "{page}");
            assert!(!page.contains(".mkv"), "{page}");
        }
        let drawn = regex::Regex::new(r#"name="drawn" value="([0-9a-f]{16})""#)
            .unwrap()
            .captures(&confirm)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| panic!("no fingerprint: {confirm}"));
        let token = s.json["users"]["member"]["session"].as_str().unwrap();
        let resp =
            s.ui.handle(signed(
                post(
                    &format!("{film}/change"),
                    &format!("to=m.301&drawn={drawn}"),
                ),
                token,
            ))
            .await;
        assert_eq!(resp.status(), hyper::StatusCode::SEE_OTHER);
        let to = resp.headers()["location"].to_str().unwrap().to_string();
        assert_eq!(to, format!("{film}?did=changed&to=m.301"));
        let page = page_of(&s, "member", &to).await;
        assert!(
            page.contains(
                "Changed: what DMM showed as Zuni Mesa (2016) is now the film Harbour Master (2018)."
            ),
            "{page}"
        );
    }

    /// The household holds every state a card and a title's page can be in, so the browser suite
    /// sees each one.
    #[tokio::test]
    async fn the_household_holds_every_state_a_card_and_a_title_page_can_be_in() {
        let s = household().await;
        let library = page_of(&s, "admin", "/ui/library").await;
        for ribbon in [
            "ribbon-keep",
            "ribbon-leave",
            "ribbon-fetch",
            "ribbon-miss",
            ">Not found yet<",
            ">Cannot be fetched<",
            ">Waiting<",
            ">In a set<",
            ">Unmatched<",
        ] {
            assert!(library.contains(ribbon), "{ribbon}: {library}");
        }
        // Two listers who share a letter, told apart by the reason line, which names them.
        let winter_line = crate::ui::test_support::card_of(&library, "Winter Line");
        for part in [
            r#"<p class="reason">On James's and Jo's lists</p>"#,
            r#"<p class="who" aria-hidden="true"><span class="initial">J</span><span class="initial">J</span></p>"#,
        ] {
            assert!(
                winter_line.contains(part),
                "two listers who share a letter: {winter_line}"
            );
        }
        // Each title says who lists it, by name, for the specs.
        for (key, listers) in [
            ("listed", &["Alex", "James", "Jo"][..]),
            ("season_coming", &["James", "Jo"][..]),
            ("cannot_fetch", &["Alex", "Jo"][..]),
            ("under_way", &["Alex", "Jo"][..]),
            ("leaving", &[][..]),
            ("in_a_set", &[][..]),
            ("unsplit_set", &[][..]),
            // Every listed title has a key, so `listers.spec.js` can match each initial it draws.
            ("set_kept", &["James"][..]),
            ("search_only", &[][..]),
            ("missing_episodes", &["James", "Jo"][..]),
            ("missing_cannot_fetch", &["Jo"][..]),
            ("missing_fetching", &["James"][..]),
            ("releases_show", &["James"][..]),
        ] {
            assert_eq!(s.json["titles"][key]["listers"], json!(listers), "{key}");
        }
        // The film in a set DMM could not split says on its card that it stays, and the Leaving
        // filter leaves it out (ruling 23 of the plan).
        let tidal_shift = crate::ui::test_support::card_of(&library, "Tidal Shift");
        assert!(
            tidal_shift
                .contains(r#"<p class="reason">In a set DMM could not split, so it stays</p>"#),
            "{tidal_shift}"
        );
        let leaving = page_of(&s, "admin", "/ui/library?show=leaving").await;
        assert!(leaving.contains("Northern Lights"), "{leaving}");
        assert!(!leaving.contains("Tidal Shift"), "{leaving}");
        assert!(library.contains("poster noposter"), "{library}");
        assert!(
            library.contains("/ui/posters/w342/missing.jpg"),
            "{library}"
        );

        // The admin's library card of a show they are partway through says how far they have got
        // and where they stopped (finding 40 of the follow-up), and names their list and Jo's,
        // and that Jo keeps it (round 1 of task 9, W-M3); a card of a title they do not list says
        // nothing of anyone's progress.
        let slow_rivers = crate::ui::test_support::card_of(&library, "Slow Rivers");
        assert!(
            slow_rivers.contains(
                r#"<p class="progress">6 of 12 watched</p><p class="coming">Last watched S01E06</p><p class="reason">On your list and Jo's, kept forever by Jo</p>"#
            ),
            "{slow_rivers}"
        );
        // One the admin is up to date with says what airs next.
        let tidewater = crate::ui::test_support::card_of(&library, "Tidewater");
        assert!(
            tidewater.contains(
                r#"<p class="progress">9 of 9 watched</p><p class="coming">S02E04 airs on "#
            ),
            "{tidewater}"
        );
        // A title all three list names the two others after the admin's list (finding 39 of the
        // follow-up).
        let quiet_harbour = crate::ui::test_support::card_of(&library, "The Quiet Harbour");
        assert!(
            quiet_harbour.contains(r#"<p class="reason">On your list and on James's and Jo's</p>"#),
            "{quiet_harbour}"
        );
        let winter_line = crate::ui::test_support::card_of(&library, "Winter Line");
        assert!(!winter_line.contains("progress"), "{winter_line}");

        let watchlist = page_of(&s, "admin", "/ui/watchlist").await;
        assert!(
            watchlist.contains("Left your list in the last 7 days"),
            "{watchlist}"
        );
        assert!(watchlist.contains("10 of 10 watched"), "{watchlist}");
        assert!(watchlist.contains("6 of 12 watched"), "{watchlist}");
        assert!(watchlist.contains("9 of 9 watched"), "{watchlist}");
        assert!(watchlist.contains("Partway through"), "{watchlist}");
        // The admin's list has a title in each of the four groups, in their order, and each group
        // in its own order (finding 16 of the follow-up): Slow Rivers, played an hour ago, before
        // the film stopped a day ago; the titles not started by when they went on the list, the
        // newest first, the two put on it a day ago by name.
        let name = |key: &str| s.json["titles"][key]["name"].as_str().unwrap().to_string();
        let names = |keys: &[&str]| keys.iter().map(|k| name(k)).collect::<Vec<_>>();
        assert_eq!(
            crate::ui::test_support::groups(&watchlist),
            vec![
                (
                    "Continue watching".to_string(),
                    names(&["under_way", "partway"])
                ),
                ("Up to date".to_string(), names(&["up_to_date"])),
                (
                    "Not started".to_string(),
                    names(&[
                        "fetching",
                        "no_record",
                        "cannot_fetch",
                        "not_found",
                        "broken_poster",
                        "listed",
                        "kept",
                    ])
                ),
                ("Watched".to_string(), names(&["ended"])),
            ]
        );
        // On the admin's own list a card names only the others who list the title, after its
        // state, and a plain title nobody else lists has no such line (finding 39 of the
        // follow-up).
        let reason = |key: &str| {
            let card = crate::ui::test_support::card_of(&watchlist, &name(key));
            card.split(r#"<p class="reason">"#)
                .nth(1)
                .map(|r| r.split("</p>").next().unwrap().to_string())
        };
        // Jo keeps Slow Rivers and the admin does not; Far Meadow, on Jo's list too, names it as a
        // sentence of its own after the colon (round 1 of task 9, W-M3 and W-I1).
        assert_eq!(
            reason("under_way").as_deref(),
            Some("Also on Jo's list, where it is kept forever")
        );
        assert_eq!(
            reason("cannot_fetch").as_deref(),
            Some("Cannot be fetched: its details are incomplete. Also on Jo's list.")
        );
        assert_eq!(
            reason("listed").as_deref(),
            Some("Also on James's and Jo's lists")
        );
        assert_eq!(reason("kept").as_deref(), Some("Kept forever"));
        assert_eq!(reason("fetching").as_deref(), Some("Being fetched"));
        assert_eq!(reason("partway"), None);
        assert_eq!(reason("broken_poster"), None);
        let slow_rivers = crate::ui::test_support::card_of(&watchlist, "Slow Rivers");
        assert!(
            slow_rivers.contains(
                r#"<p class="who" aria-hidden="true"><span class="initial">J</span></p>"#
            ),
            "{slow_rivers}"
        );
        assert!(slow_rivers.contains("Last watched S01E06"), "{slow_rivers}");

        // The shows that miss episodes carry the ribbon of their first missing episode's state,
        // and their line names the episodes of each state (rules 13 and 14 of the
        // watchlist-fetch-states design): in the library after whose lists they are on, on Jo's own
        // list before the others, and on a title's page as its status line (rule 15).
        let zodiac = "S02E01 not found yet, S02E02 being fetched, S02E03 waiting to be fetched. \
                      DMM keeps looking.";
        let zone = "S02E01 cannot be fetched. The show's details are incomplete.";
        for (key, ribbon, line) in [
            (
                "missing_episodes",
                ("ribbon ribbon-miss", "Not found yet"),
                format!("On James's and Jo's lists, {zodiac}"),
            ),
            (
                "missing_cannot_fetch",
                ("ribbon ribbon-miss", "Cannot be fetched"),
                format!("On Jo's list, {zone}"),
            ),
            (
                "missing_fetching",
                ("ribbon ribbon-fetch", "Fetching"),
                "On James's list, S02E01 being fetched".to_string(),
            ),
        ] {
            let card = crate::ui::test_support::card_of(&library, &name(key));
            let ribbon = (ribbon.0.to_string(), ribbon.1.to_string());
            assert_eq!(ribbon_in(card), Some(ribbon), "{key}: {card}");
            assert!(
                card.contains(&format!(r#"<p class="reason">{line}</p>"#)),
                "{key}: {line}: {card}"
            );
            let page = page_of(&s, "admin", &path_of(&s, key)).await;
            assert!(
                page.contains(&format!(r#"<p class="status">{line}</p>"#)),
                "{key}: {line}: {page}"
            );
        }
        let jos = page_of(&s, "member", "/ui/watchlist").await;
        for (key, line) in [
            (
                "missing_episodes",
                format!("{zodiac} Also on James's list."),
            ),
            ("missing_cannot_fetch", zone.to_string()),
        ] {
            let card = crate::ui::test_support::card_of(&jos, &name(key));
            assert!(
                card.contains(&format!(r#"<p class="reason">{line}</p>"#)),
                "{key}: {line}: {card}"
            );
        }
        let finished = page_of(&s, "admin", "/ui/finished").await;
        assert!(finished.contains("Harbour Lights"), "{finished}");

        let day = crate::ui::model::short_date;
        let lost_signal = s.app.store.all_fetch_misses().await[&movie_slot(104)];
        for (title, part) in [
            ("ended", "Show (ended)".to_string()),
            ("season_coming", "Show (season 2 coming on".to_string()),
            // Coming in, its copy's line leaves out "fetched for a list" (fix round 1, P-M7). An
            // admin's copy lines each lead to the copy's page, so each ends its link.
            (
                "fetching",
                ">1 episode, season 1 · 1080p BluRay · being fetched (42%)</a></li>".to_string(),
            ),
            (
                "waiting",
                "It is on a list, so DMM looks for it at its next run.".to_string(),
            ),
            ("kept", "kept forever".to_string()),
            // A film the set keeps says so as its card does, names the film it stays with, and
            // its copy's line says it came in the set DMM fetched for that film (rules 57 and 58).
            (
                "in_a_set",
                r#"<p class="status">In a set with The Lighthouse Keeper, so it stays</p>"#
                    .to_string(),
            ),
            (
                "in_a_set",
                "It is on no list, but stays: it is part of a set with The Lighthouse Keeper, and \
                 leaves when the set does."
                    .to_string(),
            ),
            (
                "in_a_set",
                ">Film · 1080p BluRay · part of a set of 3 films · came with The Lighthouse \
                 Keeper</a></li>"
                    .to_string(),
            ),
            // A film in a set DMM could not split says it stays, and why, and its copy's line
            // keeps its form (ruling 23 of the plan).
            (
                "unsplit_set",
                r#"<p class="status">In a set DMM could not split, so it stays</p>"#.to_string(),
            ),
            (
                "unsplit_set",
                "It is on no list, but stays: its copy is in a set whose other films DMM could \
                 not tell apart, and DMM never removes such a set."
                    .to_string(),
            ),
            (
                "unsplit_set",
                ">Film · 1080p BluRay · added directly</a></li>".to_string(),
            ),
            // Missed twice, the last a day ago: searched again in six days (finding 37 of the
            // follow-up).
            (
                "not_found",
                format!(
                    "On your list, not found yet. DMM looks again on {}.",
                    day(crate::fetch_pacing::next_try_at(&lost_signal))
                ),
            ),
            (
                "cannot_fetch",
                "On your list and Jo's, cannot be fetched: its details are incomplete".to_string(),
            ),
            ("leaving", "Leaving on".to_string()),
            // A title's page says what the library's card says, with two others (round 1 of task
            // 9, W-M5) and with another's keep (W-M3).
            (
                "listed",
                r#"<p class="status">On your list and on James's and Jo's</p>"#.to_string(),
            ),
            // Its copy's line is the one it had before the copy held a corrected file beside the
            // film: the file set aside counts for nothing in it.
            (
                "listed",
                ">Film · 1080p BluRay · added directly</a></li>".to_string(),
            ),
            (
                "under_way",
                r#"<p class="status">On your list and Jo's, kept forever by Jo</p>"#.to_string(),
            ),
            // A settled copy whose torrent went back to unfinished is being fetched again, on the
            // status line and on its copy's line (rules 7 and 8 of the watchlist-fetch-states
            // design).
            (
                "unfinished",
                r#"<p class="status">On James's list, being fetched</p>"#.to_string(),
            ),
            (
                "unfinished",
                ">Film · 1080p BluRay · being fetched (63%)</a></li>".to_string(),
            ),
            // A show missing episodes draws the season it holds and the episode coming in.
            (
                "missing_episodes",
                ">6 episodes, season 1 · 1080p BluRay · added directly</a></li>".to_string(),
            ),
            (
                "missing_episodes",
                ">1 episode, season 2 · 1080p BluRay · being fetched</a></li>".to_string(),
            ),
        ] {
            let body = page_of(&s, "admin", &path_of(&s, title)).await;
            assert!(body.contains(&part), "{title}: {part}: {body}");
        }
        // The page of the title DMM cannot fetch says so once, with no box of what can be fetched.
        let cannot = page_of(&s, "admin", &path_of(&s, "cannot_fetch")).await;
        assert_eq!(cannot.matches("its details are incomplete").count(), 1);
        assert!(!cannot.contains("What can be fetched"), "{cannot}");
        // Nothing the household shows says "download" (finding 38 of the follow-up).
        let fetching = page_of(&s, "admin", &path_of(&s, "fetching")).await;
        crate::ui::html::wording::assert_wording(&fetching);
        let waiting = page_of(&s, "admin", &path_of(&s, "waiting")).await;
        assert!(waiting.contains("data-availability"), "{waiting}");
        let search_only = page_of(&s, "admin", &path_of(&s, "search_only")).await;
        assert!(search_only.contains("Harbour Master"), "{search_only}");

        let searches = &s.json["searches"];
        let several = page_of(
            &s,
            "member",
            &format!("/ui/search?q={}", searches["several"].as_str().unwrap()),
        )
        .await;
        assert!(
            several.contains("Harbour Master") && several.contains("A Harbour in Winter"),
            "{several}"
        );
        let none = page_of(
            &s,
            "member",
            &format!("/ui/search?q={}", searches["none"].as_str().unwrap()),
        )
        .await;
        assert!(none.contains("Nothing matches that."), "{none}");
        let failing = page_of(
            &s,
            "member",
            &format!("/ui/search?q={}", searches["failing"].as_str().unwrap()),
        )
        .await;
        assert!(
            failing.contains("Search got no answer from TMDB."),
            "{failing}"
        );
    }

    /// The stub of TMDB answers a second page, TMDB's year filter and its find for an IMDB number,
    /// all on loopback: the search that finds several titles has one more film on a second page,
    /// so its first page draws the count and "More results", which the survey photographs and the
    /// walk presses, and lands on the last card it draws, which that film follows on the second;
    /// the words and a year find the film the search finds of that year, and nothing for a year
    /// none of its titles has; a title's IMDB number finds that title alone (task 12 of the
    /// follow-up fixes); and the search whose second page TMDB refuses draws the view of its first
    /// with the line that says so, which the survey photographs (task 13).
    #[tokio::test]
    async fn the_tmdb_stub_answers_a_second_page_a_year_and_an_imdb_number() {
        let s = household().await;
        let several = s.json["searches"]["several"].as_str().unwrap();
        let first = page_of(&s, "admin", &format!("/ui/search?q={several}")).await;
        assert!(
            first.contains(concat!(
                r#"<div class="search-more"><p class="count">Showing 5 of 6 titles that match.</p>"#,
                r#"<p class="alone"><a href="/ui/search?q=harbour&amp;pages=2#card-m-303" data-busy="Searching…">More results</a></p></div>"#
            )),
            "{first}"
        );
        assert!(!first.contains("Harbour Bells"), "{first}");
        let second = page_of(&s, "admin", &format!("/ui/search?q={several}&pages=2")).await;
        let after = &second[second
            .find(r#"id="card-m-303""#)
            .expect("the card landed on")..];
        let next = after[1..].find("<article").map(|at| &after[1 + at..]);
        assert!(
            next.is_some_and(|card| card.starts_with(r#"<article class="card" id="card-m-304""#)),
            "{second}"
        );
        assert!(second.contains("Harbour Bells"), "{second}");
        assert!(!second.contains("More results"), "{second}");
        let year = page_of(&s, "admin", &format!("/ui/search?q={several}%202018")).await;
        let at = |body: &str, name: &str| body.find(name).unwrap_or(usize::MAX);
        assert!(at(&year, "Harbour Master") < usize::MAX, "{year}");
        assert!(!year.contains("Harbour Lights"), "{year}");
        // Paper Kites is of 2021, but the search for "harbour" does not find it.
        let other_year = page_of(&s, "admin", &format!("/ui/search?q={several}%202021")).await;
        assert!(!other_year.contains("<article"), "{other_year}");
        assert!(other_year.contains("Nothing matches that."), "{other_year}");
        let number = page_of(&s, "admin", &format!("/ui/search?q={}", imdb_of(301))).await;
        assert!(number.contains("Harbour Master"), "{number}");
        assert_eq!(number.matches("<article").count(), 1, "{number}");
        let unknown = page_of(&s, "admin", "/ui/search?q=tt0000999").await;
        assert!(
            unknown.contains("Nothing matches that number."),
            "{unknown}"
        );
        // The search whose second page TMDB refuses at once: its view of two pages falls back to
        // the first, says so above the count, and "More results" asks again (task 13).
        let part = s.json["searches"]["more_failing"].as_str().unwrap();
        let fell = page_of(&s, "admin", &format!("/ui/search?q={part}&pages=2")).await;
        assert_eq!(fell.matches("<article").count(), 5, "{fell}");
        assert!(
            fell.contains(concat!(
                r#"<div class="search-more"><p class="problem">Search got no answer from TMDB for more results. Try again in a minute.</p>"#,
                r#"<p class="count">Showing 5 of 6 titles that match.</p>"#,
                r#"<p class="alone"><a href="/ui/search?q=harbours&amp;pages=2&amp;again=1#card-m-303" data-busy="Searching…">More results</a></p></div>"#
            )),
            "{fell}"
        );
        let asked = s.stubs.tmdb.seen();
        for part in [
            "/search/movie?api_key=k&query=harbour&page=2",
            "/search/movie?api_key=k&query=harbours&page=2",
            "primary_release_year=2018",
            "first_air_date_year=2018",
            "/find/tt0000301?",
        ] {
            assert!(asked.iter().any(|a| a.contains(part)), "{part}: {asked:?}");
        }
    }

    /// The household's collection holds what the specs need: four films in order of release, though
    /// the stub lists them in another, of which the admin lists the last and nobody the others.
    #[tokio::test]
    async fn the_households_collection_draws_what_the_specs_check() {
        let s = household().await;
        let path = s.json["collection"]["path"].as_str().expect("its page");
        let body = page_of(&s, "admin", path).await;
        let name = s.json["collection"]["name"].as_str().unwrap();
        assert!(body.contains(&format!("<h1>{name}</h1>")), "{body}");
        assert!(body.contains("4 films, 1998 to 2019"), "{body}");
        let cards: Vec<&str> = body.split("<article ").skip(1).collect();
        assert_eq!(cards.len(), 4, "{body}");
        for (card, (film, listed)) in cards.iter().zip([
            ("Harbour of Glass", false),
            ("Harbour Bells", false),
            ("Harbour Master", false),
            ("The Quiet Harbour", true),
        ]) {
            assert!(card.contains(&format!(">{film} <span")), "{film}: {card}");
            assert_eq!(!card.contains("Add to my list"), listed, "{film}: {card}");
        }

        // The two ways to it: a search that finds it above one film, and that film's page.
        let link = format!(r#"<a href="{path}">{name}</a>"#);
        let words = s.json["searches"]["collection"].as_str().unwrap();
        let address = format!("/ui/search?q={}", urlencoding::encode(words));
        let search = page_of(&s, "admin", &address).await;
        assert!(search.contains(&link), "{search}");
        let line = "Collection · 4 films, 1998 to 2019";
        assert!(search.contains(line), "{search}");
        assert_eq!(search.matches("<article").count(), 1, "{search}");
        let film = s.json["titles"]["search_only"]["path"].as_str().unwrap();
        let film = page_of(&s, "admin", film).await;
        assert!(film.contains(&format!("Part of {link}")), "{film}");
    }

    /// The ended show is in a state that lasts: its entry counts from setup, after the plays, so
    /// the rule the episode monitor applies does not take it off, while the Finished titles page,
    /// which reads the whole history, offers it.
    #[tokio::test]
    async fn the_ended_show_stays_on_its_list_and_is_offered_as_finished() {
        let s = household().await;
        let store = &s.app.store;
        let alex = &s.json["users"]["admin"]["name"];
        let user = store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == alex.as_str().unwrap())
            .unwrap();
        let entry = store
            .all_list_entries()
            .await
            .into_iter()
            .find(|e| e.user_id == user.id && e.tmdb_id == 201)
            .unwrap();
        let watch = store.get_watch(user.id.clone(), MediaType::Show, 201).await;
        let record = store.get_title(MediaType::Show, 201).await;
        assert!(entry.counts_from.is_some());
        assert!(!crate::watchlist::show_probably_finished_from(
            watch.as_ref(),
            entry.counts_from,
            record.as_ref()
        ));
        assert!(crate::users::finished_by_history(
            watch.as_ref(),
            &MediaType::Show,
            record.as_ref()
        ));
    }

    /// The fragment route answers what the release search stub offers, and a poster comes from the
    /// stub image host while one whose address fails answers 404.
    #[tokio::test]
    async fn the_household_answers_availability_and_posters_from_its_stubs() {
        let s = household().await;
        let fragment = page_of(
            &s,
            "admin",
            &format!("{}/availability", path_of(&s, "waiting")),
        )
        .await;
        assert!(
            fragment.starts_with(r#"<p class="availability">Available now"#),
            "{fragment}"
        );
        assert!(
            s.stubs
                .search
                .seen()
                .iter()
                .any(|t| t.contains("/stream/movie/tt0000103")),
            "{:?}",
            s.stubs.search.seen()
        );
        let token = s.json["users"]["admin"]["session"].as_str().unwrap();
        let poster =
            s.ui.handle(signed(get("/ui/posters/w342/quiet-harbour.png"), token))
                .await;
        assert_eq!(poster.status(), hyper::StatusCode::OK);
        assert_eq!(poster.headers()["content-type"], "image/png");
        let missing =
            s.ui.handle(signed(get("/ui/posters/w342/missing.jpg"), token))
                .await;
        assert_eq!(missing.status(), hyper::StatusCode::NOT_FOUND);
    }

    /// Setup has not started: the first screen is the admin's, which offers the Jellyfin account
    /// the walk links the admin to, and the library holds titles for the library step to show.
    /// Linked to that account, the admin has played the film the finished titles screen offers.
    /// The reading variant shows the library step while the first read runs.
    #[tokio::test]
    async fn the_setup_scenarios_start_where_the_walk_and_the_reading_screen_need() {
        let s = setup().await;
        let resp = s.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), hyper::StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains(r#"<li class="current" aria-current="step">1 Admin</li>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<option value="jf-sam">sam</option>"#),
            "{body}"
        );
        assert_eq!(s.json["jellyfin_account"], "sam");
        let client = s.app.jellyfin_client.get().expect("Jellyfin is set up");
        let items = client.user_items("jf-sam").await.unwrap();
        let played: Vec<Option<u64>> = items
            .iter()
            .filter(|i| i.played)
            .map(|i| i.tmdb_id)
            .collect();
        assert_eq!(played, [Some(1)]);
        assert_eq!(s.json["finished"], "Northern Lights");

        let s = setup_reading().await;
        let resp = s.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), hyper::StatusCode::OK);
        assert!(resp.headers().contains_key("refresh"));
        let body = body_text(resp).await;
        assert!(
            body.contains("The library is being read for the first time: 342 of 1,210 checked."),
            "{body}"
        );
    }

    /// The browser suite's check of the record of every control pressed: a run whose record is the
    /// page passes, and one whose record differs, has none, or whose projects differ, fails with a
    /// sentence that says what to do.
    #[test]
    fn the_record_check_passes_only_a_record_in_step_with_the_page() {
        let dir = std::env::temp_dir().join(format!("dmm-record-{}", crate::auth::random_hex(8)));
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let docs = dir.join("clickthrough.md");
        std::fs::write(&docs, "# Every control pressed\n").unwrap();

        let why = record_in_step(&out, &docs).unwrap_err();
        assert!(why.contains("made no record"), "{why}");

        std::fs::write(out.join("clickthrough.md"), "# Every control pressed\n").unwrap();
        assert_eq!(record_in_step(&out, &docs), Ok(()));

        std::fs::write(
            out.join("clickthrough.md"),
            "# Every control pressed\n\nmore\n",
        )
        .unwrap();
        let why = record_in_step(&out, &docs).unwrap_err();
        assert!(why.contains("out of step"), "{why}");
        assert!(
            why.contains("cp target/ui-tests/clickthrough.md docs/clickthrough.md"),
            "{why}"
        );

        std::fs::write(
            out.join("clickthrough-differences.txt"),
            "library: firefox differs\n",
        )
        .unwrap();
        let why = record_in_step(&out, &docs).unwrap_err();
        assert!(why.contains("library: firefox differs"), "{why}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Whether a GET of `address` gets an answer.
    async fn answers(address: &str) -> bool {
        reqwest::Client::new()
            .get(address)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .is_ok()
    }

    /// A scenario the control endpoint started answers on its own port until it is ended, and then
    /// every port it started, its stubs' among them, is closed: the walk that presses every control
    /// starts a scenario for each press and ends it after.
    #[tokio::test]
    async fn an_ended_scenario_closes_every_port_it_started() {
        for name in [
            "household",
            "household-jellyfin",
            "household-moved",
            "setup",
            "setup-reading",
        ] {
            let json = start(name).await.unwrap();
            let base = json["base"].as_str().unwrap().to_string();
            let page = format!("{base}/ui/signin");
            assert!(answers(&page).await, "{name}");
            let port = base.rsplit(':').next().unwrap().to_string();
            // The UI's own port and the five stubs'.
            assert_eq!(end(&port), Some(6), "{name}");
            tokio::task::yield_now().await;
            assert!(!answers(&page).await, "{name}");
            assert_eq!(end(&port), None, "{name}: ended twice");
        }
        assert_eq!(end("1"), None);
    }

    /// The household names each of its users' ids, so that a spec can name a user in an address
    /// by the user's name.
    #[tokio::test]
    async fn the_household_names_its_users_ids() {
        for s in [household().await, household_jellyfin().await] {
            let users = s.app.store.all_users().await;
            for who in ["admin", "member", "other"] {
                let name = s.json["users"][who]["name"].as_str().unwrap();
                let id = s.json["users"][who]["id"].as_str().unwrap();
                assert!(users.iter().any(|u| u.name == name && u.id == id), "{who}");
            }
        }
    }

    /// Whether `address` is on this machine's loopback.
    fn on_loopback(address: &str) -> bool {
        reqwest::Url::parse(address)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .is_some_and(|host| host == "127.0.0.1")
    }

    /// A search through the release search the scenario holds now reaches the release search
    /// stub, straight or with the stub as its proxy, and finds the stub's release.
    async fn searches_the_stub(s: &Scenario, save: &str) {
        let asked = s.stubs.search.seen().len();
        let found = s
            .app
            .scraper
            .find("tt0000101", MediaKind::Movie, None, None)
            .await
            .unwrap_or_else(|_| panic!("{save}: the search failed"));
        assert_eq!(found.len(), 1, "{save}");
        assert_eq!(s.stubs.search.seen().len(), asked + 1, "{save}");
    }

    /// Every client of a scenario sends its requests to a stub on loopback, and so does every
    /// client each save the pages can make without an address typed builds: TMDB and its image
    /// host, Cinemeta, the tests of a token and of a key, the provider client a new token builds,
    /// for TorBox or for Real-Debrid, the release search, as stored, rebuilt, or with its address,
    /// its proxy or both cleared, and, in the household with Jellyfin and in setup, the Jellyfin
    /// client and the test of the Jellyfin connection as stored. Where each would send is read
    /// before any request is sent, so a scenario that has lost a redirect fails before it sends
    /// made-up credentials to a real service. A failure names the client, never its address.
    #[tokio::test]
    async fn every_client_of_a_scenario_sends_to_loopback_only() {
        for s in [
            household().await,
            setup().await,
            household_jellyfin().await,
            household_moved().await,
        ] {
            let app = &s.app;
            let clients = [
                "the provider clients and a token's test",
                "a TMDB key's test",
                "the release search a save builds",
            ];
            for (client, address) in clients.iter().zip(app.connections.redirects()) {
                assert!(
                    address.as_deref().is_some_and(on_loopback),
                    "{client} is not sent to loopback"
                );
            }
            assert!(Arc::ptr_eq(&app.tmdb_client, &app.connections.tmdb));
            for address in app.tmdb_client.addresses() {
                assert!(on_loopback(address), "TMDB's client is not on loopback");
            }
            for address in app.cinemeta.addresses() {
                assert!(on_loopback(address), "Cinemeta's client is not on loopback");
            }
            // Jellyfin is the one the settings record names, and only the household with Jellyfin
            // and setup name one.
            let jellyfin = app.jellyfin_client.get();
            let named = &s.settings.jellyfin;
            assert_eq!(jellyfin.is_some(), named.url.is_some());
            if let Some(client) = &jellyfin {
                assert!(
                    on_loopback(client.address()),
                    "Jellyfin's client is not on loopback"
                );
                assert!(
                    named.url.as_deref().is_some_and(on_loopback),
                    "the stored Jellyfin address is not on loopback"
                );
            }
            let stored = app.scraper.base_url().unwrap();
            assert!(
                on_loopback(&stored),
                "the release search is not on loopback"
            );
            assert!(on_loopback(
                s.settings.debrid.scraper_addon_url.as_deref().unwrap()
            ));
            assert!(on_loopback(
                s.settings.debrid.scraper_proxy_url.as_deref().unwrap()
            ));

            // Then each is sent a request, and the stubs see them.
            searches_the_stub(&s, "as stored").await;
            app.tmdb_client.check_key().await.unwrap();
            assert!(s
                .stubs
                .tmdb
                .seen()
                .contains(&"/authentication?api_key=k".to_string()));
            app.tmdb_client.poster("w342", "any.png").await.unwrap();
            assert_eq!(s.stubs.images.seen(), ["/w342/any.png"]);
            assert_eq!(
                app.connections
                    .test_debrid(ProviderKind::TorBox, "tb2")
                    .await
                    .unwrap(),
                ACCOUNT
            );
            app.connections.test_tmdb("k2").await.unwrap();
            assert!(s
                .stubs
                .tmdb
                .seen()
                .contains(&"/authentication?api_key=k2".to_string()));
            if let Some(client) = &jellyfin {
                assert_eq!(
                    client.users().await.unwrap().len(),
                    s.stubs.jellyfin_serves.accounts.len()
                );
                assert_eq!(s.stubs.jellyfin.seen(), ["/Users"]);
                // A save of the Jellyfin group that types no address tests the stored one.
                let info = crate::connections::test_jellyfin(
                    named.url.as_deref().unwrap(),
                    named.api_key.as_deref().unwrap(),
                    named.rclone_mount_path.as_deref().unwrap(),
                )
                .await
                .unwrap();
                assert_eq!(info.id, JELLYFIN_SERVER);
                assert_eq!(
                    s.stubs.jellyfin.seen(),
                    ["/Users", "/Users", "/System/Info"]
                );
            } else {
                assert_eq!(s.stubs.jellyfin.seen(), Vec::<String>::new());
            }

            type Change = fn(&mut Settings);
            let saves: [(&str, Change); 7] = [
                ("another token", |s| s.debrid.token = Some("tb2".into())),
                ("a switch to Real-Debrid with a token typed", |s| {
                    s.debrid.provider = Some("realdebrid".into());
                    s.debrid.token = Some("rd2".into());
                }),
                ("another interval", |s| {
                    s.debrid.scraper_min_interval_ms = 1_200
                }),
                ("another TMDB key", |s| s.tmdb.api_key = Some("k2".into())),
                ("the proxy cleared", |s| s.debrid.scraper_proxy_url = None),
                ("the release search address cleared", |s| {
                    s.debrid.scraper_addon_url = None
                }),
                ("the address and the proxy cleared", |s| {
                    s.debrid.scraper_addon_url = None;
                    s.debrid.scraper_proxy_url = None;
                }),
            ];
            for (save, change) in saves {
                let mut settings = s.settings.clone();
                change(&mut settings);
                app.connections
                    .apply(&settings.to_config(&no_environment()))
                    .unwrap();
                let search = app
                    .scraper
                    .base_url()
                    .unwrap_or_else(|| panic!("{save}: no release search"));
                assert!(
                    on_loopback(&search),
                    "{save}: the release search left loopback"
                );
                let after = app.jellyfin_client.get();
                assert_eq!(after.is_some(), jellyfin.is_some(), "{save}");
                if let Some(client) = &after {
                    assert!(
                        on_loopback(client.address()),
                        "{save}: Jellyfin's client left loopback"
                    );
                }
                searches_the_stub(&s, save).await;
                let asked = s.stubs.torbox.seen().len();
                assert_eq!(app.provider.account_id().await.unwrap(), ACCOUNT, "{save}");
                if settings.debrid.token != s.settings.debrid.token {
                    assert_eq!(s.stubs.torbox.seen().len(), asked + 1, "{save}");
                }
                app.connections
                    .apply(&s.settings.to_config(&no_environment()))
                    .unwrap();
            }
        }
    }

    /// A poster is a PNG: the signature, then chunks that each end with their CRC, the last of
    /// them IEND, whose CRC is fixed; image data past one stored deflate block takes a second
    /// block, and the zlib stream ends with the Adler-32 of the data.
    #[test]
    fn a_poster_is_a_png() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        let image = png(4, 6, [10, 20, 30]);
        assert!(image.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(image.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));

        // 200 rows of 1 + 200 * 3 bytes: 120,200 bytes, past the 65,535 of one stored block.
        let image = png(200, 200, [1, 2, 3]);
        let idat = 8 + 25;
        let len = u32::from_be_bytes(image[idat..idat + 4].try_into().unwrap()) as usize;
        assert_eq!(&image[idat + 4..idat + 8], b"IDAT");
        let zlib = &image[idat + 8..idat + 8 + len];
        let raw_len = 200 * (1 + 200 * 3);
        assert_eq!(len, 2 + (5 + 65_535) + (5 + raw_len - 65_535) + 4);
        assert_eq!(zlib[2], 0, "the first block is not the last");
        assert_eq!(&zlib[3..5], &65_535u16.to_le_bytes());
        let second = 2 + 5 + 65_535;
        assert_eq!(zlib[second], 1, "the second block is the last");
        let rest = u16::try_from(raw_len - 65_535).unwrap();
        assert_eq!(&zlib[second + 1..second + 3], &rest.to_le_bytes());
        let row: Vec<u8> = std::iter::once(0)
            .chain([1u8, 2, 3].iter().copied().cycle().take(600))
            .collect();
        assert_eq!(&zlib[len - 4..], &adler32(&row.repeat(200)).to_be_bytes());
    }
}
