//! The search page: a form, and TMDB's results for films and shows through the shared title list.
//!
//! What was typed is searched for as text, films and shows, and shown in TMDB's own order: inside
//! each kind TMDB's, the two taken in turn by their place. When it ends in a year, the words before
//! the year are searched for in that year as well, with TMDB's year filter, and those results come
//! first. An IMDB number, alone or in an address, shows the title TMDB's find gives for it instead,
//! or the show of an episode's or a season's number. The address's `pages` says how many of TMDB's
//! pages of 20 each search reads, up to five, and "More results" under the list leads to one more.
//! The page waits for TMDB no longer than `Ctx::tmdb_wait`; a view whose later page did not come
//! by then shows the pages every search answered whole, and says so.
//!
//! The TMDB collections whose names hold the words stand above the titles (`collection_search`),
//! found beside them within the same wait. Without them the page is drawn as it would be with none.
//!
//! The page changes no list. Each card's add button posts to the list route and comes back here,
//! where the page says what the change did.
//! A result with no stored title record gets one written from the result, with `fetched_at` 0, so
//! its page and poster work and the first use of the title fetches it afresh. A record that exists
//! is never written over.

use super::{message, thousands};
use crate::ui::collection_search::{collection_list, find_collections, out_of_time};
use crate::ui::html::{layout, place_notice, title_list, view_switch, Nav, Notice};
use crate::ui::http::{card_id, page, with_fields, Form};
use crate::ui::model::{load_library, poster_file, reason_text, Card, CardStatus, Library};
use crate::ui::title_search::{
    find_by_imdb, imdb_number, pages_of, query_of, read_searches, results_region, results_said,
    searches_of, store_stubs, year_of, Found, Hit, HINT, MAX_PAGES, NO_MATCH, NO_MATCH_WITH_YEAR,
    NO_NUMBER_MATCH, RESULTS, SEARCHING, UNAVAILABLE,
};
use crate::ui::Ctx;
use dav_server::body::Body;
use futures_util::future::{try_join, FutureExt};
use hyper::{Request, Response, StatusCode};
use maud::{html, Markup};
use std::borrow::Cow;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::warn;

/// What the page says above the count when a later page of the view was not answered, and the
/// view shows the pages every search answered whole (finding 47 of the follow-up).
const MORE_UNAVAILABLE: &str =
    "Search got no answer from TMDB for more results. Try again in a minute.";

pub(crate) fn is_search_path(path: &str) -> bool {
    path == "/ui/search"
}

/// The address of the search for `query` that reads `pages` of TMDB's pages, which a card's way
/// back and "More results" lead to: the query percent-encoded, and `pages` only past the first.
fn search_address(query: &str, pages: u32) -> String {
    let encoded: String = form_urlencoded::byte_serialize(query.as_bytes()).collect();
    if pages > 1 {
        format!("/ui/search?q={encoded}&pages={pages}")
    } else {
        format!("/ui/search?q={encoded}")
    }
}

/// What stands under the list while TMDB has more than the view shows: a line that counts the
/// cards against TMDB's totals, and "More results", which leads to one page more than the view
/// drew and lands on the last title the view shows before the place where the new ones will stand
/// ([`Found::landing`]), while fewer than [`MAX_PAGES`] are drawn. With five drawn, the line says
/// so, and asks for the year when the query had none. A view that drew fewer pages than `pages`,
/// the pages the address asked for, says above the count that TMDB gave no answer for more, and
/// "More results" asks again. "More results" carries the Search button's waiting words, which
/// `app.js` shows while the page it leads to is read (finding 45 of the follow-up). The block has
/// a class of its own, so its rules space nothing else (finding 50 of the follow-up).
///
/// A view that drew one page fewer than its address asks for would lead "More results" to that
/// same address with a card's fragment, which a browser only scrolls to and does not ask for
/// again, so the link then carries `again=1`, which the page reads as nothing, unless the address
/// carried it already (`retried`), and a second try leads back without it.
fn more_markup(query: &str, pages: u32, found: &Found, with_year: bool, retried: bool) -> Markup {
    if !found.further {
        return html! {};
    }
    let drawn = found.drawn;
    let shown = found.hits.len() as u64;
    // The sum can be short of the cards only when an answer gave no totals.
    let total = thousands(found.total.max(shown));
    let shown = thousands(shown);
    let more = (drawn < MAX_PAGES).then(|| {
        let mut href = search_address(query, drawn + 1);
        if drawn + 1 == pages && !retried {
            href.push_str("&again=1");
        }
        if let Some(title) = &found.landing {
            href.push('#');
            href.push_str(&card_id(title));
        }
        href
    });
    let count = match (&more, with_year) {
        (Some(_), _) => format!("Showing {shown} of {total} titles that match."),
        (None, true) => format!("Showing the first {shown} of {total} titles that match."),
        (None, false) => format!(
            "Showing the first {shown} of {total} titles that match. Add the year to narrow the search."
        ),
    };
    html! {
        div.search-more {
            @if drawn < pages {
                p.problem { (MORE_UNAVAILABLE) }
            }
            p.count { (count) }
            @if let Some(href) = more {
                p.alone { a href=(href) data-busy=(SEARCHING) { "More results" } }
            }
        }
    }
}

/// The card for a hit: the library's when it knows the title, with the viewer's progress when they
/// list it, and otherwise one that says the library does not hold it.
pub(super) fn card_for(hit: &Hit, library: &Library) -> Card {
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
        set_with: None,
        detail: None,
        on_my_list: false,
        kept_by_me: false,
        notes: Vec::new(),
        progress: None,
        coming: None,
        group_order: None,
        missing: Vec::new(),
        copy: None,
    }
}

/// Whether the address points into the page, at a card: "More results" leads to a page past the
/// first, or to `again`, a list change made on the page leads back with `did`, and any other way
/// back to it at a card with `card` ([`at_card`]), each with the fragment of a card. The box then
/// does not take focus, which in WebKit can win over the scroll to the card and leave the person
/// at the top of the page.
fn points_into(form: Option<&Form>) -> bool {
    form.is_some_and(|f| {
        f.get("again").is_some()
            || f.get("did").is_some()
            || f.get("card").is_some()
            || pages_of(f.get("pages")) > 1
    })
}

/// `back`, a way back [`safe_back`](crate::ui::http::safe_back) gave, with `card=1` added when it
/// leads to this page at a card, so that [`points_into`] reads it. The server never sees an
/// address's fragment, so a way back that carries no notice, as a list change that says nothing
/// of itself and a refused one lead back, says it this way. Nothing else on the page reads it.
pub(super) fn at_card(back: &str) -> Cow<'_, str> {
    match back.split_once('#') {
        Some((page, _)) if page.split('?').next() == Some("/ui/search") => {
            Cow::Owned(with_fields(back, &["card"], &[("card", "1")]))
        }
        _ => Cow::Borrowed(back),
    }
}

fn form(query: &str, focus: bool) -> Markup {
    html! {
        // A search asks TMDB, so the button says so while it waits (finding 6). It searches as the
        // person types, into the results region (`data-live`).
        form method="get" action="/ui/search" data-live=(RESULTS) role="search" class="search" data-busy=(SEARCHING) {
            label for="q" { "Search for a film or show" }
            input #q type="search" name="q" value=(query) maxlength="100" aria-describedby="q-hint" autofocus[focus];
            button.primary type="submit" { "Search" }
            p class="hint" id="q-hint" { (HINT) }
        }
    }
}

/// The search page, with the notice of a list change made on it, if any, under its heading, and
/// `results` in the results region, which says `said` to a screen reader once `app.js` draws it.
/// The notice stays outside the region, and `app.js` takes it away when it draws another. The box
/// takes focus when `focus`, as it does unless the address [`points_into`] the page.
fn search_page(
    ctx: &Ctx,
    notice: Option<&Notice>,
    query: &str,
    focus: bool,
    said: Option<&str>,
    results: Markup,
) -> Response<Body> {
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
                (form(query, focus))
                (results_region(said, results))
            },
        ),
    )
}

/// The page that says the library could not be read, for the page the log calls `asker`.
pub(super) fn library_unreadable(
    ctx: &Ctx,
    asker: &str,
    e: &crate::error::AppError,
) -> Response<Body> {
    warn!("{asker} could not read the library: {e}");
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Library unavailable",
        html! { "The library could not be read. Try again. " a href="/ui/library" { "Back to the library." } },
    )
}

/// `library` for a page that draws `hits`, each with a title record: a hit that has none gets one
/// ([`store_stubs`]), and the library, which names a title from its record, is then read again.
pub(super) async fn with_records(
    ctx: &Ctx,
    library: Library,
    hits: &[Hit],
) -> Result<Library, crate::error::AppError> {
    if store_stubs(&ctx.app.store, hits).await {
        load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await
    } else {
        Ok(library)
    }
}

/// What a screen reader hears once a search made as the person types is drawn with this many
/// collections, and films and shows: "1 collection, 5 results.".
fn said(collections: usize, titles: usize) -> String {
    let counted = match collections {
        0 => return results_said(titles),
        1 => "1 collection".to_string(),
        n => format!("{n} collections"),
    };
    if titles == 0 {
        format!("{counted}.")
    } else {
        format!("{counted}, {}", results_said(titles))
    }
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
    let focus = !points_into(form.as_ref());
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
        return search_page(&ctx, notice.as_ref(), &query, focus, None, html! {});
    }
    let library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
        Ok(library) => library,
        Err(e) => return library_unreadable(&ctx, "The search page", &e),
    };
    let notice = super::watchlist::list_notice(&ctx, req.uri().query(), &library).await;
    let pages = pages_of(form.as_ref().and_then(|f| f.get("pages")));
    // The page with a sentence in place of results, which is also what a screen reader hears, and
    // the notice under the heading.
    let without_results =
        |notice: Option<crate::ui::html::TitleNotice>, said: &str, drawn: Markup| {
            search_page(
                &ctx,
                notice.map(|n| n.notice).as_ref(),
                &query,
                focus,
                Some(said),
                drawn,
            )
        };
    let unavailable = html! { p.problem { (UNAVAILABLE) } };
    let tmdb = &ctx.app.tmdb_client;
    let (hits, collections, more, nothing) = if let Some(number) = imdb_number(&query) {
        // A number names one title, so its card stands alone and no text search is made. The
        // find, and the read of the show an episode's or a season's number names, share the
        // page's bound (finding 47 of the follow-up).
        match find_by_imdb(tmdb, number, ctx.tmdb_wait, "The search page's find").await {
            Ok(hits) => (hits, Vec::new(), html! {}, NO_NUMBER_MATCH),
            Err(()) => return without_results(notice, UNAVAILABLE, unavailable),
        }
    } else {
        let searches = searches_of(&query, ctx.now);
        let with_year = searches.len() > 1;
        // The two run at once. `try_join` polls the films first, so their first requests take
        // their places in the client's pacing first, and it ends as soon as the films fail,
        // whatever the collections do. Once the films are there the collections have a little
        // longer, and not the page's whole bound (`out_of_time`).
        let (ended, titles_ended) = oneshot::channel::<()>();
        let titles = async {
            let found = read_searches(tmdb, &searches, pages, ctx.tmdb_wait).await;
            let _ = ended.send(());
            found.ok_or(())
        };
        let out_of_time = out_of_time(Instant::now() + ctx.tmdb_wait, titles_ended.map(|_| ()));
        let collections = async { Ok(find_collections(tmdb, &query, ctx.now, out_of_time).await) };
        let Ok((found, collections)) = try_join(titles, collections).await else {
            return without_results(notice, UNAVAILABLE, unavailable);
        };
        let retried = form.as_ref().is_some_and(|f| f.get("again").is_some());
        let more = more_markup(&query, pages, &found, with_year, retried);
        // A query that ends in a year asks to be tried without it (finding 46 of the follow-up).
        let nothing = if with_year {
            NO_MATCH_WITH_YEAR
        } else {
            NO_MATCH
        };
        (found.hits, collections, more, nothing)
    };
    let library = match with_records(&ctx, library, &hits).await {
        Ok(library) => library,
        Err(e) => return library_unreadable(&ctx, "The search page", &e),
    };
    if hits.is_empty() && collections.is_empty() {
        return without_results(notice, nothing, html! { p.dim { (nothing) } });
    }
    let cards: Vec<Card> = hits.iter().map(|hit| card_for(hit, &library)).collect();
    let back = search_address(&query, pages);
    // In the card of the change's title when the results hold it, else under the heading
    // (finding 42 of the follow-up).
    let (notice, in_card) = place_notice(notice, &cards);
    search_page(
        &ctx,
        notice.as_ref(),
        &query,
        focus,
        Some(&said(collections.len(), cards.len())),
        html! {
            (collection_list(&collections))
            @if !cards.is_empty() {
                div.toolbar { (view_switch()) }
                (title_list(&cards, &back, in_card.as_ref()))
                (more)
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use crate::auth::new_token;
    use crate::store::Store;
    use crate::test_loopback::{serve_fn, serve_fn_or_hold, Loopback, Reply};
    use crate::tmdb_client::TmdbClient;
    use crate::ui::html::wording::{assert_wording, assert_wording_naming, COLLECTION_WORDS};
    use crate::ui::model::test_support::person;
    use crate::ui::model::test_support::{hold, list, title};
    use crate::ui::test_support::*;
    use crate::ui::{UiService, SESSION_COOKIE};
    use crate::users::SessionRecord;
    use crate::vfs::MediaType;
    use hyper::StatusCode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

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

    /// [`fixture`], with the page waiting `wait` for TMDB at most (finding 47).
    async fn fixture_waiting(tmdb: Loopback, wait: Duration) -> Fixture {
        let mut f = fixture(tmdb).await;
        f.ui = f.ui.with_tmdb_wait(wait);
        f
    }

    /// How [`tmdb_or_held`] meets a request: with a JSON body, refused at once with a 404, or
    /// never answered.
    enum Meets {
        Answers(String),
        Refuses,
        Holds,
    }

    /// A fake TMDB that meets each request as `meet` says, every connection in a task of its own,
    /// so that a request it holds holds up no other.
    async fn tmdb_or_held(meet: impl Fn(&Asked) -> Meets + Send + Sync + 'static) -> Loopback {
        serve_fn_or_hold(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            match meet(&Asked::of(target)) {
                Meets::Answers(body) => Some(Reply::json(200, body)),
                Meets::Refuses => Some(Reply::json(404, "{}")),
                Meets::Holds => None,
            }
        })
        .await
    }

    /// Long enough that a page which waited for the client's own timeout of 10 seconds, and not
    /// for the bound, fails the test.
    const GUARD: Duration = Duration::from_secs(8);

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

        /// [`Self::get`], which must answer within [`GUARD`], and how long it took.
        async fn get_in_time(&self, path: &str) -> (StatusCode, String, Duration) {
            let at = Instant::now();
            let (status, body) = tokio::time::timeout(GUARD, self.get(path))
                .await
                .unwrap_or_else(|_| panic!("{path} did not answer within {GUARD:?}"));
            (status, body, at.elapsed())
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

    /// A request TMDB received, read: its path, and for a search the words, the year of the kind's
    /// own filter and the page asked for (1 when it names none).
    struct Asked {
        path: String,
        query: Option<String>,
        year: Option<String>,
        page: u32,
    }

    impl Asked {
        fn of(target: &str) -> Asked {
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let fields: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let field = |name: &str| {
                fields
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.clone())
            };
            Asked {
                path: path.to_string(),
                query: field("query"),
                year: field("primary_release_year").or(field("first_air_date_year")),
                page: field("page").map_or(1, |p| p.parse().unwrap()),
            }
        }

        /// Whether this is a search of `kind` for `words`, in `year`.
        fn is(&self, kind: MediaType, words: &str, year: Option<&str>) -> bool {
            let path = match kind {
                MediaType::Movie => "/search/movie",
                MediaType::Show => "/search/tv",
            };
            self.path == path
                && self.query.as_deref() == Some(words)
                && self.year.as_deref() == year
        }
    }

    /// A fake TMDB that answers each request with `answer`'s JSON body, or 404 for `None`.
    async fn tmdb_answering(
        answer: impl Fn(&Asked) -> Option<String> + Send + Sync + 'static,
    ) -> Loopback {
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            match answer(&Asked::of(target)) {
                Some(body) => Reply::json(200, body),
                None => Reply::json(404, "{}"),
            }
        })
        .await
    }

    /// One page of TMDB's answer to a search, shaped as TMDB shapes it: `rows` of (id, name,
    /// year, popularity) as films or as shows, with TMDB's totals.
    fn answer(
        kind: MediaType,
        page: u32,
        total_pages: u32,
        total_results: u64,
        rows: &[(u64, &str, &str, f64)],
    ) -> String {
        let (name, original, date) = match kind {
            MediaType::Movie => ("title", "original_title", "release_date"),
            MediaType::Show => ("name", "original_name", "first_air_date"),
        };
        let results: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, title, year, popularity)| {
                serde_json::json!({
                    "adult": false,
                    "backdrop_path": null,
                    "genre_ids": [18],
                    "id": id,
                    name: title,
                    original: title,
                    "original_language": "ml",
                    "overview": format!("What happens in {title}."),
                    "popularity": popularity,
                    "poster_path": format!("/p{id}.jpg"),
                    date: format!("{year}-04-12"),
                    "vote_average": 6.5,
                    "vote_count": 3,
                })
            })
            .collect();
        serde_json::json!({
            "page": page,
            "results": results,
            "total_pages": total_pages,
            "total_results": total_results,
        })
        .to_string()
    }

    /// `n` rows of a page, numbered from `first`, each of `kind`'s own name, from 1990 on, with a
    /// popularity above 1.
    fn rows(first: u64, n: u64, name: &str) -> Vec<(u64, String, String, f64)> {
        (first..first + n)
            .map(|id| {
                (
                    id,
                    format!("{name} {id}"),
                    (1990 + id % 30).to_string(),
                    2.0 + id as f64 % 50.0,
                )
            })
            .collect()
    }

    /// [`answer`] for rows [`rows`] made.
    fn page_of(
        kind: MediaType,
        page: u32,
        pages: u32,
        total: u64,
        rows: &[(u64, String, String, f64)],
    ) -> String {
        let rows: Vec<(u64, &str, &str, f64)> = rows
            .iter()
            .map(|(id, name, year, pop)| (*id, name.as_str(), year.as_str(), *pop))
            .collect();
        answer(kind, page, pages, total, &rows)
    }

    /// The ids of the cards a page draws, in order, as `m10` or `s20`.
    fn card_ids(body: &str) -> Vec<String> {
        let marker = r#"<a href="/ui/title/"#;
        body.match_indices(r#"<h3 class="name">"#)
            .map(|(at, _)| {
                let rest = &body[at..];
                let from = rest.find(marker).unwrap() + marker.len();
                let (kind, rest) = rest[from..].split_once('/').unwrap();
                let id: String = rest.chars().take_while(char::is_ascii_digit).collect();
                format!("{kind}{id}")
            })
            .collect()
    }

    /// The requests of searches for films and shows TMDB received, as
    /// `movie <words> <year or -> p<page>`.
    fn searches_asked(f: &Fixture) -> Vec<String> {
        f.asked()
            .iter()
            .map(|t| Asked::of(t))
            .filter(|a| ["/search/movie", "/search/tv"].contains(&a.path.as_str()))
            .map(|a| {
                format!(
                    "{} {} {} p{}",
                    a.path.trim_start_matches("/search/"),
                    a.query.unwrap_or_default(),
                    a.year.unwrap_or_else(|| "-".into()),
                    a.page
                )
            })
            .collect()
    }

    /// TMDB's films "Family" of 2024, as its year filter gives them: 146 films on 8 pages, the
    /// Malayalam film 979356, popularity 0.38, at place 12 of the first page, every other title
    /// more popular. Its shows of that year: 27 on 2 pages, each more popular still. The text
    /// search for the words as typed finds two films and no show.
    fn family_2024(a: &Asked) -> Option<String> {
        let mut films = rows(1, 20, "Family");
        films[11] = (979356, "Family".into(), "2024".into(), 0.38);
        if a.is(MediaType::Movie, "Family", Some("2024")) {
            return Some(match a.page {
                1 => page_of(MediaType::Movie, 1, 8, 146, &films),
                n => page_of(
                    MediaType::Movie,
                    n,
                    8,
                    146,
                    &rows(100 * u64::from(n), 20, "Family"),
                ),
            });
        }
        if a.is(MediaType::Show, "Family", Some("2024")) {
            let shows: Vec<_> = rows(
                500 + 20 * u64::from(a.page),
                if a.page == 1 { 20 } else { 7 },
                "Family Show",
            )
            .into_iter()
            .map(|(id, n, y, p)| (id, n, y, p + 60.0))
            .collect();
            return Some(page_of(MediaType::Show, a.page, 2, 27, &shows));
        }
        if a.is(MediaType::Movie, "Family 2024", None) {
            return Some(answer(
                MediaType::Movie,
                1,
                1,
                2,
                &[
                    (31, "Family 2024: The Reunion", "2024", 1.2),
                    (979356, "Family", "2024", 0.38),
                ],
            ));
        }
        if a.is(MediaType::Show, "Family 2024", None) {
            return Some(answer(MediaType::Show, 1, 0, 0, &[]));
        }
        None
    }

    /// TMDB's films "Aval": as typed, "Aval (2026)" matches nothing; in 2026, six films, the
    /// Malayalam film 1686046, popularity 0.19, first; and as the one word, 20 films and 20 shows
    /// on the first page, the film at place 10 with a popularity of 0.19, the lowest of the 40
    /// (the other films score 13 to 32 and the shows 0.31 to 19.31), so that a sort by
    /// popularity that kept 20 would cut it.
    fn aval(a: &Asked) -> Option<String> {
        if a.is(MediaType::Movie, "Aval", Some("2026")) {
            let mut films = vec![(1686046, "Aval".to_string(), "2026".to_string(), 0.19)];
            films.extend(rows(41, 5, "Aval"));
            return Some(page_of(MediaType::Movie, 1, 1, 6, &films));
        }
        if a.is(MediaType::Movie, "Aval", None) {
            let mut films = rows(61, 20, "Aval");
            films[9] = (1686046, "Aval".into(), "2026".into(), 0.19);
            return Some(page_of(MediaType::Movie, 1, 3, 52, &films));
        }
        if a.is(MediaType::Show, "Aval", None) {
            let shows: Vec<_> = rows(301, 20, "Aval Show")
                .into_iter()
                .enumerate()
                .map(|(i, (id, n, y, _))| (id, n, y, 0.31 + i as f64))
                .collect();
            return Some(page_of(MediaType::Show, 1, 1, 20, &shows));
        }
        if a.path.starts_with("/search/") {
            return Some(answer(MediaType::Movie, 1, 0, 0, &[]));
        }
        None
    }

    /// The words the page shows under its list while TMDB has more.
    const MORE: &str = "More results</a>";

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

    /// The results come in TMDB's order inside each kind, films and shows taken in turn by their
    /// place, whatever their popularity: the less popular film first here.
    #[tokio::test]
    async fn results_from_both_searches_come_in_tmdbs_order_films_and_shows_in_turn() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let (status, body) = f.get("/ui/search?q=hit").await;
        assert_eq!(status, StatusCode::OK);
        let show = body.find("Show Hit").expect("the show");
        let movie = body.find("Movie Hit").expect("the movie");
        assert!(movie < show, "the first film, then the first show: {body}");
        assert!(body.contains("(2015)") && body.contains("(2011)"), "{body}");
        assert!(
            body.contains(r#"value="hit""#),
            "the query is shown back: {body}"
        );
        assert!(body.contains("/ui/posters/w342/s.jpg"), "{body}");
        for link in [r#"href="/ui/title/m/10""#, r#"href="/ui/title/s/20""#] {
            assert!(body.contains(link), "{link} in {body}");
        }
        assert_eq!(searches_asked(&f).len(), 2);
    }

    /// With films and shows of unequal number, each is taken in turn by its place until one runs
    /// out, and the rest of the other follow in TMDB's order.
    #[tokio::test]
    async fn films_and_shows_of_unequal_number_are_taken_in_turn_until_one_runs_out() {
        for (films, shows, want) in [
            (3, 1, ["m1", "s11", "m2", "m3"]),
            (1, 3, ["m1", "s11", "s12", "s13"]),
        ] {
            let f = fixture(
                tmdb_answering(move |a| {
                    if a.is(MediaType::Movie, "even", None) {
                        Some(page_of(
                            MediaType::Movie,
                            1,
                            1,
                            films,
                            &rows(1, films, "Film"),
                        ))
                    } else if a.is(MediaType::Show, "even", None) {
                        Some(page_of(
                            MediaType::Show,
                            1,
                            1,
                            shows,
                            &rows(11, shows, "Show"),
                        ))
                    } else {
                        None
                    }
                })
                .await,
            )
            .await;
            let (_, body) = f.get("/ui/search?q=even").await;
            assert_eq!(card_ids(&body), want, "{films} films, {shows} shows");
        }
    }

    /// Nothing TMDB answers is cut: the 40 titles of a first page of films and of shows are all
    /// shown, the least popular among them, each with a title record for its page.
    #[tokio::test]
    async fn every_result_of_the_searches_is_shown() {
        let f = fixture(tmdb_answering(aval).await).await;
        let (_, body) = f.get("/ui/search?q=Aval").await;
        let ids = card_ids(&body);
        assert_eq!(ids.len(), 40, "{body}");
        // TMDB's film at place 10, which a sort by popularity put below the twentieth title.
        assert_eq!(ids[18], "m1686046", "{ids:?}");
        assert!(body.contains(r#"href="/ui/title/m/1686046""#), "{body}");
        for id in &ids {
            let (kind, id) = id.split_at(1);
            let kind = if kind == "m" {
                MediaType::Movie
            } else {
                MediaType::Show
            };
            assert!(
                f.store.get_title(kind, id.parse().unwrap()).await.is_some(),
                "{id}"
            );
        }
        // A page of results, each card "Not in the library" with its add, in the pages' words.
        assert_wording(&body);
    }

    /// "Family 2024": the text search finds the title as typed, and the year search, for "Family"
    /// with TMDB's year filter, finds the film beyond the twentieth by popularity; its results
    /// come first, and the film both searches return is shown once, at its first place.
    #[tokio::test]
    async fn a_year_after_the_words_also_searches_the_words_in_that_year_first() {
        let f = fixture(tmdb_answering(family_2024).await).await;
        let (status, body) = f.get("/ui/search?q=Family%202024").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            searches_asked(&f),
            [
                "movie Family 2024 p1",
                "tv Family 2024 p1",
                "movie Family 2024 - p1",
                "tv Family 2024 - p1",
            ]
        );
        let ids = card_ids(&body);
        // The year search's first page, films and shows in turn, then the text search's film
        // the year search did not find; 979356 is shown once.
        assert_eq!(ids.len(), 41, "{ids:?}");
        assert_eq!(&ids[..4], ["m1", "s520", "m2", "s521"], "{ids:?}");
        assert_eq!(ids[22], "m979356", "{ids:?}");
        assert_eq!(ids.iter().filter(|id| *id == "m979356").count(), 1);
        assert_eq!(ids.last().map(String::as_str), Some("m31"), "{ids:?}");
        assert!(body.contains(r#"value="Family 2024""#), "{body}");
        assert_wording(&body);
    }

    /// "More results" names the last card of the first search that has a page past those read,
    /// and of any search before it: with a year search that has one, the last card of the year
    /// search's part, and not the text search's cards after it, since the year search's new titles
    /// will follow that card; with only the text search having one, the last card of the list.
    #[tokio::test]
    async fn more_results_names_the_last_card_of_the_first_search_that_has_more() {
        let f = fixture(tmdb_answering(family_2024).await).await;
        let (_, body) = f.get("/ui/search?q=Family%202024").await;
        let ids = card_ids(&body);
        assert_eq!((ids[39].as_str(), ids[40].as_str()), ("s539", "m31"));
        assert!(
            body.contains(
                r#"<a href="/ui/search?q=Family+2024&amp;pages=2#card-s-539" data-busy="Searching…">More results</a>"#
            ),
            "{body}"
        );

        let f = fixture(
            tmdb_answering(|a| {
                if a.is(MediaType::Movie, "Old", Some("1990")) {
                    Some(page_of(MediaType::Movie, 1, 1, 3, &rows(1, 3, "Old")))
                } else if a.is(MediaType::Movie, "Old 1990", None) {
                    let first = 100 * u64::from(a.page);
                    Some(page_of(
                        MediaType::Movie,
                        a.page,
                        2,
                        30,
                        &rows(first, 20, "Old"),
                    ))
                } else if a.path.starts_with("/search/") {
                    Some(answer(MediaType::Show, 1, 0, 0, &[]))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Old%201990").await;
        let ids = card_ids(&body);
        assert_eq!(ids.len(), 23, "{ids:?}");
        assert_eq!(ids.last().map(String::as_str), Some("m119"), "{ids:?}");
        assert!(
            body.contains(
                r#"<a href="/ui/search?q=Old+1990&amp;pages=2#card-m-119" data-busy="Searching…">More results</a>"#
            ),
            "{body}"
        );
    }

    /// Task 13 of the follow-up fixes: when the view draws no card at or before the end of the part
    /// of the first search that has more, "More results" names no card to land on: here the year
    /// search has two more pages and only titles with no name on its first, so none of its cards is
    /// drawn, and the text search's cards after them are not where the new titles will stand.
    #[tokio::test]
    async fn more_results_has_no_fragment_when_no_card_stands_up_to_the_part_that_has_more() {
        let f = fixture(
            tmdb_answering(|a| {
                if a.is(MediaType::Movie, "Old", Some("1990")) {
                    let unnamed = [(7, " ", "1990", 1.0), (8, "", "1990", 1.0)];
                    Some(answer(MediaType::Movie, a.page, 3, 50, &unnamed))
                } else if a.is(MediaType::Movie, "Old 1990", None) {
                    Some(page_of(MediaType::Movie, 1, 1, 3, &rows(1, 3, "Old")))
                } else if a.path.starts_with("/search/") {
                    Some(answer(MediaType::Show, 1, 0, 0, &[]))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Old%201990").await;
        assert_eq!(card_ids(&body), ["m1", "m2", "m3"], "{body}");
        assert!(
            body.contains(r#"<a href="/ui/search?q=Old+1990&amp;pages=2" data-busy="Searching…">More results</a>"#),
            "{body}"
        );
    }

    /// A first page asks TMDB nothing for "More results": twice for a query with no year, films and
    /// shows, and four times for one with a year, beside the one search for collections.
    #[tokio::test]
    async fn a_first_page_asks_tmdb_twice_and_with_a_year_four_times() {
        let f = fixture(tmdb_answering(family).await).await;
        let (_, body) = f.get("/ui/search?q=family").await;
        assert!(body.contains(MORE), "{body}");
        assert_eq!(searches_asked(&f).len(), 2, "{:?}", f.asked());
        assert_eq!(f.asked().len(), 3, "{:?}", f.asked());
        let f = fixture(tmdb_answering(family_2024).await).await;
        let (_, body) = f.get("/ui/search?q=Family%202024").await;
        assert!(body.contains(MORE), "{body}");
        assert_eq!(searches_asked(&f).len(), 4, "{:?}", f.asked());
        assert_eq!(f.asked().len(), 5, "{:?}", f.asked());
    }

    /// "Aval (2026)": a year in brackets narrows the search as a bare one does, and the film comes
    /// first, though the words as typed find nothing.
    #[tokio::test]
    async fn a_year_in_brackets_narrows_the_search_too() {
        let f = fixture(tmdb_answering(aval).await).await;
        let (_, body) = f.get("/ui/search?q=Aval%20%282026%29").await;
        assert_eq!(
            searches_asked(&f),
            [
                "movie Aval 2026 p1",
                "tv Aval 2026 p1",
                "movie Aval (2026) - p1",
                "tv Aval (2026) - p1",
            ]
        );
        assert_eq!(
            card_ids(&body),
            ["m1686046", "m41", "m42", "m43", "m44", "m45"]
        );
        assert!(!body.contains(MORE), "{body}");
    }

    /// A title can end in a year: "Wonder Woman 1984" is found as typed, though the year search
    /// for "Wonder Woman" in 1984 finds nothing; and "Blade Runner 2049" ends in no year DMM takes,
    /// so only the words as typed are searched.
    #[tokio::test]
    async fn a_title_that_ends_in_a_year_is_found_as_typed() {
        let f = fixture(
            tmdb_answering(|a| {
                if a.is(MediaType::Movie, "Wonder Woman 1984", None) {
                    Some(answer(
                        MediaType::Movie,
                        1,
                        1,
                        1,
                        &[(464052, "Wonder Woman 1984", "2020", 60.0)],
                    ))
                } else if a.is(MediaType::Movie, "Blade Runner 2049", None) {
                    Some(answer(
                        MediaType::Movie,
                        1,
                        1,
                        1,
                        &[(335984, "Blade Runner 2049", "2017", 40.0)],
                    ))
                } else if a.path.starts_with("/search/") {
                    Some(answer(MediaType::Show, 1, 0, 0, &[]))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Wonder%20Woman%201984").await;
        assert_eq!(card_ids(&body), ["m464052"], "{body}");
        assert_eq!(
            searches_asked(&f),
            [
                "movie Wonder Woman 1984 p1",
                "tv Wonder Woman 1984 p1",
                "movie Wonder Woman 1984 - p1",
                "tv Wonder Woman 1984 - p1",
            ]
        );
        let (_, body) = f.get("/ui/search?q=Blade%20Runner%202049").await;
        assert_eq!(card_ids(&body), ["m335984"], "{body}");
        assert_eq!(searches_asked(&f).len(), 6, "{:?}", searches_asked(&f));
    }

    /// What counts as a year after the words: four digits, alone or in round brackets, after at
    /// least one other word, from 1900 to five years past the request's own year.
    #[test]
    fn a_year_is_four_digits_after_a_word_from_1900_to_five_years_on() {
        // 7 December 2026.
        let now = 1_796_601_600;
        let year = |q: &str| crate::ui::title_search::year_search(q, now);
        assert_eq!(year("Family 2024"), Some(("Family".into(), "2024".into())));
        assert_eq!(year("Aval (2026)"), Some(("Aval".into(), "2026".into())));
        assert_eq!(
            year("The Lost  City 1900"),
            Some(("The Lost  City".into(), "1900".into()))
        );
        assert_eq!(year("Future 2031"), Some(("Future".into(), "2031".into())));
        for not in [
            "2024",
            "(2026)",
            "Family 1899",
            "Future 2032",
            "Blade Runner 2049",
            "Family 20245",
            "Family 202",
            "Family (2024",
            "Family [2024]",
            "Family2024",
            "Aval(2026)",
            "- 2024",
            "Family 2O24",
        ] {
            assert_eq!(year(not), None, "{not}");
        }
    }

    const AVAL_FOUND: &str = r#"{"movie_results":[{"id":1686046,"title":"Aval","original_title":"Aval",
        "release_date":"2026-01-30","poster_path":"/aval.jpg","overview":"A film.","popularity":0.19}],
        "person_results":[],"tv_results":[],"tv_episode_results":[],"tv_season_results":[]}"#;

    /// TMDB's find for an IMDB number: "Aval" for tt30334316, nothing for tt0000002.
    fn find(a: &Asked) -> Option<String> {
        match a.path.as_str() {
            "/find/tt30334316" => Some(AVAL_FOUND.to_string()),
            "/find/tt0000002" => Some(
                r#"{"movie_results":[],"person_results":[],"tv_results":[],"tv_episode_results":[]}"#
                    .to_string(),
            ),
            p if p.starts_with("/search/") => Some(answer(MediaType::Movie, 1, 0, 0, &[])),
            _ => None,
        }
    }

    /// An IMDB number, alone or in an address, shows the title TMDB's find gives for it, its card
    /// alone, from that one request: no text search is made.
    #[tokio::test]
    async fn an_imdb_number_or_an_address_that_holds_one_shows_its_title_alone() {
        for typed in [
            "tt30334316",
            "%20tt30334316%20",
            "https%3A%2F%2Fwww.imdb.com%2Ftitle%2Ftt30334316%2F%3Fref_%3Dfn_al_tt_1",
            "imdb.com%2Ftitle%2Ftt30334316",
            "https%3A%2F%2Fm.imdb.com%2Ftitle%2Ftt30334316%2Freviews",
        ] {
            let f = fixture(tmdb_answering(find).await).await;
            let (status, body) = f.get(&format!("/ui/search?q={typed}")).await;
            assert_eq!(status, StatusCode::OK, "{typed}");
            assert_eq!(card_ids(&body), ["m1686046"], "{typed}: {body}");
            assert!(body.contains("Aval") && body.contains("(2026)"), "{body}");
            assert!(body.contains("/ui/posters/w342/aval.jpg"), "{body}");
            assert_eq!(
                f.asked(),
                ["/find/tt30334316?api_key=k&external_source=imdb_id"],
                "{typed}"
            );
            assert!(!body.contains(MORE), "{body}");
            // The card's title record is written from the find's answer.
            let rec = f
                .store
                .get_title(MediaType::Movie, 1686046)
                .await
                .expect("a record");
            assert_eq!((rec.title.as_str(), rec.fetched_at), ("Aval", 0));
            assert_wording(&body);
        }
    }

    /// A number TMDB knows no title for says so, and no text search is made; a number of the
    /// wrong shape is searched for as text.
    #[tokio::test]
    async fn a_number_tmdb_does_not_know_says_so_and_a_malformed_one_is_searched_as_text() {
        let f = fixture(tmdb_answering(find).await).await;
        let (status, body) = f.get("/ui/search?q=tt0000002").await;
        assert_eq!(status, StatusCode::OK);
        // Finding 46: with the next step.
        assert!(
            body.contains(&format!(r#"<p class="dim">{NO_NUMBER_MATCH}</p>"#)),
            "{body}"
        );
        assert!(!body.contains(NO_MATCH), "{body}");
        assert_eq!(
            f.asked(),
            ["/find/tt0000002?api_key=k&external_source=imdb_id"]
        );
        assert_wording(&body);

        for typed in ["tt12a34", "TT30334316", "tt", "imdb.com%2Ftitle%2Ftt12x"] {
            let f = fixture(tmdb_answering(find).await).await;
            let (_, body) = f.get(&format!("/ui/search?q={typed}")).await;
            let words = urlencoding::decode(typed).unwrap().into_owned();
            assert_eq!(
                searches_asked(&f),
                [format!("movie {words} - p1"), format!("tv {words} - p1")],
                "{typed}"
            );
            assert!(
                body.contains(&format!(r#"<p class="dim">{NO_MATCH}</p>"#)),
                "{body}"
            );
        }
    }

    /// TMDB's find for the IMDB number of an episode and of a season: each row carries the id of
    /// its show (`show_id`), and TMDB's details of that show; tt9000103 is an episode of a show
    /// TMDB does not have.
    fn find_a_part(a: &Asked) -> Option<String> {
        let empty = r#""movie_results":[],"person_results":[],"tv_results":[]"#;
        match a.path.as_str() {
            "/find/tt9000101" => Some(format!(
                r#"{{{empty},"tv_season_results":[],"tv_episode_results":[{{"id":91001,
                "name":"The Night Bell","overview":"An episode.","media_type":"tv_episode",
                "air_date":"2019-03-04","episode_number":3,"episode_type":"standard",
                "season_number":2,"show_id":7001,"still_path":"/still.jpg",
                "vote_average":7.1,"vote_count":12}}]}}"#
            )),
            "/find/tt9000102" => Some(format!(
                r#"{{{empty},"tv_episode_results":[],"tv_season_results":[{{"id":92002,
                "name":"Season 2","overview":"","air_date":"2019-02-18","episode_count":8,
                "media_type":"tv_season","poster_path":"/season.jpg","season_number":2,
                "show_id":7001,"vote_average":0.0}}]}}"#
            )),
            "/find/tt9000103" => Some(format!(
                r#"{{{empty},"tv_season_results":[],"tv_episode_results":[{{"id":91003,
                "name":"Lost Episode","episode_number":1,"season_number":1,"show_id":7404}}]}}"#
            )),
            "/tv/7001" => Some(
                r#"{"id":7001,"name":"Lantern Street","original_name":"Lantern Street",
                "first_air_date":"2018-09-10","poster_path":"/lantern.jpg",
                "overview":"A street of lamplighters.","popularity":3.2,"status":"Ended"}"#
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Finding 46: the IMDB number of an episode or of a season finds its show, whose card stands
    /// alone as for the show's own number, from TMDB's find and one read of the show; an episode
    /// of a show TMDB does not have finds nothing.
    #[tokio::test]
    async fn the_number_of_an_episode_or_a_season_finds_its_show() {
        for (number, what) in [("tt9000101", "an episode"), ("tt9000102", "a season")] {
            let f = fixture(tmdb_answering(find_a_part).await).await;
            let (status, body) = f.get(&format!("/ui/search?q={number}")).await;
            assert_eq!(status, StatusCode::OK, "{what}");
            assert_eq!(card_ids(&body), ["s7001"], "{what}: {body}");
            assert!(
                body.contains("Lantern Street") && body.contains("(2018)"),
                "{body}"
            );
            assert!(body.contains("/ui/posters/w342/lantern.jpg"), "{body}");
            assert_eq!(
                f.asked(),
                [
                    format!("/find/{number}?api_key=k&external_source=imdb_id"),
                    "/tv/7001?api_key=k".to_string(),
                ],
                "{what}"
            );
            assert!(!body.contains(MORE), "{body}");
            let rec = f.store.get_title(MediaType::Show, 7001).await.unwrap();
            assert_eq!((rec.title.as_str(), rec.fetched_at), ("Lantern Street", 0));
            assert_wording(&body);
        }
        let f = fixture(tmdb_answering(find_a_part).await).await;
        let (_, body) = f.get("/ui/search?q=tt9000103").await;
        assert!(
            body.contains(&format!(r#"<p class="dim">{NO_NUMBER_MATCH}</p>"#)),
            "{body}"
        );
        assert!(card_ids(&body).is_empty(), "{body}");
    }

    /// A find TMDB does not answer is a search with no answer.
    #[tokio::test]
    async fn a_find_tmdb_does_not_answer_shows_the_message() {
        let f = fixture(tmdb_answering(|_| None).await).await;
        let (_, body) = f.get("/ui/search?q=tt30334316").await;
        assert!(
            body.contains(&format!(r#"<p class="problem">{NO_ANSWER}</p>"#)),
            "{body}"
        );
        assert_eq!(f.asked().len(), 1);
    }

    /// TMDB's search for "family": 3,004 films on 151 pages and 2,500 shows on 125.
    fn family(a: &Asked) -> Option<String> {
        if a.is(MediaType::Movie, "family", None) {
            let first = 1000 * u64::from(a.page);
            return Some(page_of(
                MediaType::Movie,
                a.page,
                151,
                3004,
                &rows(first, 20, "Family"),
            ));
        }
        if a.is(MediaType::Show, "family", None) {
            let first = 1000 * u64::from(a.page) + 500;
            return Some(page_of(
                MediaType::Show,
                a.page,
                125,
                2500,
                &rows(first, 20, "Family Show"),
            ));
        }
        None
    }

    /// `pages` in the address is how many of TMDB's pages of each search the page reads, from 1 to
    /// 5, and 1 when it is out of range or no number. It reads no page past those.
    #[tokio::test]
    async fn pages_says_how_many_of_tmdbs_pages_each_search_reads() {
        for (pages, read, cards) in [
            ("1", 1, 40),
            ("3", 3, 120),
            ("5", 5, 200),
            ("0", 1, 40),
            ("6", 1, 40),
            ("two", 1, 40),
            ("", 1, 40),
        ] {
            let f = fixture(tmdb_answering(family).await).await;
            let (status, body) = f.get(&format!("/ui/search?q=family&pages={pages}")).await;
            assert_eq!(status, StatusCode::OK, "{pages}");
            assert_eq!(card_ids(&body).len(), cards, "{pages}");
            let mut want: Vec<String> = (1..=read)
                .flat_map(|p| [format!("movie family - p{p}"), format!("tv family - p{p}")])
                .collect();
            let mut asked = searches_asked(&f);
            asked.sort();
            want.sort();
            assert_eq!(asked, want, "{pages}");
        }
    }

    /// A search reads no page TMDB does not have, and with every page read there is no more.
    #[tokio::test]
    async fn a_search_reads_only_the_pages_tmdb_has() {
        let f = fixture(
            tmdb_answering(|a| {
                if a.is(MediaType::Movie, "few", None) {
                    Some(page_of(
                        MediaType::Movie,
                        a.page,
                        2,
                        25,
                        &rows(
                            100 * u64::from(a.page),
                            if a.page == 1 { 20 } else { 5 },
                            "Few",
                        ),
                    ))
                } else if a.is(MediaType::Show, "few", None) {
                    Some(page_of(MediaType::Show, 1, 1, 3, &rows(501, 3, "Few Show")))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=few&pages=5").await;
        let mut asked = searches_asked(&f);
        asked.sort();
        assert_eq!(asked, ["movie few - p1", "movie few - p2", "tv few - p1"]);
        assert_eq!(card_ids(&body).len(), 28);
        assert!(!body.contains(MORE), "{body}");
        assert!(!body.contains("Showing"), "{body}");
    }

    /// While TMDB has a further page and fewer than five are read, "More results" stands under the
    /// list, after one line that counts the cards against TMDB's totals, and leads to the same
    /// search with one page more, landing on the last title the view shows already, after which
    /// the new ones will stand.
    #[tokio::test]
    async fn more_results_leads_to_one_page_more_at_the_last_title_already_shown() {
        let f = fixture(tmdb_answering(family).await).await;
        let (_, body) = f.get("/ui/search?q=family").await;
        let more = concat!(
            r#"<div class="search-more"><p class="count">Showing 40 of 5,504 titles that match.</p>"#,
            r#"<p class="alone"><a href="/ui/search?q=family&amp;pages=2#card-s-1519" data-busy="Searching…">More results</a></p></div>"#,
        );
        assert!(body.contains(more), "{body}");
        assert_eq!(card_ids(&body).last().map(String::as_str), Some("s1519"));
        // Under the list.
        assert!(body.find("titles grid").unwrap() < body.find(more).unwrap());
        assert_wording(&body);
        let (_, body) = f.get("/ui/search?q=family&pages=4").await;
        assert!(
            body.contains(r#"Showing 160 of 5,504 titles that match.</p><p class="alone"><a href="/ui/search?q=family&amp;pages=5#card-s-4519" data-busy="Searching…">More results</a>"#),
            "{body}"
        );
        // In the view with one page more, the new titles follow that card.
        let (_, more) = f.get("/ui/search?q=family&pages=5").await;
        let ids = card_ids(&more);
        let at = ids.iter().position(|id| id == "s4519").unwrap();
        assert_eq!(&ids[at + 1..at + 3], ["m5000", "s5500"], "{ids:?}");
        // Five pages read and more remain: no link, and the count says so.
        let (_, body) = f.get("/ui/search?q=family&pages=5").await;
        assert!(!body.contains(MORE), "{body}");
        assert!(
            body.contains(r#"<div class="search-more"><p class="count">Showing the first 200 of 5,504 titles that match. Add the year to narrow the search.</p></div>"#),
            "{body}"
        );
        assert_wording(&body);
    }

    /// A query with a year says only how much was shown when five pages leave more, since the year
    /// is there already; the count is of both searches' totals.
    #[tokio::test]
    async fn the_count_of_a_search_with_a_year_gives_no_advice_to_add_one() {
        let f = fixture(
            tmdb_answering(|a| {
                let total = if a.year.is_some() {
                    (8, 146)
                } else {
                    (151, 3004)
                };
                let kind = if a.path == "/search/movie" {
                    MediaType::Movie
                } else {
                    MediaType::Show
                };
                let first = 1000 * u64::from(a.page)
                    + if a.year.is_some() { 0 } else { 500 }
                    + if kind == MediaType::Show { 100_000 } else { 0 };
                Some(page_of(
                    kind,
                    a.page,
                    total.0,
                    total.1,
                    &rows(first, 20, "Family"),
                ))
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Family%202024&pages=5").await;
        assert!(
            body.contains(
                r#"<p class="count">Showing the first 400 of 6,300 titles that match.</p>"#
            ),
            "{body}"
        );
        let (_, body) = f.get("/ui/search?q=Family%202024").await;
        assert!(
            body.contains(r#"<p class="count">Showing 80 of 6,300 titles that match.</p>"#),
            "{body}"
        );
    }

    /// TMDB can give one title on two pages when its order shifts between the requests: it is shown
    /// once, at its first place, so no two cards share an id. "More results" names the last card
    /// drawn.
    #[tokio::test]
    async fn a_title_on_two_pages_is_shown_once() {
        let f = fixture(
            tmdb_answering(|a| {
                if a.is(MediaType::Movie, "shift", None) {
                    // Page 2 begins with the last film of page 1, and page 3 with the last of page 2.
                    let first = 19 * u64::from(a.page) - 18;
                    Some(page_of(
                        MediaType::Movie,
                        a.page,
                        9,
                        180,
                        &rows(first, 20, "Shift"),
                    ))
                } else if a.is(MediaType::Show, "shift", None) {
                    Some(answer(MediaType::Show, 1, 0, 0, &[]))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=shift&pages=2").await;
        let ids = card_ids(&body);
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        assert_eq!(ids.len(), 39, "{ids:?}");
        assert_eq!(body.matches(r#"id="card-m-20""#).count(), 1, "{body}");
        assert!(
            body.contains(r#"href="/ui/search?q=shift&amp;pages=3#card-m-39" data-busy="Searching…">More results</a>"#),
            "{body}"
        );
    }

    /// The view asks for no page past those it shows, so a next page TMDB would not answer does
    /// not touch it, and "More results" names its last card. When a later page the view asks for
    /// cannot be read, the view keeps what it read (finding 47): it is drawn as the view of the
    /// pages every search answered whole, with a line above the count that says TMDB gave no
    /// answer for more, and "More results" asks again.
    #[tokio::test]
    async fn no_page_past_the_view_is_asked_for_and_a_later_page_tmdb_does_not_answer_falls_back() {
        let f = fixture(
            tmdb_answering(|a| match a.page {
                1 | 2 => family(a),
                _ => None,
            })
            .await,
        )
        .await;
        let (_, two) = f.get("/ui/search?q=family&pages=2").await;
        assert!(
            two.contains(
                r#"<a href="/ui/search?q=family&amp;pages=3#card-s-2519" data-busy="Searching…">More results</a>"#
            ),
            "{two}"
        );
        assert_eq!(searches_asked(&f).len(), 4, "{:?}", f.asked());
        let (status, body) = f.get("/ui/search?q=family&pages=3").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(card_ids(&body), card_ids(&two));
        assert!(
            body.contains(concat!(
                r#"<div class="search-more"><p class="problem">Search got no answer from TMDB for more results. Try again in a minute.</p>"#,
                r#"<p class="count">Showing 80 of 5,504 titles that match.</p>"#,
                r#"<p class="alone"><a href="/ui/search?q=family&amp;pages=3&amp;again=1#card-s-2519" data-busy="Searching…">More results</a></p></div>"#,
            )),
            "{body}"
        );
        assert!(!body.contains(NO_ANSWER), "{body}");
        assert_wording(&body);
    }

    /// The family search of [`family`], whose pages are met as `meet` says by the kind and the
    /// page asked for, every other request answered as [`family`] answers it.
    fn family_but(
        meet: impl Fn(&MediaType, u32) -> Option<Meets> + Send + Sync + 'static,
    ) -> impl Fn(&Asked) -> Meets + Send + Sync + 'static {
        move |a| {
            let kind = if a.path == "/search/tv" {
                MediaType::Show
            } else {
                MediaType::Movie
            };
            meet(&kind, a.page).unwrap_or_else(|| match family_years(a) {
                Some(body) => Meets::Answers(body),
                None => Meets::Refuses,
            })
        }
    }

    /// [`family`], and for "Family 2024" the year search of [`family_2024`] with eight pages of
    /// films and two of shows, the text search of the words as typed one page of each.
    fn family_years(a: &Asked) -> Option<String> {
        family(a).or_else(|| family_2024(a))
    }

    /// The marked line the view draws above its count when it fell back (finding 47).
    const FELL_BACK: &str = r#"<p class="problem">Search got no answer from TMDB for more results. Try again in a minute.</p>"#;

    /// Finding 47: a view of several pages keeps what it could read. It falls back to the most
    /// pages every search answered whole, whether a later page failed for one search or for both,
    /// and a search with fewer pages than that answered whole whatever was asked: it is drawn as
    /// the view of that many pages, with the line above the count, and "More results" leads to
    /// one page more than it drew.
    #[tokio::test]
    async fn a_view_whose_later_pages_fail_falls_back_to_the_pages_every_search_answered_whole() {
        // The films' second page is refused: one page is whole.
        let f = fixture(
            tmdb_or_held(family_but(|kind, page| {
                (*kind == MediaType::Movie && page == 2).then_some(Meets::Refuses)
            }))
            .await,
        )
        .await;
        let (_, fell) = f.get("/ui/search?q=family&pages=2").await;
        let healthy = fixture(tmdb_answering(family_years).await).await;
        let (_, one) = healthy.get("/ui/search?q=family").await;
        assert_eq!(card_ids(&fell), card_ids(&one));
        // "More results" asks for the view's own address again, so it carries `again`, which makes
        // it another address than the page's, and a browser asks for it rather than scroll to its
        // card; the view reached so leads to it without `again`.
        assert!(
            fell.contains(&format!(
                r#"{FELL_BACK}<p class="count">Showing 40 of 5,504 titles that match.</p><p class="alone"><a href="/ui/search?q=family&amp;pages=2&amp;again=1#card-s-1519" data-busy="Searching…">More results</a></p></div>"#
            )),
            "{fell}"
        );
        let (_, again) = f.get("/ui/search?q=family&pages=2&again=1").await;
        assert_eq!(card_ids(&again), card_ids(&one));
        assert!(
            again.contains(&format!(
                r#"{FELL_BACK}<p class="count">Showing 40 of 5,504 titles that match.</p><p class="alone"><a href="/ui/search?q=family&amp;pages=2#card-s-1519" data-busy="Searching…">More results</a></p></div>"#
            )),
            "{again}"
        );

        // The third page of both films and shows of both searches of a year is refused: two pages
        // are whole, and the year search's shows, which have two, answered whole.
        let f = fixture(
            tmdb_or_held(family_but(|_, page| (page == 3).then_some(Meets::Refuses))).await,
        )
        .await;
        let (_, fell) = f.get("/ui/search?q=Family%202024&pages=3").await;
        let (_, two) = healthy.get("/ui/search?q=Family%202024&pages=2").await;
        assert_eq!(card_ids(&fell), card_ids(&two));
        let more = two
            .split(r#"<div class="search-more">"#)
            .nth(1)
            .and_then(|rest| rest.split("</div>").next())
            .expect("the view of two pages has more");
        assert!(more.contains("pages=3#card-"), "{more}");
        let more = more.replace("pages=3#card-", "pages=3&amp;again=1#card-");
        assert!(
            fell.contains(&format!(
                r#"<div class="search-more">{FELL_BACK}{more}</div>"#
            )),
            "{fell}"
        );

        // With four pages asked for, the search for "family", which has no year, answers its
        // films' first, second and fourth pages but not their third, and every page of its shows:
        // two pages are whole.
        let f = fixture(
            tmdb_or_held(family_but(|kind, page| {
                (*kind == MediaType::Movie && page == 3).then_some(Meets::Refuses)
            }))
            .await,
        )
        .await;
        let (_, fell) = f.get("/ui/search?q=family&pages=4").await;
        let (_, two) = healthy.get("/ui/search?q=family&pages=2").await;
        assert_eq!(card_ids(&fell), card_ids(&two));
        assert!(
            fell.contains(r#"<a href="/ui/search?q=family&amp;pages=3#card-s-2519" data-busy="Searching…">More results</a>"#),
            "{fell}"
        );
        assert!(fell.contains(FELL_BACK), "{fell}");
        assert_wording(&fell);
    }

    /// "Big 2020": the year search, "Big" in 2020, and the text search, "Big 2020", each have six
    /// pages of 20 films and of 20 shows, every title its own id.
    fn both_have_more(a: &Asked) -> Option<String> {
        let kind = if a.path == "/search/tv" {
            MediaType::Show
        } else {
            MediaType::Movie
        };
        let year = a.is(kind.clone(), "Big", Some("2020"));
        if !year && !a.is(kind.clone(), "Big 2020", None) {
            return None;
        }
        let first = 1000 * u64::from(a.page)
            + if year { 0 } else { 500 }
            + if kind == MediaType::Show { 100_000 } else { 0 };
        Some(page_of(kind, a.page, 6, 120, &rows(first, 20, "Big")))
    }

    /// Fix round 1 of task 13, M-5: with a year in the query both searches have later pages. When
    /// a later page fails for both searches, the third of four for the year search and the fourth
    /// for the text search, and when the second of three fails for the text search only while the
    /// year search answers every page, the view falls back to the most pages every search
    /// answered whole (`Found::drawn`), the fewer of the two in the first case, and is drawn as
    /// the healthy view of that many pages, with the line above the count and a link to one page
    /// more than it drew.
    #[tokio::test]
    async fn with_a_year_the_view_falls_back_when_either_search_loses_a_later_page() {
        let healthy = fixture(tmdb_answering(both_have_more).await).await;
        let searches = super::searches_of("Big 2020", crate::now_unix_secs());
        assert_eq!(searches.len(), 2);
        let cases: [(&str, u32, u32, &str); 2] = [
            ("both", 4, 2, "pages=3#card-"),
            ("text", 3, 1, "pages=2#card-"),
        ];
        for (fails, pages, drawn, link) in cases {
            let tmdb = tmdb_or_held(move |a| {
                let lost = match (fails, a.year.is_some()) {
                    ("both", true) => a.page == 3,
                    ("both", false) => a.page == 4,
                    (_, year) => !year && a.page == 2,
                };
                match both_have_more(a) {
                    Some(_) if lost => Meets::Refuses,
                    Some(body) => Meets::Answers(body),
                    None => Meets::Refuses,
                }
            })
            .await;
            let client = TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap();
            let found = super::read_searches(&client, &searches, pages, Duration::from_secs(15))
                .await
                .expect("every first page answered");
            assert_eq!(found.drawn, drawn, "{fails}");
            let f = fixture(tmdb).await;
            let (_, fell) = f
                .get(&format!("/ui/search?q=Big%202020&pages={pages}"))
                .await;
            let (_, whole) = healthy
                .get(&format!("/ui/search?q=Big%202020&pages={drawn}"))
                .await;
            assert_eq!(card_ids(&fell), card_ids(&whole), "{fails}");
            assert!(fell.contains(FELL_BACK), "{fails}: {fell}");
            assert!(
                fell.contains(&format!(r#"<a href="/ui/search?q=Big+2020&amp;{link}"#)),
                "{fails}: {fell}"
            );
        }
    }

    /// Finding 47: when page 1 of any search is not answered, the view has nothing whole to show,
    /// and says that the search got no answer, as before.
    #[tokio::test]
    async fn a_first_page_tmdb_does_not_answer_fails_the_view_of_a_search_with_a_year() {
        let f = fixture(
            tmdb_or_held(family_but(|kind, page| {
                (*kind == MediaType::Show && page == 1).then_some(Meets::Refuses)
            }))
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Family%202024&pages=2").await;
        assert!(
            body.contains(&format!(r#"<p class="problem">{NO_ANSWER}</p>"#)),
            "{body}"
        );
        assert!(card_ids(&body).is_empty(), "{body}");
        assert!(!body.contains("search-more"), "{body}");
    }

    /// Finding 47: a card's way back from a view that fell back carries the pages the address
    /// asked for, so a change made from it comes back to a view that asks TMDB again for all of
    /// them.
    #[tokio::test]
    async fn the_way_back_from_a_view_that_fell_back_carries_the_pages_asked_for() {
        let f = fixture(
            tmdb_or_held(family_but(|_, page| (page == 2).then_some(Meets::Refuses))).await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=family&pages=2").await;
        assert!(body.contains(FELL_BACK), "{body}");
        assert!(
            body.contains(r#"name="back" value="/ui/search?q=family&amp;pages=2#card-m-1000""#),
            "{body}"
        );
    }

    /// Finding 47: a page waits for TMDB no longer than its bound. A search, one with a year, and
    /// the find for an IMDB number that TMDB does not answer all say that the search got no answer
    /// once the bound has run out, well before the client's own timeout, and write no record.
    #[tokio::test]
    async fn a_search_or_a_find_tmdb_does_not_answer_gives_up_at_the_bound() {
        let wait = Duration::from_millis(300);
        for query in ["hit", "hit%202024", "tt30334316"] {
            let f = fixture_waiting(tmdb_or_held(|_| Meets::Holds).await, wait).await;
            let (status, body, took) = f.get_in_time(&format!("/ui/search?q={query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert!(
                body.contains(&format!(r#"<p class="problem">{NO_ANSWER}</p>"#)),
                "{query}: {body}"
            );
            assert!(took >= wait, "{query}: {took:?}");
            assert!(f.store.all_titles().await.is_empty(), "{query}");
            assert!(!f.asked().is_empty(), "{query}: TMDB was asked");
        }
    }

    /// Finding 47: the find for the number of an episode and the read of its show share the bound,
    /// so a show TMDB does not answer for gives up as a find does.
    #[tokio::test]
    async fn the_find_and_the_read_of_its_show_share_the_bound() {
        let f = fixture_waiting(
            tmdb_or_held(|a| match find_a_part(a) {
                Some(body) if a.path.starts_with("/find/") => Meets::Answers(body),
                _ => Meets::Holds,
            })
            .await,
            Duration::from_millis(300),
        )
        .await;
        let (_, body, _) = f.get_in_time("/ui/search?q=tt9000101").await;
        assert!(
            body.contains(&format!(r#"<p class="problem">{NO_ANSWER}</p>"#)),
            "{body}"
        );
        assert_eq!(
            f.asked(),
            [
                "/find/tt9000101?api_key=k&external_source=imdb_id",
                "/tv/7001?api_key=k"
            ]
        );
    }

    /// Finding 47: when the bound runs out after the first pages came, and a later page has not,
    /// the view keeps what came, as when a later page fails.
    #[tokio::test]
    async fn a_view_whose_later_pages_do_not_come_by_the_bound_keeps_what_came() {
        let f = fixture_waiting(
            tmdb_or_held(family_but(|_, page| (page == 2).then_some(Meets::Holds))).await,
            Duration::from_secs(2),
        )
        .await;
        let (status, fell, took) = f.get_in_time("/ui/search?q=family&pages=2").await;
        assert_eq!(status, StatusCode::OK);
        assert!(took >= Duration::from_secs(2), "{took:?}");
        let healthy = fixture(tmdb_answering(family_years).await).await;
        let (_, one) = healthy.get("/ui/search?q=family").await;
        assert_eq!(card_ids(&fell), card_ids(&one));
        assert!(
            fell.contains(&format!(
                r#"{FELL_BACK}<p class="count">Showing 40 of 5,504 titles that match.</p>"#
            )),
            "{fell}"
        );
    }

    /// Five pages of four searches are twenty requests, through the client's own pacing, and a
    /// view at five pages reads no sixth.
    #[tokio::test]
    async fn five_pages_of_a_search_with_a_year_are_twenty_requests() {
        let f = fixture(
            tmdb_answering(|a| {
                let kind = if a.path == "/search/movie" {
                    MediaType::Movie
                } else {
                    MediaType::Show
                };
                let first = 1000 * u64::from(a.page)
                    + if a.year.is_some() { 0 } else { 500 }
                    + if kind == MediaType::Show { 100_000 } else { 0 };
                Some(page_of(kind, a.page, 151, 3004, &rows(first, 20, "Family")))
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Family%202024&pages=5").await;
        assert_eq!(card_ids(&body).len(), 400);
        let asked = searches_asked(&f);
        assert_eq!(asked.len(), 20, "{asked:?}");
        assert!(asked.iter().all(|a| !a.ends_with(" p6")), "{asked:?}");
    }

    /// A card's way back carries `pages` as it carries the query, so that a change to a list comes
    /// back to the same list, at the card; a first page carries none.
    #[tokio::test]
    async fn the_way_back_carries_the_pages_and_a_query_that_needs_escaping() {
        let q = "a b&c\"d#e";
        let encoded: String = form_urlencoded::byte_serialize(q.as_bytes()).collect();
        let f = fixture(
            tmdb_answering(move |a| {
                if a.is(MediaType::Movie, q, None) {
                    let first = 100 * u64::from(a.page);
                    Some(page_of(
                        MediaType::Movie,
                        a.page,
                        4,
                        80,
                        &rows(first, 20, "Film"),
                    ))
                } else if a.is(MediaType::Show, q, None) {
                    Some(answer(MediaType::Show, 1, 0, 0, &[]))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let (_, body) = f.get(&format!("/ui/search?q={encoded}&pages=3")).await;
        let marker = r#"name="back" value=""#;
        let at = body.find(marker).expect("a back field") + marker.len();
        let back = &body[at..at + body[at..].find('"').unwrap()];
        assert_eq!(
            back,
            format!("/ui/search?q={encoded}&amp;pages=3#card-m-100")
        );
        let back = back.replace("&amp;", "&");
        assert_eq!(crate::ui::http::safe_back(Some(&back), "/x"), back);
        // Followed as a browser does, without its fragment, it is the same view.
        let (search, _) = back.split_once('#').unwrap();
        let (status, again) = f.get(search).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(card_ids(&again), card_ids(&body));
        assert!(again.contains(r#"value="a b&amp;c&quot;d#e""#), "{again}");
        // "More results" carries the query the same way.
        assert!(
            body.contains(&format!(
                r#"href="/ui/search?q={encoded}&amp;pages=4#card-m-319" data-busy="Searching…">More results</a>"#
            )),
            "{body}"
        );
        let (_, first) = f.get(&format!("/ui/search?q={encoded}")).await;
        assert!(
            first.contains(&format!(
                r#"name="back" value="/ui/search?q={encoded}#card-m-100""#
            )),
            "{first}"
        );
    }

    /// Under the box, a hint in the size and colour hints have says that a year narrows the
    /// search, and the box names it as its description.
    #[tokio::test]
    async fn the_hint_under_the_box_says_a_year_narrows_the_search() {
        let film = r#"{"results":[{"id":10,"title":"Film Hit","release_date":"2011-05-01"}]}"#;
        let f = fixture(fake_tmdb(Some(film), Some(SHOW)).await).await;
        for path in ["/ui/search", "/ui/search?q=hit"] {
            let (_, body) = f.get(path).await;
            assert!(
                body.contains(r#"<input id="q" type="search" name="q" value=""#)
                    && body.contains(r#"maxlength="100" aria-describedby="q-hint" autofocus>"#),
                "{body}"
            );
            assert!(
                body.contains(concat!(
                    r#"<button class="primary" type="submit">Search</button>"#,
                    r#"<p class="hint" id="q-hint">A year after the title narrows the search: Dune 2021.</p></form>"#
                )),
                "{body}"
            );
            assert_wording(&body);
        }
    }

    /// A search page the address points into lands on a card, so its box does not take focus,
    /// which in WebKit can win over the scroll to the card: "More results" (`pages` past the
    /// first, and `again`) and the landing after a list change (`did` and `title`). A plain
    /// search, and the page with nothing searched for, focus the box. The box keeps its words.
    #[tokio::test]
    async fn a_search_the_address_points_into_leaves_its_box_unfocused() {
        let film = r#"{"results":[{"id":10,"title":"Film Hit","release_date":"2011-05-01"}]}"#;
        let f = fixture(fake_tmdb(Some(film), Some(SHOW)).await).await;
        let box_at_rest = r#"maxlength="100" aria-describedby="q-hint">"#;
        let box_focused = r#"maxlength="100" aria-describedby="q-hint" autofocus>"#;
        for path in ["/ui/search", "/ui/search?q=hit", "/ui/search?q=hit&pages=1"] {
            let (_, body) = f.get(path).await;
            assert!(body.contains(box_focused), "{path}: {body}");
        }
        for (path, words) in [
            ("/ui/search?q=hit&pages=2", "hit"),
            ("/ui/search?q=hit&pages=3&again=1", "hit"),
            ("/ui/search?q=hit&again=1", "hit"),
            ("/ui/search?q=hit&did=added&title=m.10", "hit"),
            ("/ui/search?q=hit&pages=2&did=removed&title=m.10", "hit"),
            ("/ui/search?did=added&title=m.10", ""),
            ("/ui/search?q=hit&card=1", "hit"),
            ("/ui/search?card=1", ""),
        ] {
            let (status, body) = f.get(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(body.contains(box_at_rest), "{path}: {body}");
            assert!(!body.contains("autofocus"), "{path}: {body}");
            assert!(
                body.contains(&format!(
                    r#"<input id="q" type="search" name="q" value="{words}""#
                )),
                "{path}: {body}"
            );
        }
    }

    /// `card=1`, which a way back to the page at a card carries when nothing else in it says so,
    /// changes nothing on the page but the box's focus: not the notice, the pages read, "More
    /// results", a card's way back or the form's fields, which are all a search as the person types
    /// writes to the address.
    #[tokio::test]
    async fn the_field_that_says_the_address_points_at_a_card_changes_only_the_focus() {
        let f = fixture(
            tmdb_answering(|a| {
                if a.is(MediaType::Movie, "hit", None) {
                    Some(page_of(
                        MediaType::Movie,
                        a.page,
                        3,
                        60,
                        &rows(100 * u64::from(a.page), 20, "Film"),
                    ))
                } else if a.is(MediaType::Show, "hit", None) {
                    Some(answer(MediaType::Show, 1, 0, 0, &[]))
                } else {
                    None
                }
            })
            .await,
        )
        .await;
        let focused = r#" autofocus>"#;
        for plain in [
            "/ui/search?q=hit",
            "/ui/search?q=hit&pages=2",
            "/ui/search?q=hit&did=added&title=m.101",
            "/ui/search",
        ] {
            let (_, want) = f.get(plain).await;
            let with = if plain.contains('?') {
                format!("{plain}&card=1")
            } else {
                format!("{plain}?card=1")
            };
            let (status, got) = f.get(&with).await;
            assert_eq!(status, StatusCode::OK, "{with}");
            assert!(!got.contains("autofocus"), "{with}: {got}");
            assert!(!got.contains("card=1"), "{with}: {got}");
            assert_eq!(got, want.replace(focused, ">"), "{with}");
        }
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
    /// What the page says when every search of a query with no year answered with nothing.
    const NO_MATCH: &str =
        "Nothing matches that. Check the spelling, or try the title in its original language.";
    /// What the page says when every search of a query that ends in a year answered with nothing
    /// (finding 46).
    const NO_MATCH_WITH_YEAR: &str =
        "Nothing matches that. Try it without the year, or in its original language.";
    /// What the page says when TMDB knows no title for an IMDB number (finding 46).
    const NO_NUMBER_MATCH: &str = "Nothing matches that number. Try the title's name.";

    /// Finding 46: nothing found says what can help. A query with no year is asked to be checked
    /// for its spelling, or tried in the title's original language; one that ends in a year, which
    /// the year search already narrows, to be tried without the year. "Blade Runner 2049" ends in
    /// no year the page takes, so it gets the sentence of a query with none.
    #[tokio::test]
    async fn nothing_found_says_what_can_help_by_whether_the_query_ends_in_a_year() {
        let empty = r#"{"results":[]}"#;
        let f = fixture(fake_tmdb(Some(empty), Some(empty)).await).await;
        for (query, said) in [
            ("zzz", NO_MATCH),
            ("Blade%20Runner%202049", NO_MATCH),
            ("zzz%202024", NO_MATCH_WITH_YEAR),
            ("zzz%20%282024%29", NO_MATCH_WITH_YEAR),
        ] {
            let (status, body) = f.get(&format!("/ui/search?q={query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert!(
                body.contains(&format!(r#"<p class="dim">{said}</p>"#)),
                "{query}: {body}"
            );
            assert!(!body.contains(NO_ANSWER), "{body}");
            assert_wording(&body);
        }
    }

    /// The results region of a page that searched for nothing: there, and empty, with no sentence.
    const EMPTY_REGION: &str = r#"<div id="results"></div>"#;
    /// The line that only announces, empty as the page draws it: `app.js` puts a region's
    /// sentence in it once a search made as the person types is drawn.
    const SAID_LINE: &str = r#"<p class="said" id="results-said" aria-live="polite"></p>"#;

    /// The Search page's form searches as the person types, and names the region it fills; no
    /// other form of the page does, a card's add, keep and remove among them.
    #[tokio::test]
    async fn only_the_search_form_searches_as_the_person_types() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        let sam = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Sam")
            .unwrap();
        title(&f.store, MediaType::Movie, 10, "Movie Hit", None).await;
        list(&f.store, &sam, MediaType::Movie, 10, false).await;
        for path in ["/ui/search", "/ui/search?q=hit"] {
            let (_, body) = f.get(path).await;
            assert!(
                body.contains(concat!(
                    r#"<form method="get" action="/ui/search" data-live="results" role="search" "#,
                    r#"class="search" data-busy="Searching…">"#
                )),
                "{path}: {body}"
            );
            assert_eq!(body.matches("data-live").count(), 1, "{path}: {body}");
        }
        let (_, body) = f.get("/ui/search?q=hit").await;
        for other in [r#"action="/ui/list/add""#, r#"action="/ui/list/remove""#] {
            assert!(body.contains(other), "{other} in {body}");
        }
    }

    /// Every load of the page draws the results region and the line that announces, the line
    /// always empty; with nothing searched for the region is empty too, and with results it holds
    /// them and says how many it shows.
    #[tokio::test]
    async fn the_page_draws_its_results_region_and_an_empty_line_that_announces() {
        let f = fixture(fake_tmdb(Some(MOVIE), Some(SHOW)).await).await;
        for path in [
            "/ui/search",
            "/ui/search?q=",
            "/ui/search?q=%20%20",
            "/ui/search?did=added&title=m.10",
        ] {
            let (status, body) = f.get(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(body.contains(EMPTY_REGION), "{path}: {body}");
            assert!(body.contains(SAID_LINE), "{path}: {body}");
            assert_eq!(body.matches(r#"id="results""#).count(), 1, "{body}");
            assert_wording(&body);
        }
        let (_, body) = f.get("/ui/search?q=hit").await;
        let at = body
            .find(r#"<div id="results" data-said="2 results."><div class="toolbar">"#)
            .expect(&body);
        assert!(body[at..].contains("Movie Hit"), "{body}");
        assert!(body.contains(SAID_LINE), "{body}");
        assert_eq!(body.matches(r#"id="results""#).count(), 1, "{body}");
    }

    /// The region's sentence for a screen reader counts the cards it draws: "1 result." for one,
    /// and "12 results." for twelve.
    #[tokio::test]
    async fn the_results_region_says_how_many_titles_it_shows() {
        for (films, shows, said) in [(1, 0, "1 result."), (7, 5, "12 results.")] {
            let f = fixture(
                tmdb_answering(move |a| {
                    if a.is(MediaType::Movie, "even", None) {
                        Some(page_of(
                            MediaType::Movie,
                            1,
                            1,
                            films,
                            &rows(1, films, "Film"),
                        ))
                    } else if a.is(MediaType::Show, "even", None) {
                        Some(page_of(
                            MediaType::Show,
                            1,
                            1,
                            shows,
                            &rows(11, shows, "Show"),
                        ))
                    } else {
                        None
                    }
                })
                .await,
            )
            .await;
            let (_, body) = f.get("/ui/search?q=even").await;
            assert_eq!(card_ids(&body).len() as u64, films + shows, "{body}");
            assert!(
                body.contains(&format!(r#"<div id="results" data-said="{said}">"#)),
                "{said}: {body}"
            );
            assert_wording(&body);
        }
    }

    /// Where the results are a sentence in place of a list, the region's sentence for a screen
    /// reader is that sentence: what helps when nothing matches, and TMDB's silence.
    #[tokio::test]
    async fn a_region_that_holds_a_sentence_in_place_of_titles_says_that_sentence() {
        let empty = r#"{"results":[]}"#;
        let f = fixture(fake_tmdb(Some(empty), Some(empty)).await).await;
        for (query, said) in [("zzz", NO_MATCH), ("zzz%202024", NO_MATCH_WITH_YEAR)] {
            let (_, body) = f.get(&format!("/ui/search?q={query}")).await;
            assert!(
                body.contains(&format!(
                    r#"<div id="results" data-said="{said}"><p class="dim">{said}</p></div>"#
                )),
                "{query}: {body}"
            );
            assert_wording(&body);
        }
        let f = fixture(tmdb_answering(find).await).await;
        let (_, body) = f.get("/ui/search?q=tt0000002").await;
        assert!(
            body.contains(&format!(r#"data-said="{NO_NUMBER_MATCH}"><p class="dim">"#)),
            "{body}"
        );
        let f = fixture(fake_tmdb(None, None).await).await;
        let (_, body) = f.get("/ui/search?q=hit").await;
        assert!(
            body.contains(&format!(
                r#"<div id="results" data-said="{NO_ANSWER}"><p class="problem">{NO_ANSWER}</p></div>"#
            )),
            "{body}"
        );
        assert_wording(&body);
    }

    /// The films TMDB finds for any words, two of them, and its three shows.
    const FILMS: [(u64, &str, &str, f64); 2] = [
        (11, "Cairo Station", "1958", 4.0),
        (12, "Cairo Conspiracy", "2022", 3.0),
    ];
    const SHOWS: [(u64, &str, &str, f64); 3] = [
        (21, "Cairo Nights", "2010", 4.0),
        (22, "Cairo Class", "2021", 3.0),
        (23, "Cairo Days", "2012", 2.0),
    ];

    /// TMDB's answer to a search for collections that finds `rows` of (id, name).
    fn collections_found(rows: &[(u64, &str)]) -> String {
        let results: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, name)| {
                serde_json::json!({
                    "adult": false,
                    "id": id,
                    "name": name,
                    "original_language": "en",
                    "original_name": name,
                    "overview": "",
                    "poster_path": format!("/c{id}.jpg"),
                })
            })
            .collect();
        serde_json::json!({"page": 1, "results": results, "total_pages": 1}).to_string()
    }

    /// TMDB's answer for a collection with a film of each of `years`.
    fn collection_of(years: &[&str]) -> String {
        let parts: Vec<serde_json::Value> = years
            .iter()
            .enumerate()
            .map(|(i, year)| {
                serde_json::json!({
                    "id": 900 + i,
                    "title": format!("Part {i}"),
                    "release_date": format!("{year}-04-12"),
                    "media_type": "movie",
                })
            })
            .collect();
        serde_json::json!({"id": 1, "name": "C", "parts": parts}).to_string()
    }

    /// TMDB with the films and shows above for any words, and what `meet` says of its collections.
    async fn with_collections(meet: impl Fn(&Asked) -> Meets + Send + Sync + 'static) -> Loopback {
        tmdb_or_held(move |a| match a.path.as_str() {
            "/search/movie" => Meets::Answers(answer(MediaType::Movie, 1, 1, 2, &FILMS)),
            "/search/tv" => Meets::Answers(answer(MediaType::Show, 1, 1, 3, &SHOWS)),
            _ => meet(a),
        })
        .await
    }

    /// TMDB's two trilogies set in Cairo, as it answered on 24 December 2026.
    fn trilogies(a: &Asked) -> Meets {
        Meets::Answers(match a.path.as_str() {
            "/search/collection" => {
                collections_found(&[(1129360, "Cairo Trilogy"), (1729197, "The Cairo Trilogy")])
            }
            "/collection/1129360" => collection_of(&["1964", "1967", "1973"]),
            "/collection/1729197" => collection_of(&["2017", "2022", "2025"]),
            _ => return Meets::Refuses,
        })
    }

    /// The rows of collections a page draws, in order: each one's markup.
    fn collection_rows(body: &str) -> Vec<&str> {
        let Some(at) = body.find(r#"<ul class="collections">"#) else {
            return Vec::new();
        };
        let list = body[at..].split("</ul>").next().unwrap();
        list.split("<li>").skip(1).collect()
    }

    /// The requests TMDB received that are about collections, without the key.
    fn collections_asked(f: &Fixture) -> Vec<String> {
        f.asked()
            .iter()
            .filter(|t| t.contains("collection"))
            .map(|t| t.replace("?api_key=k", ""))
            .collect()
    }

    /// [`assert_wording_naming`] for a page that shows collections.
    #[track_caller]
    fn assert_wording_with_collections(body: &str) {
        assert_wording_naming(body, COLLECTION_WORDS);
    }

    #[tokio::test]
    async fn a_search_shows_the_collections_its_words_name() {
        let f = fixture(with_collections(trilogies).await).await;
        let (status, body) = f.get("/ui/search?q=cairo%20trilogy").await;
        assert_eq!(status, StatusCode::OK);
        let rows = collection_rows(&body);
        assert_eq!(rows.len(), 2, "{body}");
        for (row, (id, name, line)) in rows.iter().zip([
            (
                1129360,
                "Cairo Trilogy",
                "Collection · 3 films, 1964 to 1973",
            ),
            (
                1729197,
                "The Cairo Trilogy",
                "Collection · 3 films, 2017 to 2025",
            ),
        ]) {
            let link = format!(r#"<a href="/ui/collection/{id}">{name}</a>"#);
            assert!(row.contains(&link), "{link}: {row}");
            assert!(row.contains(&format!("<p>{line}</p>")), "{line}: {row}");
            assert!(
                row.contains(&format!("/ui/posters/w185/c{id}.jpg")),
                "{row}"
            );
        }
        let list = body.find(r#"class="collections""#).unwrap();
        assert!(list < body.find("view-switch").unwrap(), "{body}");
        assert!(list < body.find("<article").unwrap(), "{body}");
        assert_eq!(card_ids(&body), ["m11", "s21", "m12", "s22", "s23"]);
        assert_wording_with_collections(&body);
        // The films and shows are asked for first.
        let asked = f.asked();
        assert!(asked[0].starts_with("/search/movie"), "{asked:?}");
        assert!(asked[1].starts_with("/search/tv"), "{asked:?}");
    }

    #[tokio::test]
    async fn at_most_three_collections_are_shown() {
        let f = fixture(
            with_collections(|a| {
                Meets::Answers(match a.path.as_str() {
                    "/search/collection" => collections_found(&[
                        (1, "Love Collection"),
                        (2, "Lovely Collection"),
                        (3, "The Love Trilogy"),
                        (4, "Love Story Collection"),
                        (5, "Love Again Collection"),
                        (6, "From Love Collection"),
                    ]),
                    _ => collection_of(&["2001", "2002"]),
                })
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=love").await;
        let rows = collection_rows(&body);
        assert_eq!(rows.len(), 3, "{body}");
        for (row, id) in rows.iter().zip([1, 3, 4]) {
            assert!(
                row.contains(&format!("/ui/collection/{id}\"")),
                "{id}: {row}"
            );
        }
        let mut asked = collections_asked(&f);
        asked.sort();
        assert_eq!(
            asked,
            [
                "/collection/1",
                "/collection/3",
                "/collection/4",
                "/search/collection&query=love"
            ]
        );
    }

    #[tokio::test]
    async fn a_year_at_the_end_is_left_out_of_the_search_for_collections() {
        let f = fixture(
            with_collections(|a| {
                Meets::Answers(match a.path.as_str() {
                    "/search/collection" => collections_found(&[(9, "Dune Collection")]),
                    _ => collection_of(&["2021", "2024"]),
                })
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=Dune%202021").await;
        assert_eq!(
            collections_asked(&f),
            ["/search/collection&query=Dune", "/collection/9"]
        );
        assert_eq!(collection_rows(&body).len(), 1, "{body}");
    }

    #[tokio::test]
    async fn a_collection_of_one_film_is_not_shown() {
        let f = fixture(
            with_collections(|a| {
                Meets::Answers(match a.path.as_str() {
                    "/search/collection" => {
                        collections_found(&[(1, "Cairo One"), (2, "Cairo None"), (3, "Cairo Two")])
                    }
                    "/collection/1" => collection_of(&["2001"]),
                    "/collection/2" => {
                        r#"{"id":2,"name":"C","parts":[{"id":5,"title":""}]}"#.into()
                    }
                    _ => collection_of(&["2001", "2001"]),
                })
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=cairo").await;
        let rows = collection_rows(&body);
        assert_eq!(rows.len(), 1, "{body}");
        assert!(rows[0].contains("Collection · 2 films, 2001"), "{body}");
        assert!(
            body.contains(r#"data-said="1 collection, 5 results.""#),
            "{body}"
        );
        assert_wording_with_collections(&body);
    }

    #[tokio::test]
    async fn a_collection_whose_count_does_not_come_is_shown_without_it() {
        for held in [true, false] {
            let f = fixture_waiting(
                with_collections(move |a| match a.path.as_str() {
                    "/collection/1129360" if held => Meets::Holds,
                    "/collection/1129360" => Meets::Refuses,
                    _ => trilogies(a),
                })
                .await,
                Duration::from_secs(1),
            )
            .await;
            let (_, body, _) = f.get_in_time("/ui/search?q=cairo%20trilogy").await;
            let rows = collection_rows(&body);
            assert_eq!(rows.len(), 2, "held {held}: {body}");
            let line = "<p>Collection</p>";
            assert!(rows[0].contains(line), "held {held}: {}", rows[0]);
            assert!(
                rows[1].contains("Collection · 3 films, 2017 to 2025"),
                "held {held}: {body}"
            );
            assert_eq!(card_ids(&body).len(), 5, "held {held}: {body}");
            // The line that says only "Collection" is taken out, since leave to say the word alone
            // would be leave to say it anywhere.
            assert_wording_with_collections(&body.replace(line, ""));
        }
    }

    /// Neither a refused search for collections nor one TMDB never answers costs the page its
    /// films and shows, or says that anything went wrong.
    #[tokio::test]
    async fn a_search_for_collections_that_fails_costs_no_films() {
        for held in [true, false] {
            let f = fixture_waiting(
                with_collections(move |_| if held { Meets::Holds } else { Meets::Refuses }).await,
                Duration::from_secs(1),
            )
            .await;
            let (status, body, _) = f.get_in_time("/ui/search?q=cairo").await;
            assert_eq!(status, StatusCode::OK, "held {held}");
            assert_eq!(collections_asked(&f), ["/search/collection&query=cairo"]);
            assert_eq!(card_ids(&body), ["m11", "s21", "m12", "s22", "s23"]);
            assert!(
                body.contains(r#"data-said="5 results."><div class="toolbar">"#),
                "{body}"
            );
            assert!(!body.contains(r#"class="problem""#), "held {held}: {body}");
            assert_wording(&body);
        }
    }

    /// Once the films and shows are there the page waits two seconds more for the collections, and
    /// not the whole bound, whether TMDB answers nothing about them or only no count of one.
    #[tokio::test]
    async fn films_that_came_do_not_wait_long_for_the_collections() {
        let patient = Duration::from_secs(60);
        let silent = with_collections(|_| Meets::Holds).await;
        let without_a_count = with_collections(|a| match a.path.as_str() {
            "/collection/1129360" => Meets::Holds,
            _ => trilogies(a),
        })
        .await;
        let silent = fixture_waiting(silent, patient).await;
        let without_a_count = fixture_waiting(without_a_count, patient).await;
        let path = "/ui/search?q=cairo%20trilogy";
        let ((_, none, took), (_, one, _)) =
            tokio::join!(silent.get_in_time(path), without_a_count.get_in_time(path));
        assert!(took >= Duration::from_secs(2), "{took:?}");
        assert_eq!(card_ids(&none).len(), 5, "{none}");
        assert!(collection_rows(&none).is_empty(), "{none}");
        assert_eq!(card_ids(&one).len(), 5, "{one}");
        let rows = collection_rows(&one);
        assert_eq!(rows.len(), 2, "{one}");
        assert!(rows[0].contains("<p>Collection</p>"), "{}", rows[0]);
        assert!(rows[1].contains("Collection · 3 films, 2017 to 2025"));
    }

    /// A page whose films TMDB refuses says so at once, whether the collections came or are still
    /// waited for.
    #[tokio::test]
    async fn films_that_fail_say_so_whatever_collections_came() {
        for held in [true, false] {
            let f = fixture_waiting(
                tmdb_or_held(move |a| match a.path.as_str() {
                    "/search/movie" => Meets::Refuses,
                    "/search/tv" => Meets::Answers(answer(MediaType::Show, 1, 1, 3, &SHOWS)),
                    _ if held => Meets::Holds,
                    _ => trilogies(a),
                })
                .await,
                Duration::from_secs(5),
            )
            .await;
            let (_, body, took) = f.get_in_time("/ui/search?q=cairo%20trilogy").await;
            assert!(
                body.contains(&format!(r#"<p class="problem">{NO_ANSWER}</p>"#)),
                "{body}"
            );
            assert!(collection_rows(&body).is_empty(), "{body}");
            assert!(took < Duration::from_secs(3), "held {held}: {took:?}");
            assert_wording(&body);
        }
    }

    #[tokio::test]
    async fn an_imdb_number_asks_for_no_collections() {
        let f = fixture(tmdb_answering(find).await).await;
        let (_, body) = f.get("/ui/search?q=tt30334316").await;
        assert_eq!(card_ids(&body).len(), 1, "{body}");
        assert_eq!(collections_asked(&f), Vec::<String>::new());
    }

    /// The page of a search only collections match draws their list alone, with no view switch,
    /// since there are no cards to switch.
    #[tokio::test]
    async fn collections_alone_are_shown_when_no_title_matches() {
        let f = fixture(
            tmdb_or_held(|a| match a.path.as_str() {
                "/search/movie" | "/search/tv" => {
                    Meets::Answers(answer(MediaType::Movie, 1, 0, 0, &[]))
                }
                _ => trilogies(a),
            })
            .await,
        )
        .await;
        let (_, body) = f.get("/ui/search?q=cairo%20trilogy").await;
        assert_eq!(collection_rows(&body).len(), 2, "{body}");
        assert!(!body.contains("Nothing matches that."), "{body}");
        assert!(!body.contains("view-switch"), "{body}");
        assert!(!body.contains(r#"class="titles"#), "{body}");
        assert!(body.contains(r#"data-said="2 collections.""#), "{body}");
        assert_wording_with_collections(&body);
    }

    #[test]
    fn a_screen_reader_hears_the_collections_too() {
        for (collections, titles, hears) in [
            (1, 5, "1 collection, 5 results."),
            (3, 1, "3 collections, 1 result."),
            (2, 0, "2 collections."),
            (1, 0, "1 collection."),
            (0, 5, "5 results."),
        ] {
            assert_eq!(super::said(collections, titles), hears);
        }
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
            body.contains(
                r#"<form method="get" action="/ui/search" data-live="results" role="search""#
            ),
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
