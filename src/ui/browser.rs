//! The fixtures of the browser suite in `ui-tests/`, and the one ignored test that runs it.
//!
//! The suite runs Playwright in its Docker image and loads the pages in Chromium, Firefox and
//! WebKit. The pages it loads are served from here: each scenario is the real [`UiService`] on a
//! loopback port, over an in-memory store built in code as the page tests build theirs, with every
//! outside service a stub on loopback. Nothing here reads the environment or `.env`, holds a real
//! token, or sends a request to TMDB, a debrid service, Jellyfin or Trakt.
//!
//! The specs ask the control endpoint for a fresh scenario, once for each spec file in each
//! worker, so each file starts from a known state whatever ran before it and in whichever
//! browser: `POST /scenario/household` or `POST /scenario/setup` starts one and answers its
//! address and what the specs need to know of it, as JSON.

use crate::acquire::{AcquisitionEngine, HttpProber, TmdbTitleValidator};
use crate::release::{QualitySummary, RawCandidate};
use crate::scraper::{MediaKind, MockScraper};
use crate::settings::Settings;
use crate::store::{
    movie_slot, AcquireRequest, OwnedRecord, OwnedStatus, Provenance, ProvenanceEntry, Store,
    WantedRecord, WantedSources, WatchedState,
};
use crate::titles::{utc_date, TitleRecord, TITLE_DETAILS_VERSION};
use crate::tmdb_client::{LastSeason, NextEpisode, ShowStatus, TmdbClient};
use crate::ui::test_support::{before_setup_on, person, session};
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
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

/// The tag the suite's image is built under.
const IMAGE: &str = "dmm-ui-tests";

/// A day, in seconds.
const DAY: u64 = 86_400;

// ── loopback servers ─────────────────────────────────────────────────────────

/// Serve every connection on a new loopback port with `handler`, until the test ends. Returns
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
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let answer = handler(req);
                    async move { Ok::<_, Infallible>(answer.await) }
                });
                // A browser that goes away mid-answer is no failure of the page.
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    base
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
    // 8 bits a channel, RGB, deflate, no filter method beyond the standard, no interlace.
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
async fn image_host() -> String {
    serve(|req: Request<Incoming>| async move {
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
        reply(
            StatusCode::OK,
            "image/png",
            png(100, 150, POSTER_COLOURS[pick]),
        )
    })
    .await
}

// ── the TMDB stub ────────────────────────────────────────────────────────────

/// What the TMDB stub could say of a title: the titles a search finds, and the titles the library
/// does not hold whose details a page or a list add asks for.
struct Known {
    media_type: MediaType,
    id: u64,
    name: &'static str,
    year: &'static str,
    poster: Option<&'static str>,
    /// How popular TMDB says it is, which orders the search results.
    popularity: f64,
    /// Found by the search that finds several titles.
    found: bool,
    /// TMDB answers its details: the titles the library does not hold.
    details: bool,
}

const KNOWN: [Known; 7] = [
    Known {
        media_type: MediaType::Movie,
        id: 101,
        name: "The Quiet Harbour",
        year: "2019",
        poster: Some("/quiet-harbour.png"),
        popularity: 50.0,
        found: true,
        details: false,
    },
    Known {
        media_type: MediaType::Movie,
        id: 103,
        name: "Paper Kites",
        year: "2021",
        poster: Some("/paper-kites.png"),
        popularity: 5.0,
        found: false,
        details: true,
    },
    Known {
        media_type: MediaType::Movie,
        id: 104,
        name: "Lost Signal",
        year: "2003",
        poster: Some("/lost-signal.png"),
        popularity: 5.0,
        found: false,
        details: true,
    },
    Known {
        media_type: MediaType::Show,
        id: 201,
        name: "Harbour Lights",
        year: "2014",
        poster: Some("/harbour-lights.png"),
        popularity: 30.0,
        found: true,
        details: false,
    },
    Known {
        media_type: MediaType::Movie,
        id: 301,
        name: "Harbour Master",
        year: "2018",
        poster: Some("/harbour-master.png"),
        popularity: 40.0,
        found: true,
        details: true,
    },
    Known {
        media_type: MediaType::Show,
        id: 302,
        name: "A Harbour in Winter",
        year: "2020",
        poster: Some("/harbour-in-winter.png"),
        popularity: 20.0,
        found: true,
        details: true,
    },
    Known {
        media_type: MediaType::Movie,
        id: 303,
        name: "Harbour of Glass",
        year: "1998",
        poster: None,
        popularity: 10.0,
        found: true,
        details: true,
    },
];

/// The search that finds several titles, the one that finds none, and the one TMDB refuses.
const SEARCH_SEVERAL: &str = "harbour";
const SEARCH_NONE: &str = "zzzz";
const SEARCH_FAILING: &str = "fail";

/// A title's IMDB id in the stubs.
fn imdb_of(id: u64) -> String {
    format!("tt{id:07}")
}

/// What TMDB answers for `known`'s details: the movie or show, with its external ids and videos
/// appended, as `TmdbClient::title_card` and `TmdbClient::details` read them.
fn details_of(known: &Known) -> Value {
    let (name_key, date_key) = match known.media_type {
        MediaType::Movie => ("title", "release_date"),
        MediaType::Show => ("name", "first_air_date"),
    };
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
    }
    body
}

/// The stub of TMDB's API. A search for [`SEARCH_SEVERAL`] finds the [`KNOWN`] titles marked
/// found, one for [`SEARCH_FAILING`] is refused with a 401 (a client error, which the client does
/// not retry), and any other finds nothing. The details of a title the library does not hold come
/// from [`KNOWN`]; anything else answers 404, which a page reads as TMDB having no newer record.
async fn tmdb_stub() -> String {
    serve(|req: Request<Incoming>| async move {
        let path = req.uri().path().to_string();
        let query = query_of(&req);
        let searched = query
            .iter()
            .find(|(k, _)| k == "query")
            .map(|(_, v)| v.to_lowercase());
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
            let results: Vec<Value> = KNOWN
                .iter()
                .filter(|k| k.found && k.media_type == media_type)
                .filter(|_| searched.as_deref() == Some(SEARCH_SEVERAL))
                .map(|k| {
                    json!({
                        "id": k.id,
                        "title": k.name,
                        "release_date": format!("{}-04-12", k.year),
                        "poster_path": k.poster,
                        "overview": format!("What happens in {}.", k.name),
                        "popularity": k.popularity,
                    })
                })
                .collect();
            return json_reply(StatusCode::OK, &json!({"page": 1, "results": results}));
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
            _ => json_reply(StatusCode::NOT_FOUND, &json!({"status_code": 34})),
        }
    })
    .await
}

/// The stub a connection's test reaches in setup: TorBox, which takes the token `tb` (the
/// settings record's) and lists an empty account, and TMDB, which takes the key `k`.
async fn connection_stub() -> String {
    serve(|req: Request<Incoming>| async move {
        let bearer = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some("Bearer tb");
        let path = req.uri().path().to_string();
        let key = query_of(&req)
            .into_iter()
            .any(|(k, v)| k == "api_key" && v == "k");
        match path.as_str() {
            "/authentication" if key => {
                json_reply(StatusCode::OK, &json!({"success": true, "status_code": 1}))
            }
            "/user/me" if bearer => json_reply(
                StatusCode::OK,
                &json!({"success": true, "data": {"id": 7_340_001}}),
            ),
            p if bearer && p.starts_with("/torrents/mylist") => {
                json_reply(StatusCode::OK, &json!({"success": true, "data": []}))
            }
            _ if path == "/authentication" || !bearer => json_reply(
                StatusCode::UNAUTHORIZED,
                &json!({"success": false, "error": "BAD_TOKEN", "detail": "", "data": null}),
            ),
            _ => json_reply(StatusCode::NOT_FOUND, &json!({})),
        }
    })
    .await
}

// ── the scenarios ────────────────────────────────────────────────────────────

/// A scenario: the UI to serve, and what the specs need to know of it.
struct Scenario {
    ui: UiService,
    json: Value,
}

/// The settings record an environment with the stubs' token and key seeds: TorBox's token `tb`
/// and the TMDB key `k`, every other value at its default.
fn seeded() -> Settings {
    let mut s = Settings::default();
    s.debrid.provider = Some("torbox".into());
    s.debrid.token = Some("tb".into());
    s.tmdb.api_key = Some("k".into());
    s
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
        score: 0,
        unverified: false,
    }
}

/// The hash of the one copy of `title` the household holds.
fn hash_of(title: &(MediaType, u64)) -> String {
    let show = if title.0 == MediaType::Show {
        1u64 << 32
    } else {
        0
    };
    format!("{:040x}", show + title.1)
}

/// One copy of a title, and whether the debrid service lists it.
struct Copy {
    status: OwnedStatus,
    provides: Vec<(u32, u32)>,
    files: Vec<crate::rd_client::TorrentFile>,
    listed: bool,
    provenance: Vec<ProvenanceEntry>,
}

impl Copy {
    /// A checked copy the debrid service lists, which a user added there.
    fn held() -> Self {
        Copy {
            status: OwnedStatus::Verified,
            provides: Vec::new(),
            files: Vec::new(),
            listed: true,
            provenance: Vec::new(),
        }
    }
}

/// Put `copy` of `title`, known as `name`, in the library.
async fn hold(store: &Store, title: (MediaType, u64), name: &str, copy: Copy, now: u64) {
    let hash = hash_of(&title);
    let meta = MediaMetadata {
        title: name.into(),
        year: None,
        media_type: title.0.clone(),
        external_id: Some(format!("tmdb:{}", title.1)),
    };
    let rec = OwnedRecord {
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
        provenance: Provenance {
            entries: copy.provenance,
        },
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
            filename: format!("{}.1080p.BluRay.x264", name.replace(' ', ".")),
            status: "downloaded".into(),
            files: copy.files,
            ..Default::default()
        };
        store
            .put_matches(vec![(format!("id-{hash}"), info, meta)])
            .await
            .unwrap();
    }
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

/// The household: setup is finished, and three users, the admin Alex and the members Jo and
/// James, whose names start with the same letter (finding 4 of the audit), share a library that
/// holds every state a card or a title's page can be in. TMDB, its image host and the release
/// search are stubs: a search for "harbour" finds several titles, one for "zzzz" none, and one for
/// "fail" fails; every poster is a plain coloured rectangle, and `missing.jpg` answers 404.
async fn household() -> Scenario {
    let now = crate::now_unix_secs();
    let f = before_setup_on(Store::in_memory(), None).await;
    crate::tasks::test_support::finish_setup(&f.store).await;
    crate::settings::save(&f.store, &seeded()).await.unwrap();
    let store = f.store.clone();
    let mut app = f.app.clone();
    let (tmdb, images) = (tmdb_stub().await, image_host().await);
    app.tmdb_client = Arc::new(
        TmdbClient::with_base_url("k".into(), tmdb)
            .unwrap()
            .with_image_base(images),
    );
    // What the release search offers for any title: one 1080p release.
    let scraper = Arc::new(MockScraper {
        candidates: vec![RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Some.Title.2021.1080p.WEB-DL.x264\nRD+".into(),
            info_hash: "c".repeat(40),
            file_idx: Some(0),
            file_name: Some("Some.Title.2021.1080p.WEB-DL.x264.mkv".into()),
        }],
        ..Default::default()
    });
    app.engine = Arc::new(AcquisitionEngine::new(
        app.provider.clone(),
        scraper.clone(),
        Arc::new(TmdbTitleValidator {
            tmdb: app.tmdb_client.clone(),
        }),
        Arc::new(HttpProber {
            http: reqwest::Client::new(),
        }),
        store.clone(),
        app.config.clone(),
    ));
    app.scraper = scraper;

    let alex = person(&store, "Alex", Role::Admin).await;
    let jo = person(&store, "Jo", Role::User).await;
    let james = person(&store, "James", Role::User).await;
    let ago = |days: u64| now.saturating_sub(days * DAY);
    let movie = |id| (MediaType::Movie, id);
    let show = |id| (MediaType::Show, id);
    let put = |title: (MediaType, u64), rec: TitleRecord| {
        let store = store.clone();
        async move { store.put_title(title.0, title.1, rec).await.unwrap() }
    };
    let mut titles = serde_json::Map::new();

    // A film the library holds that all three list.
    let listed = movie(101);
    put(
        listed.clone(),
        record(
            "The Quiet Harbour",
            "2019",
            Some("/quiet-harbour.png"),
            Some(imdb_of(101)),
            now,
        ),
    )
    .await;
    hold(
        &store,
        listed.clone(),
        "The Quiet Harbour",
        Copy::held(),
        now,
    )
    .await;
    list(&store, &alex, &listed, EntryOrigin::Ui, false, ago(10)).await;
    list(&store, &jo, &listed, EntryOrigin::Trakt, false, ago(12)).await;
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
    put(
        leaving.clone(),
        record(
            "Northern Lights",
            "2016",
            Some("/northern-lights.png"),
            Some(imdb_of(102)),
            now,
        ),
    )
    .await;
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

    // One Jo listed that the library does not hold yet, so it is fetched at the next run.
    let fetching = movie(103);
    put(
        fetching.clone(),
        record(
            "Paper Kites",
            "2021",
            Some("/paper-kites.png"),
            Some(imdb_of(103)),
            now,
        ),
    )
    .await;
    list(&store, &jo, &fetching, EntryOrigin::Ui, false, ago(2)).await;
    titles.insert("fetching".into(), title_json(&fetching, "Paper Kites"));

    // One a search has not found yet.
    let not_found = movie(104);
    put(
        not_found.clone(),
        record(
            "Lost Signal",
            "2003",
            Some("/lost-signal.png"),
            Some(imdb_of(104)),
            now,
        ),
    )
    .await;
    list(&store, &alex, &not_found, EntryOrigin::Ui, false, ago(6)).await;
    store
        .record_fetch_miss(movie_slot(104), ago(1))
        .await
        .unwrap();
    titles.insert("not_found".into(), title_json(&not_found, "Lost Signal"));

    // One Alex keeps forever.
    let kept = movie(105);
    put(
        kept.clone(),
        record(
            "Evergreen",
            "2012",
            Some("/evergreen.png"),
            Some(imdb_of(105)),
            now,
        ),
    )
    .await;
    hold(&store, kept.clone(), "Evergreen", Copy::held(), now).await;
    list(&store, &alex, &kept, EntryOrigin::Ui, true, ago(40)).await;
    titles.insert("kept".into(), title_json(&kept, "Evergreen"));

    // A copy that holds several films, on no list.
    let collection = movie(106);
    put(
        collection.clone(),
        record(
            "The Lighthouse Trilogy",
            "2001",
            Some("/lighthouse-trilogy.png"),
            Some(imdb_of(106)),
            now,
        ),
    )
    .await;
    let feature = |id, part: &str| crate::rd_client::TorrentFile {
        id,
        path: format!("/Lighthouse.{part}.2001.1080p.BluRay.x264.mkv"),
        bytes: 1_500_000_000,
        selected: 1,
    };
    hold(
        &store,
        collection.clone(),
        "The Lighthouse Trilogy",
        Copy {
            files: vec![feature(1, "One"), feature(2, "Two"), feature(3, "Three")],
            ..Copy::held()
        },
        now,
    )
    .await;
    titles.insert(
        "collection".into(),
        title_json(&collection, "The Lighthouse Trilogy"),
    );

    // An item DMM could not identify.
    let unmatched_hash = "e".repeat(40);
    store
        .put_matches(vec![(
            "id-unmatched".into(),
            crate::rd_client::TorrentInfo {
                id: "id-unmatched".into(),
                hash: unmatched_hash,
                filename: "Holiday.Video.2019.mkv".into(),
                status: "downloaded".into(),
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
    put(
        long_name.clone(),
        record(
            long,
            "2017",
            Some("/long-chronicle.png"),
            Some(imdb_of(107)),
            now,
        ),
    )
    .await;
    hold(&store, long_name.clone(), long, Copy::held(), now).await;
    list(&store, &james, &long_name, EntryOrigin::Ui, false, ago(4)).await;
    titles.insert("long_name".into(), title_json(&long_name, long));
    let no_poster = movie(108);
    put(
        no_poster.clone(),
        record("Small Hours", "2020", None, Some(imdb_of(108)), now),
    )
    .await;
    hold(&store, no_poster.clone(), "Small Hours", Copy::held(), now).await;
    list(&store, &jo, &no_poster, EntryOrigin::Ui, false, ago(8)).await;
    titles.insert("no_poster".into(), title_json(&no_poster, "Small Hours"));
    let broken_poster = movie(109);
    put(
        broken_poster.clone(),
        record(
            "Static",
            "2018",
            Some("/missing.jpg"),
            Some(imdb_of(109)),
            now,
        ),
    )
    .await;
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

    // A show that has ended, which Alex has watched to the end: a row of the Finished titles page.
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
    list(&store, &alex, &ended, EntryOrigin::Setup, false, ago(30)).await;
    watched(&store, &alex, &ended, &all_ten, ago(5)).await;
    titles.insert("ended".into(), title_json(&ended, "Harbour Lights"));

    // A show under way: 12 of its 16 episodes have aired, Alex has watched 6, and the next airs in
    // a week.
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
    list(&store, &jo, &under_way, EntryOrigin::Ui, false, ago(15)).await;
    watched(&store, &alex, &under_way, &episodes(&[(1, 6)]), ago(1)).await;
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

    // A show whose one copy is still downloading at the debrid service.
    let downloading = show(204);
    put(
        downloading.clone(),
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
        downloading.clone(),
        "Deep Field",
        Copy {
            status: OwnedStatus::Pending,
            provides: vec![(1, 1)],
            listed: false,
            provenance: vec![ProvenanceEntry::Watchlist {
                user: alex.id.clone(),
            }],
            ..Copy::held()
        },
        now,
    )
    .await;
    list(&store, &alex, &downloading, EntryOrigin::Ui, false, ago(1)).await;
    app.engine
        .note_download_progress(&hash_of(&downloading), 42.5);
    titles.insert("downloading".into(), title_json(&downloading, "Deep Field"));

    // A film the library neither holds nor lists, which only TMDB knows.
    titles.insert(
        "search_only".into(),
        title_json(&movie(301), "Harbour Master"),
    );

    let json = json!({
        "users": {
            "admin": {"name": alex.name, "password": "password1", "session": session(&store, &alex).await},
            "member": {"name": jo.name, "password": "password1", "session": session(&store, &jo).await},
            "other": {"name": james.name, "password": "password1"},
        },
        "titles": titles,
        "unmatched": "Holiday Video 2019",
        "searches": {"several": SEARCH_SEVERAL, "none": SEARCH_NONE, "failing": SEARCH_FAILING},
        "broken_poster": "/ui/posters/w342/missing.jpg",
    });
    Scenario {
        ui: UiService::new(app),
        json,
    }
}

/// A database in which setup has not started, so that every setup screen can be walked: the
/// settings record an environment with the stubs' token and key seeds, the first read of the
/// library done, three films in the library, and a stored Trakt name, `sam`, whose lists hold two
/// of them, one watched. Walked with its suggestions, the finished titles screen offers that one.
async fn setup() -> Scenario {
    let f = before_setup_on(Store::in_memory(), None).await;
    crate::settings::save(&f.store, &seeded()).await.unwrap();
    let stub = connection_stub().await;
    f.app.connections.send_to(Some(&stub), Some(&stub));
    let now = crate::now_unix_secs();
    for (id, name, year) in [
        (1, "Northern Lights", "2016"),
        (2, "Paper Kites", "2021"),
        (3, "Evergreen", "2012"),
    ] {
        crate::setup::test_support::own(&f.store, MediaType::Movie, id).await;
        f.store
            .put_title(
                MediaType::Movie,
                id,
                record(name, year, None, Some(imdb_of(id)), now),
            )
            .await
            .unwrap();
    }
    f.store
        .put_trakt_tokens(
            "sam-trakt".into(),
            crate::setup::test_support::tokens("sam"),
        )
        .await
        .unwrap();
    for (id, watched) in [(1, true), (2, false)] {
        f.store
            .put_wanted(WantedRecord {
                user: "sam-trakt".into(),
                tmdb_id: id,
                media_type: MediaType::Movie,
                sources: WantedSources {
                    watchlist: true,
                    in_progress: false,
                },
                watched_state: WatchedState::Movie { watched },
                show_status: None,
                imdb_id: Some(imdb_of(id)),
            })
            .await
            .unwrap();
    }
    Scenario {
        ui: f.ui,
        json: json!({"trakt": "sam", "finished": "Northern Lights"}),
    }
}

// ── the control endpoint and the run ────────────────────────────────────────

/// Start the scenario `name` names on a port of its own, and answer its address and what the
/// specs need to know of it. Any path outside `/ui` answers 404 there, as no page links one.
async fn start(name: &str) -> Option<Value> {
    let scenario = match name {
        "household" => household().await,
        "setup" => setup().await,
        _ => return None,
    };
    let ui = scenario.ui;
    let base = serve(move |req: Request<Incoming>| {
        let ui = ui.clone();
        async move {
            if is_ui_path(req.uri().path()) {
                ui.handle(req).await
            } else {
                let mut resp = Response::new(dav_server::body::Body::from("Not found".to_string()));
                *resp.status_mut() = StatusCode::NOT_FOUND;
                resp
            }
        }
    })
    .await;
    let mut json = scenario.json;
    json["base"] = Value::String(base);
    Some(json)
}

/// The control endpoint the specs ask for a fresh scenario: `POST /scenario/{name}`.
async fn control() -> String {
    serve(|req: Request<Incoming>| async move {
        let name = req
            .uri()
            .path()
            .strip_prefix("/scenario/")
            .unwrap_or_default()
            .to_string();
        if req.method() != Method::POST {
            return reply(StatusCode::METHOD_NOT_ALLOWED, "text/plain", "POST only");
        }
        match start(&name).await {
            Some(json) => json_reply(StatusCode::OK, &json),
            None => reply(StatusCode::NOT_FOUND, "text/plain", "No such scenario"),
        }
    })
    .await
}

/// Fail with one sentence unless the Docker daemon answers.
fn docker_answers() {
    let answered = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|out| out.status.success());
    assert!(
        answered,
        "The browser suite runs in Docker, and the Docker daemon did not answer `docker version`."
    );
}

/// What `id` prints with `flag`: the invoking user's id (`-u`) or group (`-g`).
fn id(flag: &str) -> String {
    let out = Command::new("id").arg(flag).output().expect("`id` runs");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Run the browser suite: build its image from `ui-tests/`, and run it on the host's network as
/// the invoking user, with the control endpoint's address. What it writes goes to
/// `target/ui-tests/`. `UI_TESTS_ARGS` holds arguments for `playwright test`, such as
/// `--project=firefox lists.spec.js`, to run part of the suite while working.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs Playwright in Docker: cargo test --lib ui::browser -- --ignored --show-output"]
async fn the_pages_work_in_real_browsers() {
    docker_answers();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("target").join("ui-tests");
    // Screenshots of pages a run no longer takes must not linger from an earlier one.
    let _ = std::fs::remove_dir_all(out.join("shots"));
    std::fs::create_dir_all(&out).unwrap();
    let control = control().await;
    let args: Vec<String> = std::env::var("UI_TESTS_ARGS")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let suite = root.join("ui-tests");
    let status = tokio::task::spawn_blocking(move || {
        let built = Command::new("docker")
            .args(["build", "--quiet", "--tag", IMAGE])
            .arg(&suite)
            .status()
            .expect("docker runs");
        assert!(
            built.success(),
            "The suite's image did not build from {}.",
            suite.display()
        );
        Command::new("docker")
            .args(["run", "--rm", "--init", "--ipc=host", "--network", "host"])
            .args(["--user", &format!("{}:{}", id("-u"), id("-g"))])
            .args(["--env", "HOME=/tmp", "--env", "DMM_OUT=/out"])
            .args(["--env", &format!("DMM_CONTROL={control}")])
            .arg("--volume")
            .arg(format!("{}:/out", out.display()))
            .arg(IMAGE)
            .args(["./node_modules/.bin/playwright", "test"])
            .args(&args)
            .status()
            .expect("docker runs")
    })
    .await
    .unwrap();
    assert!(
        status.success(),
        "The browser suite failed; its report is in target/ui-tests/report."
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_support::{body_text, get, signed};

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
            ">Collection<",
            ">Unmatched<",
        ] {
            assert!(library.contains(ribbon), "{ribbon}: {library}");
        }
        assert!(library.contains(r#"<span class="initial" title="Jo">J</span><span class="initial" title="James">J</span>"#)
            || library.contains(r#"<span class="initial" title="James">J</span><span class="initial" title="Jo">J</span>"#),
            "two listers who share a letter: {library}");
        assert!(library.contains("poster noposter"), "{library}");
        assert!(
            library.contains("/ui/posters/w342/missing.jpg"),
            "{library}"
        );

        let watchlist = page_of(&s, "admin", "/ui/watchlist").await;
        assert!(
            watchlist.contains("Left your list in the last 7 days"),
            "{watchlist}"
        );
        assert!(watchlist.contains("10 of 10 watched"), "{watchlist}");
        assert!(watchlist.contains("6 of 12 watched"), "{watchlist}");
        let finished = page_of(&s, "admin", "/ui/finished").await;
        assert!(finished.contains("Harbour Lights"), "{finished}");

        for (title, part) in [
            ("ended", "Show (ended)"),
            ("season_coming", "Show (season 2 coming on"),
            ("downloading", "42% downloaded"),
            (
                "fetching",
                "It is on a list, so DMM looks for it at its next run.",
            ),
            ("kept", "kept forever"),
            (
                "collection",
                "Collection: several films in one, so it stays",
            ),
            ("not_found", "Not found yet. DMM keeps looking."),
            ("leaving", "Leaving on"),
        ] {
            let body = page_of(&s, "admin", &path_of(&s, title)).await;
            assert!(body.contains(part), "{title}: {part}: {body}");
        }
        let fetching = page_of(&s, "admin", &path_of(&s, "fetching")).await;
        assert!(fetching.contains("data-availability"), "{fetching}");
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

    /// The fragment route answers what the scraper stub offers, and a poster comes from the stub
    /// image host while one whose address fails answers 404.
    #[tokio::test]
    async fn the_household_answers_availability_and_posters_from_its_stubs() {
        let s = household().await;
        let fragment = page_of(
            &s,
            "admin",
            &format!("{}/availability", path_of(&s, "fetching")),
        )
        .await;
        assert!(
            fragment.starts_with(r#"<p class="availability">Available now"#),
            "{fragment}"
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

    /// Setup has not started: the first screen is the admin's, the Trakt step is listed, and the
    /// library holds titles for the library step to show.
    #[tokio::test]
    async fn the_setup_scenario_starts_at_the_admin_step() {
        let s = setup().await;
        let resp = s.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), hyper::StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains(r#"<li class="current" aria-current="step">1 Admin</li>"#),
            "{body}"
        );
        assert!(body.contains("Trakt lists"), "{body}");
        assert_eq!(s.json["trakt"], "sam");
    }

    /// A poster is a PNG: the signature, then chunks that each end with their CRC, the last of
    /// them IEND, whose CRC is fixed.
    #[test]
    fn a_poster_is_a_png() {
        let image = png(4, 6, [10, 20, 30]);
        assert!(image.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(image.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
    }
}
