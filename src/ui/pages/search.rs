//! The search page: a form, and TMDB's results for movies and shows through the shared title list.
//!
//! The page changes no list. Each card's add button posts to the list route and comes back here,
//! where the page says what the change did.
//! A result with no stored title record gets one written from the result, with `fetched_at` 0, so
//! its page and poster work and the first use of the title fetches it afresh. A record that exists
//! is never written over.

use super::message;
use crate::store::Store;
use crate::titles::TitleRecord;
use crate::tmdb_client::{SearchOutcome, TmdbSearchResult};
use crate::ui::html::{layout, place_notice, title_list, view_switch, Nav, Notice};
use crate::ui::http::{page, Form};
use crate::ui::model::{load_library, poster_file, reason_text, Card, CardStatus, Library};
use crate::ui::Ctx;
use crate::vfs::MediaType;
use dav_server::body::Body;
use hyper::{Request, Response, StatusCode};
use maud::{html, Markup};
use tracing::warn;

/// The most characters of a query that are used.
const MAX_QUERY_CHARS: usize = 100;

/// The most results shown.
const MAX_RESULTS: usize = 20;

/// What the page says when either search failed: TMDB answered with an error or not at all.
const UNAVAILABLE: &str = "Search got no answer from TMDB. Try again in a minute.";

/// What the page says when both searches answered with nothing.
const NO_MATCH: &str = "Nothing matches that. Try the title in its original language.";

pub(crate) fn is_search_path(path: &str) -> bool {
    path == "/ui/search"
}

/// The query a request carries: trimmed, and cut to [`MAX_QUERY_CHARS`] characters.
fn query_of(raw: Option<&str>) -> String {
    let query: String = raw
        .unwrap_or_default()
        .trim()
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect();
    query.trim_end().to_string()
}

/// The year in a TMDB date such as `2011-05-01`.
fn year_of(date: Option<&str>) -> Option<String> {
    let year = date?.get(..4)?;
    year.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| year.to_string())
}

/// A result and the type it was searched as, most popular first once merged.
struct Hit {
    key: (MediaType, u64),
    result: TmdbSearchResult,
}

fn merged(movies: Vec<TmdbSearchResult>, shows: Vec<TmdbSearchResult>) -> Vec<Hit> {
    let mut hits: Vec<Hit> = movies
        .into_iter()
        .map(|r| (MediaType::Movie, r))
        .chain(shows.into_iter().map(|r| (MediaType::Show, r)))
        .filter(|(_, r)| !r.title.trim().is_empty())
        .map(|(media_type, result)| Hit {
            key: (media_type, result.id),
            result,
        })
        .collect();
    hits.sort_by(|a, b| b.result.popularity.total_cmp(&a.result.popularity));
    hits.truncate(MAX_RESULTS);
    hits
}

/// Write a record for each hit that has none, and say whether any was written. A record that
/// exists is left as it is, checked in the write's own transaction (`Store::put_title_if_absent`),
/// so a stub never replaces a record a refresh wrote meanwhile. A failed write is logged, and the
/// page still shows the result.
async fn store_stubs(store: &Store, hits: &[Hit]) -> bool {
    let mut wrote = false;
    for hit in hits {
        let (media_type, id) = hit.key.clone();
        let r = &hit.result;
        let stub = TitleRecord {
            title: r.title.trim().to_string(),
            year: year_of(r.release_date.as_deref()),
            status: None,
            overview: r.overview.clone().unwrap_or_default(),
            poster_path: r.poster_path.clone(),
            imdb_id: None,
            episode_count: None,
            fetched_at: 0,
            ..Default::default()
        };
        match store.put_title_if_absent(media_type, id, stub).await {
            Ok(written) => wrote |= written,
            Err(e) => warn!("A search result's title record could not be stored: {e}"),
        }
    }
    wrote
}

/// The card for a hit: the library's when it knows the title, with the viewer's progress when they
/// list it, and otherwise one that says the library does not hold it.
fn card_for(hit: &Hit, library: &Library) -> Card {
    if let Some(card) = library.card(hit.key.clone()) {
        return card;
    }
    let status = CardStatus::NotInLibrary;
    Card {
        title_ref: Some(hit.key.clone()),
        title: hit.result.title.trim().to_string(),
        year: year_of(hit.result.release_date.as_deref()),
        poster: poster_file(hit.result.poster_path.as_deref()),
        reason: reason_text(&status, &[], false),
        status,
        lister_names: Vec::new(),
        keeper_names: Vec::new(),
        detail: None,
        on_my_list: false,
        kept_by_me: false,
        notes: Vec::new(),
        progress: None,
        coming: None,
        group_order: None,
    }
}

fn form(query: &str) -> Markup {
    html! {
        // A search asks TMDB, so the button says so while it waits (finding 6).
        form method="get" action="/ui/search" role="search" class="search" data-busy="Searching…" {
            label for="q" { "Search for a film or show" }
            input #q type="search" name="q" value=(query) maxlength="100" autofocus;
            button.primary type="submit" { "Search" }
        }
    }
}

/// The search page, with the notice of a list change made on it, if any, under its heading.
fn search_page(ctx: &Ctx, notice: Option<&Notice>, query: &str, results: Markup) -> Response<Body> {
    page(
        StatusCode::OK,
        layout(
            "Search",
            Some(&ctx.user),
            Nav::Search,
            html! {
                h1 { "Search" }
                @if let Some(notice) = notice {
                    (notice)
                }
                (form(query))
                (results)
            },
        ),
    )
}

fn library_unreadable(ctx: &Ctx, e: &crate::error::AppError) -> Response<Body> {
    warn!("The search page could not read the library: {e}");
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Library unavailable",
        html! { "The library could not be read. Try again. " a href="/ui/library" { "Back to the library." } },
    )
}

/// Answer `GET /ui/search`.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body> {
    let form = req
        .uri()
        .query()
        .and_then(|q| Form::parse(q.as_bytes()).ok());
    let raw = form
        .as_ref()
        .and_then(|form| form.get("q").map(str::to_string));
    let query = query_of(raw.as_deref());
    // With nothing searched for there are no cards, so the library is read only for the notice of
    // a list change the address carries. A read that fails costs the notice, not the page.
    if query.is_empty() {
        let mut notice = None;
        if form.as_ref().is_some_and(|f| f.get("did").is_some()) {
            match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
                Ok(library) => {
                    notice = super::watchlist::list_notice(&ctx, req.uri().query(), &library)
                        .await
                        .map(|n| n.notice);
                }
                Err(e) => warn!("The search page could not read the library for a notice: {e}"),
            }
        }
        return search_page(&ctx, notice.as_ref(), &query, html! {});
    }
    let mut library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
        Ok(library) => library,
        Err(e) => return library_unreadable(&ctx, &e),
    };
    let notice = super::watchlist::list_notice(&ctx, req.uri().query(), &library).await;
    let tmdb = &ctx.app.tmdb_client;
    let (movies, shows) = tokio::join!(
        tmdb.search_movie(&query, None),
        tmdb.search_tv(&query, None)
    );
    let (SearchOutcome::Results(movies), SearchOutcome::Results(shows)) = (movies, shows) else {
        let notice = notice.map(|n| n.notice);
        return search_page(
            &ctx,
            notice.as_ref(),
            &query,
            html! { p.problem { (UNAVAILABLE) } },
        );
    };
    let hits = merged(movies, shows);
    if store_stubs(&ctx.app.store, &hits).await {
        // The library names a title it knows from the records, so read it again.
        library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
            Ok(library) => library,
            Err(e) => return library_unreadable(&ctx, &e),
        };
    }
    if hits.is_empty() {
        let notice = notice.map(|n| n.notice);
        return search_page(
            &ctx,
            notice.as_ref(),
            &query,
            html! { p.dim { (NO_MATCH) } },
        );
    }
    let cards: Vec<Card> = hits.iter().map(|hit| card_for(hit, &library)).collect();
    let encoded: String = form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let back = format!("/ui/search?q={encoded}");
    // In the card of the change's title when the results hold it, else under the heading
    // (finding 42 of the follow-up).
    let (notice, in_card) = place_notice(notice, &cards);
    search_page(
        &ctx,
        notice.as_ref(),
        &query,
        html! {
            div.toolbar { (view_switch()) }
            (title_list(&cards, &back, in_card.as_ref()))
        },
    )
}

#[cfg(test)]
mod tests {
    use crate::auth::new_token;
    use crate::store::Store;
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::tmdb_client::TmdbClient;
    use crate::ui::html::wording::assert_wording;
    use crate::ui::model::test_support::person;
    use crate::ui::model::test_support::{hold, list, title};
    use crate::ui::test_support::*;
    use crate::ui::{UiService, SESSION_COOKIE};
    use crate::users::SessionRecord;
    use crate::vfs::MediaType;
    use hyper::StatusCode;
    use std::sync::Arc;

    struct Fixture {
        ui: UiService,
        store: Store,
        token: String,
        tmdb: Loopback,
    }

    /// A fake TMDB that answers a movie search with `movies` and a show search with `shows`, each
    /// a JSON body; `None` is an answer of 404, which the client reports as unavailable.
    async fn fake_tmdb(movies: Option<&'static str>, shows: Option<&'static str>) -> Loopback {
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            let body = if target.starts_with("/search/movie") {
                movies
            } else if target.starts_with("/search/tv") {
                shows
            } else {
                None
            };
            match body {
                Some(body) => Reply::json(200, body),
                None => Reply::json(404, "{}"),
            }
        })
        .await
    }

    /// A UI after setup with Sam signed in and TMDB at `tmdb`.
    async fn fixture(tmdb: Loopback) -> Fixture {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let mut app = f.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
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
            token,
            tmdb,
        }
    }

    impl Fixture {
        async fn get(&self, path: &str) -> (StatusCode, String) {
            let req = with_header(
                get(path),
                "cookie",
                &format!("{SESSION_COOKIE}={}", self.token),
            );
            let resp = self.ui.handle(req).await;
            (resp.status(), body_text(resp).await)
        }

        /// The request targets TMDB has received.
        fn asked(&self) -> Vec<String> {
            self.tmdb
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.split(' ').nth(1).unwrap_or_default().to_string())
                .collect()
        }
    }

    const MOVIE: &str = r#"{"results":[{"id":10,"title":"Movie Hit","release_date":"2011-05-01","popularity":40.0,"poster_path":"/m.jpg","overview":"A movie."}]}"#;
    const SHOW: &str = r#"{"results":[{"id":20,"name":"Show Hit","first_air_date":"2015-03-02","popularity":90.0,"poster_path":"/s.jpg","overview":"A show."}]}"#;

    #[tokio::test]
    async fn an_empty_query_shows_the_form_and_asks_tmdb_nothing() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        for path in ["/ui/search", "/ui/search?q=", "/ui/search?q=%20%20"] {
            let (status, body) = f.get(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                body.contains(r#"<form method="get" action="/ui/search""#),
                "{body}"
            );
            // The class the stylesheet lays the label, the box and the button out by, and the words
            // the button shows while the search waits on TMDB (finding 6).
            assert!(
                body.contains(r#"role="search" class="search" data-busy="Searching…">"#),
                "{body}"
            );
            assert!(
                body.contains(r#"<label for="q">Search for a film or show</label>"#),
                "{body}"
            );
            assert!(body.contains(r#"name="q""#), "{body}");
            // Search is the page's one filled button (finding 13).
            assert_eq!(filled_buttons(&body), ["Search"], "{body}");
            assert!(!body.contains("titles grid"), "{body}");
            assert!(!body.contains(NO_ANSWER), "{body}");
            assert!(!body.contains(NO_MATCH), "{body}");
            assert_wording(&body);
        }
        assert!(f.asked().is_empty(), "{:?}", f.asked());
    }

    /// With nothing searched for, the page reads nothing of the library, so lists that cannot be
    /// read do not stop the form from showing (finding P-M6 of round 1).
    #[tokio::test]
    async fn an_empty_query_reads_nothing_of_the_library() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = f.get("/ui/search").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<label for="q">Search for a film or show</label>"#),
            "{body}"
        );
        assert!(!body.contains("could not be read"), "{body}");
        assert!(f.asked().is_empty(), "{:?}", f.asked());
    }

    #[tokio::test]
    async fn results_from_both_searches_are_merged_by_popularity() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let (status, body) = f.get("/ui/search?q=hit").await;
        assert_eq!(status, StatusCode::OK);
        let show = body.find("Show Hit").expect("the show");
        let movie = body.find("Movie Hit").expect("the movie");
        assert!(show < movie, "the more popular show comes first: {body}");
        assert!(body.contains("(2015)") && body.contains("(2011)"), "{body}");
        assert!(
            body.contains(r#"value="hit""#),
            "the query is shown back: {body}"
        );
        assert!(body.contains("/ui/posters/w342/s.jpg"), "{body}");
        for link in [r#"href="/ui/title/m/10""#, r#"href="/ui/title/s/20""#] {
            assert!(body.contains(link), "{link} in {body}");
        }
        assert_eq!(f.asked().len(), 2);
    }

    #[tokio::test]
    async fn only_the_twenty_most_popular_results_are_shown() {
        let many: &'static str = Box::leak(
            format!(
                r#"{{"results":[{}]}}"#,
                (1..=30)
                    .map(|n| format!(r#"{{"id":{n},"title":"Film {n:02}","popularity":{n}.0}}"#))
                    .collect::<Vec<_>>()
                    .join(",")
            )
            .into_boxed_str(),
        );
        let f = fixture(fake_tmdb(Some(many), Some(r#"{"results":[]}"#)).await).await;
        let (_, body) = f.get("/ui/search?q=film").await;
        assert_eq!(body.matches("<article").count(), 20, "{body}");
        assert!(
            body.contains("Film 30") && body.contains("Film 11"),
            "{body}"
        );
        assert!(!body.contains("Film 10"), "{body}");
        // A page of results, each card "Not in the library" with its add, in the pages' words.
        assert_wording(&body);
    }

    #[tokio::test]
    async fn a_result_already_on_a_list_says_whose() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let jo = person(&f.store, "Jo").await;
        title(&f.store, MediaType::Show, 20, "Show Hit", None).await;
        hold(&f.store, MediaType::Show, 20).await;
        list(&f.store, &jo, MediaType::Show, 20, false).await;
        let (_, body) = f.get("/ui/search?q=hit").await;
        assert!(body.contains("On Jo's list"), "{body}");
        // A title the library holds is shown as the library shows it, and Sam can add it.
        assert!(body.contains(r#"action="/ui/list/add""#), "{body}");
    }

    /// A result the viewer lists shows their progress first under its name; a result they do not
    /// list shows none, though someone who lists it has watched it (finding 17).
    #[tokio::test]
    async fn a_result_the_viewer_lists_shows_their_progress_and_no_other_result_does() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let sam = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Sam")
            .unwrap();
        let jo = person(&f.store, "Jo").await;
        title(&f.store, MediaType::Movie, 10, "Movie Hit", None).await;
        list(&f.store, &sam, MediaType::Movie, 10, false).await;
        played(&f.store, &sam, MediaType::Movie, 10, &[(0, 0)], 1_000).await;
        // A running show whose next episode airs in three days, which Jo lists and Sam does not.
        let airs = crate::titles::utc_date(crate::now_unix_secs() + 3 * 86_400);
        let day = chrono::NaiveDate::parse_from_str(&airs, "%Y-%m-%d")
            .unwrap()
            .format("%-d %b %Y")
            .to_string();
        let running = crate::titles::TitleRecord {
            title: "Show Hit".into(),
            status: Some(crate::tmdb_client::ShowStatus::Returning),
            episode_count: Some(8),
            aired_episode_count: Some(1),
            next_episode: Some(crate::tmdb_client::NextEpisode {
                season: 1,
                episode: 2,
                air_date: airs,
            }),
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        };
        f.store
            .put_title(MediaType::Show, 20, running)
            .await
            .unwrap();
        hold(&f.store, MediaType::Show, 20).await;
        list(&f.store, &jo, MediaType::Show, 20, false).await;
        played(&f.store, &jo, MediaType::Show, 20, &[(1, 1)], 1_000).await;
        let (_, body) = f.get("/ui/search?q=hit").await;
        assert!(
            card_of(&body, "Movie Hit").contains(r#"</h3><p class="progress">Watched</p>"#),
            "{body}"
        );
        let show = card_of(&body, "Show Hit");
        assert!(!show.contains(r#"class="progress""#), "{show}");
        assert!(!show.contains(r#"class="coming""#), "{show}");
        // Once Sam lists the show, its result says Sam's progress and what airs next.
        list(&f.store, &sam, MediaType::Show, 20, false).await;
        let (_, body) = f.get("/ui/search?q=hit").await;
        assert!(
            card_of(&body, "Show Hit").contains(&format!(
                r#"</h3><p class="progress">Not started</p><p class="coming">S01E02 airs on {day}</p>"#
            )),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_result_not_in_the_library_says_so_and_offers_to_add_it() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(r#"{"results":[]}"#)).await).await;
        let (_, body) = f.get("/ui/search?q=movie").await;
        assert!(body.contains("Not in the library"), "{body}");
        let at = body.find(r#"action="/ui/list/add""#).expect("an add form");
        let form = &body[at..at + body[at..].find("</form>").unwrap()];
        for part in [
            r#"name="media_type" value="m""#,
            r#"name="tmdb_id" value="10""#,
            // The way back ends with the card's id (finding 42 of the follow-up).
            r#"name="back" value="/ui/search?q=movie#card-m-10""#,
            "Add to my list",
        ] {
            assert!(form.contains(part), "{part} in {form}");
        }
        // A result's add is a card's button, so it is plain, and Search stays the one filled
        // button (finding 13).
        assert!(
            form.contains(r#"<button type="submit">Add to my list</button>"#),
            "{form}"
        );
        assert_eq!(filled_buttons(&body), ["Search"], "{body}");
    }

    /// Finding 6: a search waits on TMDB, and so does a result's add, which asks TMDB for the
    /// title first, so each form carries the words its button shows while it waits.
    #[tokio::test]
    async fn the_search_and_a_results_add_say_what_they_wait_for() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(r#"{"results":[]}"#)).await).await;
        let (_, body) = f.get("/ui/search?q=movie").await;
        assert_eq!(
            busy_words_of(&body, "/ui/search").as_deref(),
            Some("Searching…")
        );
        assert_eq!(
            busy_words_of(&body, "/ui/list/add").as_deref(),
            Some("Adding…")
        );
    }

    #[tokio::test]
    async fn a_tmdb_outage_shows_the_message() {
        for (movies, shows) in [(Some(MOVIE), None), (None, Some(SHOW)), (None, None)] {
            let f = fixture(fake_tmdb(movies, shows).await).await;
            let (_, body) = f.get("/ui/search?q=hit").await;
            assert!(
                body.contains(&format!(r#"<p class="problem">{NO_ANSWER}</p>"#)),
                "{body}"
            );
            assert!(
                !body.contains("Movie Hit") && !body.contains("Show Hit"),
                "{body}"
            );
            assert!(body.contains(r#"value="hit""#), "{body}");
            assert_wording(&body);
        }
    }

    /// What the page says when TMDB answered a search with an error or not at all.
    const NO_ANSWER: &str = "Search got no answer from TMDB. Try again in a minute.";
    /// What the page says when both searches answered with nothing.
    const NO_MATCH: &str = "Nothing matches that. Try the title in its original language.";

    #[tokio::test]
    async fn no_results_says_so() {
        let empty = r#"{"results":[]}"#;
        let f = fixture(fake_tmdb(Some(empty), Some(empty)).await).await;
        let (status, body) = f.get("/ui/search?q=zzz").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(&format!(r#"<p class="dim">{NO_MATCH}</p>"#)),
            "{body}"
        );
        assert!(!body.contains(NO_ANSWER), "{body}");
        assert_wording(&body);
    }

    #[tokio::test]
    async fn the_query_is_escaped_in_the_page_and_capped_at_100_characters() {
        let empty = r#"{"results":[]}"#;
        let f = fixture(fake_tmdb(Some(empty), Some(empty)).await).await;
        let (_, body) = f
            .get("/ui/search?q=%22%3E%3Cscript%3Ealert(1)%3C/script%3E")
            .await;
        assert!(!body.contains("<script>alert"), "{body}");
        assert!(
            body.contains("&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{body}"
        );

        let long = "é".repeat(150);
        let (_, body) = f.get(&format!("/ui/search?q={long}")).await;
        let kept = "é".repeat(100);
        assert!(body.contains(&format!(r#"value="{kept}""#)), "{body}");
        assert!(!body.contains(&"é".repeat(101)), "{body}");
        let sent = f.asked().last().cloned().unwrap();
        let sent = urlencoding::decode(&sent).unwrap().into_owned();
        assert!(
            sent.contains(&format!("query={kept}")) && !sent.contains(&"é".repeat(101)),
            "{sent}"
        );

        // Surrounding space is not part of the query.
        let (_, body) = f.get("/ui/search?q=%20%20spaced%20%20").await;
        assert!(body.contains(r#"value="spaced""#), "{body}");
    }

    #[tokio::test]
    async fn a_new_result_gets_a_stub_title_record_that_the_next_use_refreshes() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        f.get("/ui/search?q=hit").await;
        let rec = f
            .store
            .get_title(MediaType::Movie, 10)
            .await
            .expect("a record");
        assert_eq!(rec.title, "Movie Hit");
        assert_eq!(rec.year.as_deref(), Some("2011"));
        assert_eq!(rec.poster_path.as_deref(), Some("/m.jpg"));
        assert_eq!(rec.overview, "A movie.");
        assert_eq!(rec.fetched_at, 0);
        assert!(f.store.get_title(MediaType::Show, 20).await.is_some());
        // Being 0 seconds old since the epoch, the next use of the title fetches it afresh.
        assert!(crate::now_unix_secs() - rec.fetched_at >= crate::titles::TITLE_MAX_AGE_SECS);
    }

    #[tokio::test]
    async fn a_result_that_already_has_a_title_record_keeps_it_unchanged() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(r#"{"results":[]}"#)).await).await;
        title(
            &f.store,
            MediaType::Movie,
            10,
            "Stored Name",
            Some("/kept.jpg"),
        )
        .await;
        let before = f.store.get_title(MediaType::Movie, 10).await.unwrap();
        let (_, body) = f.get("/ui/search?q=movie").await;
        assert_eq!(
            f.store.get_title(MediaType::Movie, 10).await.unwrap(),
            before
        );
        assert_eq!(before.fetched_at, 5);
        // A title the library does not know is shown from the result, and the record stays.
        assert!(body.contains("Movie Hit"), "{body}");
    }

    #[tokio::test]
    async fn a_result_the_library_holds_without_a_title_record_shows_the_search_name() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(r#"{"results":[]}"#)).await).await;
        hold(&f.store, MediaType::Movie, 10).await;
        let (_, body) = f.get("/ui/search?q=movie").await;
        assert!(body.contains("Movie Hit"), "{body}");
        assert!(!body.contains("TMDB 10"), "{body}");
    }

    #[tokio::test]
    async fn a_failed_read_of_the_library_gives_the_503_page_and_asks_tmdb_nothing() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = f.get("/ui/search?q=hit").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains("The library could not be read. Try again."),
            "{body}"
        );
        assert_wording(&body);
        assert!(f.asked().is_empty(), "{:?}", f.asked());
        assert!(f.store.get_title(MediaType::Movie, 10).await.is_none());
    }

    /// Fix round 3 of task 7, N2-M1: with nothing searched for, the page reads the library only for
    /// the notice of a list change its address carries, and a read that fails costs the notice,
    /// not the page: the search form is drawn as ever, with no notice, and TMDB is asked nothing.
    #[tokio::test]
    async fn a_failed_read_for_a_notice_draws_the_search_form_with_no_notice() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = f.get("/ui/search?did=added&title=m.10").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<form method="get" action="/ui/search" role="search""#),
            "{body}"
        );
        assert!(!body.contains(r#"<p class="notice"#), "{body}");
        assert_wording(&body);
        assert!(f.asked().is_empty(), "{:?}", f.asked());
    }

    /// Finding 42 of the follow-up: the search page draws the notice of a change made from a
    /// result in that result's card, under its buttons. With nothing searched for there are no
    /// cards, and the notice stands under the heading. Never both.
    #[tokio::test]
    async fn the_search_page_draws_a_notice_in_its_results_card_or_under_its_heading() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let sam = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Sam")
            .unwrap();
        // The library's record names the film, so the page says "film" as the pages do.
        title(&f.store, MediaType::Movie, 10, "Film Hit", None).await;
        list(&f.store, &sam, MediaType::Movie, 10, false).await;
        let notice = r#"<p class="notice good" role="status">Film Hit is on your list.</p>"#;
        // In the card the notice carries the card's id (round 2 of task 10).
        let in_card =
            r#"<p class="notice good" id="card-m-10" role="status">Film Hit is on your list.</p>"#;
        let (status, body) = f.get("/ui/search?q=hit&did=added&title=m.10").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches(r#"role="status""#).count(), 1, "{body}");
        assert!(
            !body.contains(r#"<h1>Search</h1><p class="notice"#),
            "{body}"
        );
        let hit = crate::ui::test_support::card_of(&body, r#"id="card-m-10""#);
        assert!(
            hit.ends_with(&format!(
                r#"<button type="submit">Remove</button></form></div>{in_card}</div>"#
            )),
            "{hit}"
        );
        assert_wording(&body);
        let (status, body) = f.get("/ui/search?did=added&title=m.10").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches(r#"role="status""#).count(), 1, "{body}");
        assert!(body.contains(&format!("<h1>Search</h1>{notice}")), "{body}");
    }

    #[tokio::test]
    async fn the_back_value_round_trips_for_a_query_with_a_space_ampersand_quote_and_hash() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(r#"{"results":[]}"#)).await).await;
        let q = "a b&c\"d#e";
        let encoded: String = form_urlencoded::byte_serialize(q.as_bytes()).collect();
        let (_, body) = f.get(&format!("/ui/search?q={encoded}")).await;
        let marker = r#"name="back" value=""#;
        let at = body.find(marker).expect("a back field") + marker.len();
        let back = &body[at..at + body[at..].find('"').unwrap()];
        // The way back ends with the id of the result's card (finding 42 of the follow-up), after
        // a query that holds none of the characters that would end it early.
        let (search, card) = back.split_once('#').expect("a card's id");
        assert_eq!(card, "card-m-10", "{back}");
        assert!(search.starts_with("/ui/search?q="), "{back}");
        assert!(!search.contains(['&', '"', '#', ' ']), "{back}");
        // Following it, as a browser does without its fragment, returns to the same search.
        let (status, again) = f.get(search).await;
        assert_eq!(status, StatusCode::OK);
        assert!(again.contains(r#"value="a b&amp;c&quot;d#e""#), "{again}");
        // The list's own safe_back accepts it, so the add comes back here.
        assert_eq!(crate::ui::http::safe_back(Some(back), "/x"), back);
    }

    #[tokio::test]
    async fn without_a_session_the_page_answers_as_other_pages_do() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let resp = f.ui.handle(get("/ui/search?q=hit")).await;
        let other = f.ui.handle(get("/ui/library")).await;
        assert_eq!(resp.status(), other.status());
        assert!(
            location(&resp).starts_with("/ui/signin?next="),
            "{}",
            location(&resp)
        );
        assert!(f.asked().is_empty());
    }
}
