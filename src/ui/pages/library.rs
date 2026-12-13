//! The library page, and the route that serves poster images.
//!
//! Every signed-in user sees every title and who lists it. Posters are fetched from TMDB on
//! demand and kept in memory, because the pages load nothing from other sites.

use super::message;
use crate::tmdb_client::PosterError;
use crate::ui::html::{filter_row, layout, place_notice, title_list, view_switch, Nav};
use crate::ui::http::{harden, page, Form};
use crate::ui::model::{is_poster_file, load_library, Card, CardStatus};
use crate::ui::Ctx;
use bytes::Bytes;
use dav_server::body::Body;
use hyper::header::{self, HeaderValue};
use hyper::{Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use tracing::{debug, warn};

/// The most image bytes the poster cache keeps.
pub(crate) const POSTER_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// The poster sizes the route serves.
const POSTER_SIZES: [&str; 2] = ["w185", "w342"];

/// How long a browser keeps a poster: TMDB's file names change when the image does.
const POSTER_CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

#[derive(Default)]
struct CacheState {
    /// Key to the image and when it was last used.
    images: HashMap<String, (Bytes, u64)>,
    bytes: usize,
    clock: u64,
}

/// Posters already fetched, dropping the least recently used first when over its cap.
pub(crate) struct PosterCache {
    cap_bytes: usize,
    state: Mutex<CacheState>,
}

impl PosterCache {
    pub(crate) fn new(cap_bytes: usize) -> Self {
        Self {
            cap_bytes,
            state: Mutex::new(CacheState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The image under `key`, counted as used now.
    pub(crate) fn get(&self, key: &str) -> Option<Bytes> {
        let mut state = self.state();
        state.clock += 1;
        let now = state.clock;
        let (image, used) = state.images.get_mut(key)?;
        *used = now;
        Some(image.clone())
    }

    /// Keep `image` under `key`, dropping the least recently used images until the cache fits its
    /// cap. An image larger than the whole cap is not kept.
    pub(crate) fn insert(&self, key: &str, image: Bytes) {
        if image.len() > self.cap_bytes {
            return;
        }
        let mut state = self.state();
        state.clock += 1;
        let now = state.clock;
        state.bytes += image.len();
        if let Some((old, _)) = state.images.insert(key.to_string(), (image, now)) {
            state.bytes -= old.len();
        }
        while state.bytes > self.cap_bytes {
            let Some(oldest) = state
                .images
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((dropped, _)) = state.images.remove(&oldest) {
                state.bytes -= dropped.len();
            }
        }
    }

    /// How many images it holds.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state().images.len()
    }
}

pub(crate) fn is_library_path(path: &str) -> bool {
    path == "/ui/library"
}

pub(crate) fn is_poster_path(path: &str) -> bool {
    path.starts_with("/ui/posters/")
}

// ── the posters ──────────────────────────────────────────────────────────────

/// The size and file a poster path names, when both are ones the route serves.
fn poster_target(path: &str) -> Option<(&str, &str)> {
    let (size, file) = path.strip_prefix("/ui/posters/")?.split_once('/')?;
    (POSTER_SIZES.contains(&size) && is_poster_file(file)).then_some((size, file))
}

/// A response with a status and no body.
fn bare(status: StatusCode) -> Response<Body> {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = status;
    harden(resp.headers_mut());
    resp
}

/// Answer `GET /ui/posters/{size}/{file}`: 400 for a size or file the route does not serve, 404
/// when TMDB cannot supply the image, and otherwise the image, fetched once and kept in memory.
pub(crate) async fn poster(ctx: Ctx, path: &str) -> Response<Body> {
    let Some((size, file)) = poster_target(path) else {
        return bare(StatusCode::BAD_REQUEST);
    };
    let key = format!("{size}/{file}");
    let image = match ctx.posters.get(&key) {
        Some(image) => image,
        None => match ctx.app.tmdb_client.poster(size, file).await {
            Ok(image) => {
                ctx.posters.insert(&key, image.clone());
                image
            }
            Err(e) => {
                match e {
                    PosterError::Request(e) => {
                        debug!("A poster could not be fetched: {}", e.without_url())
                    }
                    PosterError::TooLarge => debug!("A poster was too large to keep"),
                }
                return bare(StatusCode::NOT_FOUND);
            }
        },
    };
    let content_type = if file.ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    let mut resp = Response::new(Body::from(image));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(POSTER_CACHE_CONTROL),
    );
    harden(resp.headers_mut());
    resp
}

// ── the page ─────────────────────────────────────────────────────────────────

/// Which titles the page shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Movies,
    Shows,
    Mine,
    Leaving,
}

impl Filter {
    const EVERY: [Filter; 5] = [
        Filter::All,
        Filter::Movies,
        Filter::Shows,
        Filter::Mine,
        Filter::Leaving,
    ];

    /// The filter a `show` value names; any other value, or none, shows everything.
    fn from_value(value: Option<&str>) -> Self {
        match value {
            Some("movies") => Filter::Movies,
            Some("shows") => Filter::Shows,
            Some("mine") => Filter::Mine,
            Some("leaving") => Filter::Leaving,
            _ => Filter::All,
        }
    }

    fn value(self) -> &'static str {
        match self {
            Filter::All => "all",
            Filter::Movies => "movies",
            Filter::Shows => "shows",
            Filter::Mine => "mine",
            Filter::Leaving => "leaving",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Movies => "Films",
            Filter::Shows => "Shows",
            Filter::Mine => "On my list",
            Filter::Leaving => "Leaving",
        }
    }

    /// What the page says when the filter shows nothing: why, and what to do next, with Search a
    /// link where a search is the next step. The page shows every listed title too, so a filter of
    /// films or shows that shows nothing means that the library holds none and no list names one.
    fn empty(self) -> Markup {
        let search = html! { a href="/ui/search" { "Search" } };
        match self {
            Filter::All => html! {
                "The library is empty. " (search) " for a film or show to add it to your list."
            },
            Filter::Movies => html! {
                "The library holds no films. " (search) " for a film to add it to your list."
            },
            Filter::Shows => html! {
                "The library holds no shows. " (search) " for a show to add it to your list."
            },
            Filter::Mine => html! {
                "Nothing is on your list yet. " (search) " for a film or show to add it."
            },
            Filter::Leaving => html! { "Nothing is leaving the library." },
        }
    }

    fn href(self) -> String {
        format!("/ui/library?show={}", self.value())
    }

    fn keeps(self, card: &Card) -> bool {
        use crate::vfs::MediaType;
        match self {
            Filter::All => true,
            Filter::Movies => matches!(card.title_ref, Some((MediaType::Movie, _))),
            Filter::Shows => matches!(card.title_ref, Some((MediaType::Show, _))),
            Filter::Mine => card.on_my_list,
            Filter::Leaving => matches!(card.status, CardStatus::Leaving { .. }),
        }
    }
}

/// Answer `GET /ui/library`.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body> {
    let value = req
        .uri()
        .query()
        .and_then(|q| Form::parse(q.as_bytes()).ok())
        .and_then(|form| form.get("show").map(str::to_string));
    let filter = Filter::from_value(value.as_deref());
    let library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
        Ok(library) => library,
        Err(e) => {
            warn!("The library page could not read the library: {e}");
            return message(
                StatusCode::SERVICE_UNAVAILABLE,
                Some(&ctx.user),
                "Library unavailable",
                html! { "The library could not be read. Try again. " a href="/ui/library" { "Back to the library." } },
            );
        }
    };
    let cards: Vec<Card> = library
        .cards()
        .into_iter()
        .filter(|card| filter.keeps(card))
        .collect();
    let back = if filter == Filter::All {
        "/ui/library".to_string()
    } else {
        filter.href()
    };
    // In the card of the change's title when the filter shows it, else under the heading
    // (finding 42 of the follow-up).
    let (notice, in_card) = place_notice(
        super::watchlist::list_notice(&ctx, req.uri().query(), &library).await,
        &cards,
    );
    page(
        StatusCode::OK,
        layout(
            "Library",
            Some(&ctx.user),
            Nav::Library,
            html! {
                h1 { "Library" }
                @if let Some(notice) = &notice {
                    (notice)
                }
                div.toolbar {
                    (filter_row(Filter::EVERY.into_iter().map(|f| {
                        (f.href(), f.label().to_string(), f == filter)
                    })))
                    // A filter that holds no title draws no list to switch.
                    @if !cards.is_empty() {
                        (view_switch())
                    }
                }
                @if cards.is_empty() {
                    p.dim { (filter.empty()) }
                } @else {
                    (title_list(&cards, &back, in_card.as_ref()))
                }
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::new_token;
    use crate::store::Store;
    use crate::test_loopback::routes::{spawn, Reply};
    use crate::tmdb_client::TmdbClient;
    use crate::ui::html::wording::assert_wording;
    use crate::ui::model::test_support::*;
    // The library's own `person`, a user with no role to choose, over the UI's.
    use crate::ui::model::test_support::person;
    use crate::ui::test_support::*;
    use crate::ui::{UiService, SESSION_COOKIE};
    use crate::users::{SessionRecord, UserRecord};
    use crate::vfs::MediaType;
    use hyper::StatusCode;
    use std::sync::Arc;

    struct Fixture {
        ui: UiService,
        store: Store,
        sam: UserRecord,
        token: String,
    }

    /// A UI after setup with one signed-in user, Sam. With `image_base`, posters come from there.
    async fn fixture(image_base: Option<String>) -> Fixture {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let mut app = f.app.clone();
        if let Some(base) = image_base {
            app.tmdb_client = Arc::new(TmdbClient::offline().await.with_image_base(base));
        }
        let sam = person(&f.store, "Sam").await;
        let token = new_token();
        let rec = SessionRecord {
            user_id: sam.id.clone(),
            expires_at: crate::now_unix_secs() + 3600,
            credentials_version: 0,
        };
        f.store.put_session(token.clone(), rec).await.unwrap();
        Fixture {
            ui: UiService::new(app),
            store: f.store,
            sam,
            token,
        }
    }

    impl Fixture {
        fn signed(&self, path: &str) -> Req {
            with_header(
                get(path),
                "cookie",
                &format!("{SESSION_COOKIE}={}", self.token),
            )
        }

        async fn get(&self, path: &str) -> (StatusCode, String) {
            let resp = self.ui.handle(self.signed(path)).await;
            (resp.status(), body_text(resp).await)
        }
    }

    /// Alpha (Sam's movie), Bravo (Jo's show), Charlie (a movie leaving), Delta (a show on no list
    /// and with no clock yet).
    async fn seed(f: &Fixture) {
        let jo = person(&f.store, "Jo").await;
        for (media_type, id, name, poster) in [
            (MediaType::Movie, 1, "Alpha", Some("/a.jpg")),
            (MediaType::Show, 2, "Bravo", None),
            (MediaType::Movie, 3, "Charlie", None),
            (MediaType::Show, 4, "Delta", None),
        ] {
            hold(&f.store, media_type.clone(), id).await;
            title(&f.store, media_type, id, name, poster).await;
        }
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        list(&f.store, &jo, MediaType::Show, 2, false).await;
        f.store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 3)], 1_000)
            .await
            .unwrap();
    }

    fn shown(body: &str) -> Vec<&'static str> {
        ["Alpha", "Bravo", "Charlie", "Delta"]
            .into_iter()
            .filter(|name| body.contains(name))
            .collect()
    }

    /// Rule 57: a film on no list that a set keeps is not leaving, so the Leaving filter leaves it
    /// out, also while its own removal delay runs, and its card says why it stays.
    #[tokio::test]
    async fn the_leaving_filter_leaves_out_a_film_its_set_keeps() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let f = fixture(None).await;
        seed(&f).await;
        let alpha = film(1, "Alpha", "2010");
        let echo = film(5, "Echo", "2011");
        title(&f.store, MediaType::Movie, 5, "Echo", None).await;
        let files = vec![
            film_file("Alpha.mkv", 8_000_000_000, 1),
            film_file("Echo.mkv", 8_000_000_000, 5),
        ];
        hold_torrent(
            &f.store,
            &hash(50),
            fetched(&alpha, vec![alpha.clone(), echo], files),
        )
        .await;
        f.store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 5)], crate::now_unix_secs())
            .await
            .unwrap();

        let (_, leaving) = f.get("/ui/library?show=leaving").await;
        assert!(leaving.contains("Charlie"), "{leaving}");
        assert!(!leaving.contains("Echo"), "{leaving}");
        let (_, all) = f.get("/ui/library").await;
        let echo = card_of(&all, "Echo");
        assert!(
            echo.contains(r#"<p class="reason">In a set with Alpha, so it stays</p>"#),
            "{echo}"
        );
        assert!(echo.contains(">In a set</span>"), "{echo}");
        assert_wording(&all);
    }

    /// Rules 24 and 57: the films of a set that all leave their lists at once are under the
    /// Leaving filter, since nothing then keeps the set.
    #[tokio::test]
    async fn a_set_whose_films_all_leave_is_under_the_leaving_filter() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let f = fixture(None).await;
        seed(&f).await;
        for (id, name) in [(5, "Echo"), (6, "Foxtrot")] {
            title(&f.store, MediaType::Movie, id, name, None).await;
        }
        let set = added_directly(
            vec![film(5, "Echo", "2011"), film(6, "Foxtrot", "2012")],
            vec![
                film_file("Echo.mkv", 8_000_000_000, 5),
                film_file("Foxtrot.mkv", 8_000_000_000, 6),
            ],
        );
        hold_torrent(&f.store, &hash(51), set).await;
        f.store
            .set_leaving_if_unlisted(
                vec![(MediaType::Movie, 5), (MediaType::Movie, 6)],
                crate::now_unix_secs(),
            )
            .await
            .unwrap();

        let (_, leaving) = f.get("/ui/library?show=leaving").await;
        for name in ["Charlie", "Echo", "Foxtrot"] {
            assert!(leaving.contains(name), "{name}: {leaving}");
        }
        assert!(!leaving.contains("In a set"), "{leaving}");
    }

    /// Rule 7 and ruling 16: a title held only by a record that is only shown is not in the
    /// library, as its own page says: on Sam's list it waits to be fetched, and on no list it has
    /// no card.
    #[tokio::test]
    async fn a_title_held_only_by_a_record_that_is_only_shown_is_not_in_the_library() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let f = fixture(None).await;
        for (id, name) in [(5, "Echo"), (6, "Foxtrot")] {
            title(&f.store, MediaType::Movie, id, name, None).await;
            let shown = crate::torrents::TorrentRecord {
                shown_only: true,
                ..added_directly(
                    vec![film(id, name, "2011")],
                    vec![film_file(&format!("{name}.mkv"), 8_000_000_000, id)],
                )
            };
            hold_torrent(&f.store, &hash(50 + id), shown).await;
        }
        list(&f.store, &f.sam, MediaType::Movie, 5, false).await;

        let (status, all) = f.get("/ui/library").await;
        assert_eq!(status, StatusCode::OK);
        let echo = card_of(&all, "Echo");
        assert!(
            echo.contains(r#"<p class="reason">On your list, waiting to be fetched</p>"#),
            "{echo}"
        );
        assert!(!all.contains("Foxtrot"), "{all}");
        assert_wording(&all);
    }

    #[tokio::test]
    async fn the_library_page_lists_every_title_and_the_filters_narrow_it() {
        let f = fixture(None).await;
        seed(&f).await;
        let (status, all) = f.get("/ui/library").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(shown(&all), ["Alpha", "Bravo", "Charlie", "Delta"]);
        // The filter of films says "Films", and its address keeps its name.
        assert!(
            all.contains(r#"<a class="pill" href="/ui/library?show=movies">Films</a>"#),
            "{all}"
        );
        assert_wording(&all);
        assert!(all.contains("On your list"), "{all}");
        assert!(all.contains("On Jo's list"), "{all}");
        assert!(all.contains("Leaving on "), "{all}");
        assert!(all.contains(r#"class="titles grid""#), "{all}");
        for (query, expected) in [
            ("show=movies", vec!["Alpha", "Charlie"]),
            ("show=shows", vec!["Bravo", "Delta"]),
            ("show=mine", vec!["Alpha"]),
            ("show=leaving", vec!["Charlie"]),
            ("show=all", vec!["Alpha", "Bravo", "Charlie", "Delta"]),
            ("show=nonsense", vec!["Alpha", "Bravo", "Charlie", "Delta"]),
            ("", vec!["Alpha", "Bravo", "Charlie", "Delta"]),
        ] {
            let (status, body) = f.get(&format!("/ui/library?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(shown(&body), expected, "{query}");
            assert_wording(&body);
        }
        // The active filter is marked, and only it.
        let (_, mine) = f.get("/ui/library?show=mine").await;
        assert!(
            mine.contains(
                r#"<a class="pill on" href="/ui/library?show=mine" aria-current="true">"#
            ),
            "{mine}"
        );
        assert_eq!(mine.matches("aria-current=\"true\"").count(), 1);
        let (_, unknown) = f.get("/ui/library?show=nonsense").await;
        assert!(unknown.contains(r#"<a class="pill on" href="/ui/library?show=all""#));
        // The list's own links return to the filtered page.
        assert!(
            mine.contains(r#"data-back="/ui/library?show=mine""#),
            "{mine}"
        );
    }

    /// Finding 42 of the follow-up: the library draws the notice of a change in the card of its
    /// title when it shows that card, under the card's buttons, and under its heading when its
    /// filter leaves the card out, never both. Whether it is drawn at all is decided as before.
    #[tokio::test]
    async fn the_library_draws_a_notice_in_its_titles_card_or_under_its_heading() {
        let f = fixture(None).await;
        seed(&f).await;
        let heading = r#"<h1>Library</h1><p class="notice"#;
        // In the card the notice carries the card's id, which the browser lands on (round 2 of
        // task 10); under the heading it carries none.
        let in_card =
            r#"<p class="notice good" id="card-m-1" role="status">Alpha is on your list.</p>"#;
        let notice = r#"<p class="notice good" role="status">Alpha is on your list.</p>"#;
        for path in [
            "/ui/library?did=added&title=m.1",
            "/ui/library?show=mine&did=added&title=m.1",
        ] {
            let (status, body) = f.get(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(
                body.matches(r#"role="status""#).count(),
                1,
                "{path}: {body}"
            );
            assert!(!body.contains(heading), "{path}: {body}");
            let alpha = card_of(&body, r#"id="card-m-1""#);
            assert!(
                alpha.ends_with(&format!(
                    r#"<button type="submit">Remove</button></form></div>{in_card}</div>"#
                )),
                "{path}: {alpha}"
            );
            assert_wording(&body);
        }
        // The Leaving filter shows no card of Alpha, so the notice stands under the heading.
        let (_, body) = f.get("/ui/library?show=leaving&did=added&title=m.1").await;
        assert_eq!(body.matches(r#"role="status""#).count(), 1, "{body}");
        assert!(!body.contains(r#"id="card-m-1""#), "{body}");
        assert!(
            body.contains(&format!("<h1>Library</h1>{notice}")),
            "{body}"
        );
        // A notice the lists do not agree with is drawn nowhere: Bravo is not on Sam's list.
        let (_, body) = f.get("/ui/library?did=added&title=s.2").await;
        assert!(!body.contains(r#"role="status""#), "{body}");
    }

    /// A card shows the viewer's progress, first under the title's name, on a title they list, and
    /// on no other, so never another person's progress; a running show's card also says what is
    /// coming (finding 17).
    #[tokio::test]
    async fn a_card_shows_the_viewers_progress_on_a_title_they_list_and_on_no_other() {
        let f = fixture(None).await;
        seed(&f).await;
        let jo = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Jo")
            .unwrap();
        // Sam watched Alpha, which Sam lists; Jo and Sam each watched episodes of Bravo, which only
        // Jo lists.
        played(&f.store, &f.sam, MediaType::Movie, 1, &[(0, 0)], 1_000).await;
        played(&f.store, &jo, MediaType::Show, 2, &[(1, 1)], 1_000).await;
        played(
            &f.store,
            &f.sam,
            MediaType::Show,
            2,
            &[(1, 1), (1, 2)],
            1_000,
        )
        .await;
        // A running show Sam lists and is up to date with, whose next season has a day.
        let now = crate::now_unix_secs();
        let starts = crate::titles::utc_date(now + 45 * 86_400);
        let day = chrono::NaiveDate::parse_from_str(&starts, "%Y-%m-%d")
            .unwrap()
            .format("%-d %b %Y")
            .to_string();
        let echo = crate::titles::TitleRecord {
            title: "Echo".into(),
            status: Some(crate::tmdb_client::ShowStatus::Returning),
            episode_count: Some(8),
            aired_episode_count: Some(8),
            last_season: Some(crate::tmdb_client::LastSeason {
                season: 1,
                more_to_air: false,
                next_season_listed: true,
            }),
            next_episode: Some(crate::tmdb_client::NextEpisode {
                season: 2,
                episode: 1,
                air_date: starts,
            }),
            fetched_at: now,
            ..Default::default()
        };
        f.store.put_title(MediaType::Show, 5, echo).await.unwrap();
        hold(&f.store, MediaType::Show, 5).await;
        list(&f.store, &f.sam, MediaType::Show, 5, false).await;
        let eight: Vec<(u32, u32)> = (1..=8).map(|e| (1, e)).collect();
        played(&f.store, &f.sam, MediaType::Show, 5, &eight, 1_000).await;

        let (_, body) = f.get("/ui/library").await;

        assert!(
            card_of(&body, "Alpha").contains(
                r#"</h3><p class="progress">Watched</p><p class="reason">On your list</p>"#
            ),
            "{body}"
        );
        assert!(
            card_of(&body, "Echo").contains(&format!(
                r#"</h3><p class="progress">8 of 8 watched</p><p class="coming">Season 2 coming on {day}</p>"#
            )),
            "{body}"
        );
        for name in ["Bravo", "Charlie", "Delta"] {
            let card = card_of(&body, name);
            assert!(!card.contains(r#"class="progress""#), "{name}: {card}");
            assert!(!card.contains(r#"class="coming""#), "{name}: {card}");
        }
        assert_wording(&body);

        // Jo sees Jo's own progress on Bravo, and none on Alpha, which Jo does not list.
        let jo_token = session(&f.store, &jo).await;
        let resp = f.ui.handle(signed(get("/ui/library"), &jo_token)).await;
        let body = body_text(resp).await;
        assert!(
            card_of(&body, "Bravo").contains(r#"</h3><p class="progress">1 watched</p>"#),
            "{body}"
        );
        assert!(!card_of(&body, "Alpha").contains(r#"class="progress""#));
    }

    #[tokio::test]
    async fn a_card_loads_its_poster_lazily_with_a_size_and_has_a_block_when_it_has_none() {
        let f = fixture(None).await;
        seed(&f).await;
        let (_, body) = f.get("/ui/library").await;
        let img = body.find("<img").expect("a poster image");
        let tag = &body[img..img + body[img..].find('>').unwrap()];
        for part in [
            r#"src="/ui/posters/w342/a.jpg""#,
            r#"alt="Alpha""#,
            r#"loading="lazy""#,
            "width=",
            "height=",
        ] {
            assert!(tag.contains(part), "{part} in {tag}");
        }
        assert_eq!(body.matches("<img").count(), 1, "only Alpha has a poster");
        // A card with no poster is a block carrying its title.
        assert!(body.contains(r#"class="poster noposter""#), "{body}");
        // The page works under its content security policy: no inline script or style.
        for forbidden in [" style=", "onclick", "onerror", "onload", "<script>"] {
            assert!(!body.contains(forbidden), "{forbidden}");
        }
        // And it never uses the words the pages avoid.
        let lower = body.to_lowercase();
        for word in ["torrent", "debrid", "cached", "account"] {
            assert!(!lower.contains(word), "{word}");
        }
    }

    /// What an empty library, or a filter that shows nothing, says: why, in a sentence of its own,
    /// and what to do next, with Search a link where a search is the next step.
    fn empty_sentence(query: &str) -> &'static str {
        match query {
            "" | "show=all" => {
                r#"The library is empty. <a href="/ui/search">Search</a> for a film or show to add it to your list."#
            }
            "show=movies" => {
                r#"The library holds no films. <a href="/ui/search">Search</a> for a film to add it to your list."#
            }
            "show=shows" => {
                r#"The library holds no shows. <a href="/ui/search">Search</a> for a show to add it to your list."#
            }
            "show=mine" => {
                r#"Nothing is on your list yet. <a href="/ui/search">Search</a> for a film or show to add it."#
            }
            "show=leaving" => "Nothing is leaving the library.",
            _ => unreachable!("{query}"),
        }
    }

    #[tokio::test]
    async fn an_empty_library_and_each_empty_filter_say_why_and_what_to_do_next() {
        let f = fixture(None).await;
        for query in [
            "",
            "show=all",
            "show=movies",
            "show=shows",
            "show=mine",
            "show=leaving",
        ] {
            let (status, body) = f.get(&format!("/ui/library?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert!(
                body.contains(&format!(r#"<p class="dim">{}</p>"#, empty_sentence(query))),
                "{query}: {body}"
            );
            assert!(!body.contains("titles grid"), "{query}: {body}");
            assert_wording(&body);
        }
        // A library that holds only a show Jo lists, with nothing leaving: the other filters say
        // why they are empty, and the shows filter shows the show.
        let jo = person(&f.store, "Jo").await;
        hold(&f.store, MediaType::Show, 2).await;
        title(&f.store, MediaType::Show, 2, "Bravo", None).await;
        list(&f.store, &jo, MediaType::Show, 2, false).await;
        for query in ["show=movies", "show=mine", "show=leaving"] {
            let (_, body) = f.get(&format!("/ui/library?{query}")).await;
            assert!(body.contains(empty_sentence(query)), "{query}: {body}");
            assert!(!body.contains("Bravo"), "{query}: {body}");
        }
        let (_, shows) = f.get("/ui/library?show=shows").await;
        assert!(shows.contains("Bravo"), "{shows}");
        assert!(!shows.contains(r#"<p class="dim">"#), "{shows}");
    }

    /// A filter that holds no title draws no list, so "Grid" and "Rows", which would switch
    /// nothing, are not drawn, as on My watchlist; a filter that holds a title draws them.
    #[tokio::test]
    async fn a_filter_that_holds_no_title_draws_no_view_switch() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo").await;
        hold(&f.store, MediaType::Show, 2).await;
        title(&f.store, MediaType::Show, 2, "Bravo", None).await;
        list(&f.store, &jo, MediaType::Show, 2, false).await;
        let (_, leaving) = f.get("/ui/library?show=leaving").await;
        assert!(
            leaving.contains(empty_sentence("show=leaving")),
            "{leaving}"
        );
        assert!(!leaving.contains(r#"class="view-switch""#), "{leaving}");
        let (_, shows) = f.get("/ui/library?show=shows").await;
        assert!(shows.contains(r#"class="view-switch""#), "{shows}");
    }

    #[tokio::test]
    async fn a_title_named_like_markup_is_escaped() {
        let f = fixture(None).await;
        let name = "<script>alert(1)</script>";
        hold(&f.store, MediaType::Movie, 1).await;
        title(&f.store, MediaType::Movie, 1, name, None).await;
        // The name of a title the library holds with no record of the title, as its copy was
        // identified, is escaped as well.
        let mut held = record(MediaType::Movie, 9, crate::store::OwnedStatus::Verified);
        held.request.metadata.title = "<img src=x onerror=alert(2)>".into();
        f.store.put_owned(hash(9), held).await.unwrap();
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let (_, body) = f.get("/ui/library").await;
        assert!(!body.contains(name), "{body}");
        assert!(
            body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{body}"
        );
        assert!(!body.contains("<img src=x"), "{body}");
        assert!(
            body.contains("&lt;img src=x onerror=alert(2)&gt;"),
            "{body}"
        );
    }

    /// An unmatched item is named from its torrent's own name (`identification::fallback_metadata`),
    /// and that name is escaped too.
    #[tokio::test]
    async fn an_unmatched_items_own_name_is_escaped() {
        let f = fixture(None).await;
        let listing = info(&hash(9), "Home <i>Video</i> Tape.mkv");
        let shown = crate::identification::fallback_metadata(&listing).title;
        assert!(
            shown.contains("<i>"),
            "the fallback keeps the markup: {shown}"
        );
        let unmatched = crate::vfs::MediaMetadata {
            title: shown.clone(),
            year: None,
            media_type: MediaType::Movie,
            external_id: None,
        };
        f.store
            .put_matches(vec![("id-u".into(), listing, unmatched)])
            .await
            .unwrap();
        let (_, body) = f.get("/ui/library").await;
        assert!(!body.contains(&shown), "{body}");
        assert!(
            body.contains(&shown.replace('<', "&lt;").replace('>', "&gt;")),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_failed_read_of_the_lists_gives_503_and_no_card() {
        let f = fixture(None).await;
        seed(&f).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = f.get("/ui/library").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains("The library could not be read. Try again."),
            "{body}"
        );
        assert!(body.contains(r#"href="/ui/library""#), "{body}");
        assert!(shown(&body).is_empty(), "{body}");
        assert_wording(&body);
    }

    #[tokio::test]
    async fn the_poster_route_refuses_other_sizes_and_paths() {
        let server = spawn(Vec::new()).await;
        let f = fixture(Some(server.base_url.clone())).await;
        for path in [
            "/ui/posters/original/a.jpg",
            "/ui/posters/w342/..%2Fx",
            "/ui/posters/w342/a.gif",
            "/ui/posters/w342/a.jpg.png",
            "/ui/posters/w342/a/b.jpg",
            "/ui/posters/w342/.jpg",
            "/ui/posters/w342/a%20b.jpg",
            "/ui/posters/w342",
            "/ui/posters/",
        ] {
            let resp = f.ui.handle(f.signed(path)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
        }
        assert!(server.requests().is_empty(), "nothing was fetched");
    }

    #[tokio::test]
    async fn a_poster_is_fetched_once_then_served_from_memory_with_a_long_cache_header() {
        let server = spawn(vec![
            ("/w342/a.jpg", Reply::json("JPEG-BYTES")),
            ("/w185/b.png", Reply::json("PNG-BYTES")),
        ])
        .await;
        let f = fixture(Some(server.base_url.clone())).await;
        for _ in 0..2 {
            let resp = f.ui.handle(f.signed("/ui/posters/w342/a.jpg")).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let headers = resp.headers().clone();
            assert_eq!(headers["content-type"], "image/jpeg");
            assert_eq!(
                headers["cache-control"],
                "private, max-age=31536000, immutable"
            );
            assert_eq!(body_text(resp).await, "JPEG-BYTES");
        }
        assert_eq!(server.hits("/w342/a.jpg"), 1);
        // The size is part of the key, and a PNG answers as one.
        let resp = f.ui.handle(f.signed("/ui/posters/w185/b.png")).await;
        assert_eq!(resp.headers()["content-type"], "image/png");
        assert_eq!(body_text(resp).await, "PNG-BYTES");
        assert_eq!(server.hits("/w185/b.png"), 1);
    }

    #[tokio::test]
    async fn a_poster_tmdb_cannot_supply_answers_404_and_is_asked_for_again() {
        let server = spawn(Vec::new()).await;
        let f = fixture(Some(server.base_url.clone())).await;
        for _ in 0..2 {
            let resp = f.ui.handle(f.signed("/ui/posters/w342/missing.jpg")).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            assert!(resp.headers()["cache-control"] != "private, max-age=31536000, immutable");
            let body = body_text(resp).await;
            assert!(!body.contains("127.0.0.1"), "no upstream detail: {body}");
        }
        assert_eq!(
            server.hits("/w342/missing.jpg"),
            2,
            "a failure is not cached"
        );
    }

    #[tokio::test]
    async fn a_poster_over_the_size_limit_answers_404_and_is_not_cached() {
        let big = "x".repeat(crate::tmdb_client::MAX_POSTER_BYTES + 1);
        let server = spawn(vec![("/w342/big.jpg", Reply::json(&big))]).await;
        let f = fixture(Some(server.base_url.clone())).await;
        for _ in 0..2 {
            let resp = f.ui.handle(f.signed("/ui/posters/w342/big.jpg")).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(server.hits("/w342/big.jpg"), 2);
    }

    #[tokio::test]
    async fn the_poster_route_with_no_session_answers_as_other_pages_do() {
        let server = spawn(vec![("/w342/a.jpg", Reply::json("JPEG"))]).await;
        let f = fixture(Some(server.base_url.clone())).await;
        let resp = f.ui.handle(get("/ui/posters/w342/a.jpg")).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            location(&resp),
            "/ui/signin?next=%2Fui%2Fposters%2Fw342%2Fa.jpg"
        );
        assert!(server.requests().is_empty());
    }

    #[test]
    fn the_cache_drops_the_least_recently_used_image_when_it_passes_its_cap() {
        let cache = PosterCache::new(10);
        cache.insert("a", Bytes::from_static(b"1234"));
        cache.insert("b", Bytes::from_static(b"1234"));
        // Reading `a` makes `b` the least recently used.
        assert!(cache.get("a").is_some());
        cache.insert("c", Bytes::from_static(b"1234"));
        assert!(cache.get("b").is_none(), "b was dropped");
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
        assert_eq!(cache.len(), 2);
        // An image larger than the whole cache is not kept, and drops nothing.
        cache.insert("huge", Bytes::from(vec![0u8; 11]));
        assert!(cache.get("huge").is_none());
        assert_eq!(cache.len(), 2);
        // Dropping enough for a larger newcomer may take more than one.
        cache.insert("d", Bytes::from(vec![0u8; 9]));
        assert!(cache.get("d").is_some());
        assert_eq!(cache.len(), 1);
    }
}
