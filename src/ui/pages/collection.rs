//! A TMDB collection's page: its name, how many films it has and their years, TMDB's summary, and
//! the films in order of release through the shared title list.
//!
//! TMDB is asked each time the page is drawn, for no longer than `Ctx::tmdb_wait`, and DMM keeps
//! no copy of the collection. A film with no stored title record gets one as a search result does
//! (`search::with_records`). Each card's buttons post to the list routes and come back to
//! the card.

use super::search::{card_for, library_unreadable, with_records};
use super::watchlist::{list_notice, NOTICE_FIELDS};
use super::{not_found, thousands};
use crate::tmdb_client::{error_is_permanent, Collection, TmdbSearchResult};
use crate::ui::html::{layout, place_notice, title_list, view_switch, Nav};
use crate::ui::http::{card_id, page, with_fields, Form};
use crate::ui::model::{load_library, Card, Library};
use crate::ui::title_search::{year_of, Hit};
use crate::ui::Ctx;
use crate::vfs::MediaType;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::html;
use tracing::warn;

const COLLECTION_PREFIX: &str = "/ui/collection/";

/// The heading of a collection TMDB gives no name for.
const NAMELESS: &str = "Collection";

/// What the log calls this page.
const ASKER: &str = "A collection's page";

pub(crate) fn is_collection_path(path: &str) -> bool {
    path.starts_with(COLLECTION_PREFIX)
}

/// The address of the page of TMDB's collection `id`.
pub(crate) fn collection_path(id: u64) -> String {
    format!("{COLLECTION_PREFIX}{id}")
}

/// The collection a path names: digits only that fit a `u64`, as a title's id is read.
fn collection_of(path: &str) -> Option<u64> {
    let id = path.strip_prefix(COLLECTION_PREFIX)?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// How many films there are and the years they came out in: "3 films, 2017 to 2025", or "2 films,
/// 2019" when all are of one year. A film with no date is counted and gives no year.
pub(crate) fn films_line(films: &[TmdbSearchResult]) -> String {
    let count = match films.len() {
        1 => "1 film".to_string(),
        n => format!("{} films", thousands(n)),
    };
    let years = || {
        films
            .iter()
            .filter_map(|f| year_of(f.release_date.as_deref()))
    };
    match (years().min(), years().max()) {
        (Some(first), Some(last)) if first == last => format!("{count}, {first}"),
        (Some(first), Some(last)) => format!("{count}, {first} to {last}"),
        _ => count,
    }
}

/// Answer `GET /ui/collection/{id}`.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body> {
    let (Some(id), &Method::GET) = (collection_of(req.uri().path()), req.method()) else {
        return not_found(Some(&ctx.user));
    };
    let query = req.uri().query();
    let library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
        Ok(library) => library,
        Err(e) => return library_unreadable(&ctx, ASKER, &e),
    };
    let asked = ctx.app.tmdb_client.collection(id);
    let collection = match tokio::time::timeout(ctx.tmdb_wait, asked).await {
        Ok(Ok(collection)) => collection,
        Ok(Err(e)) if error_is_permanent(&e) => return not_found(Some(&ctx.user)),
        Ok(Err(e)) => {
            warn!("{ASKER} got no answer from TMDB: {e}");
            return no_answer(&ctx, id, query, &library).await;
        }
        Err(_) => {
            warn!("{ASKER} got no answer from TMDB within {:?}", ctx.tmdb_wait);
            return no_answer(&ctx, id, query, &library).await;
        }
    };
    let Collection {
        name,
        overview,
        films,
        ..
    } = collection;
    let counted = films_line(&films);
    let hits: Vec<Hit> = films
        .into_iter()
        .map(|result| Hit {
            key: (MediaType::Movie, result.id),
            result,
        })
        .collect();
    let library = match with_records(&ctx, library, &hits).await {
        Ok(library) => library,
        Err(e) => return library_unreadable(&ctx, ASKER, &e),
    };
    let cards: Vec<Card> = hits.iter().map(|hit| card_for(hit, &library)).collect();
    let notice = list_notice(&ctx, query, &library).await;
    let (notice, in_card) = place_notice(notice, &cards);
    let name = if name.is_empty() { NAMELESS } else { &name };
    page(
        StatusCode::OK,
        layout(
            name,
            Some(&ctx.user),
            Nav::None,
            html! {
                div.collection {
                    h1 { (name) }
                    @if let Some(notice) = &notice {
                        (notice)
                    }
                    @if !cards.is_empty() {
                        p.count { (counted) }
                    }
                    @if !overview.is_empty() {
                        p.overview { (overview) }
                    }
                    @if cards.is_empty() {
                        p.dim { "TMDB lists no films in this collection." }
                    } @else {
                        div.toolbar { (view_switch()) }
                        (title_list(&cards, &collection_path(id), in_card.as_ref()))
                    }
                }
            },
        ),
    )
}

/// The page when TMDB gave no answer for collection `id`, with a link that asks again. A change
/// that led here was made all the same, so the page still draws its notice, and the link keeps the
/// fields of `query` the notice is read from and leads to the card it is about.
async fn no_answer(ctx: &Ctx, id: u64, query: Option<&str>, library: &Library) -> Response<Body> {
    let notice = list_notice(ctx, query, library).await;
    let fields = query.and_then(|q| Form::parse(q.as_bytes()).ok());
    let kept: Vec<(&str, &str)> = NOTICE_FIELDS
        .iter()
        .filter_map(|name| Some((*name, fields.as_ref()?.get(name)?)))
        .collect();
    let mut again = with_fields(&collection_path(id), &[], &kept);
    if let Some(notice) = &notice {
        again = format!("{again}#{}", card_id(&notice.title));
    }
    page(
        StatusCode::SERVICE_UNAVAILABLE,
        layout(
            "Not read",
            Some(&ctx.user),
            Nav::None,
            html! {
                h1 { "Not read" }
                @if let Some(notice) = &notice {
                    (notice.notice)
                }
                p.problem {
                    "TMDB gave no answer, so this collection could not be read. "
                    a href=(again) { "Try again." }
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
    use crate::test_loopback::{serve_fn, serve_fn_or_hold, Loopback, Reply};
    use crate::titles::TitleRecord;
    use crate::tmdb_client::TmdbClient;
    use crate::ui::html::wording::{assert_wording, assert_wording_naming, COLLECTION_WORDS};
    use crate::ui::model::test_support::{list, person, title};
    use crate::ui::test_support::*;
    use crate::ui::{UiService, SESSION_COOKIE};
    use crate::users::{SessionRecord, UserRecord};
    use std::sync::Arc;
    use std::time::Duration;

    struct Fixture {
        ui: UiService,
        store: Store,
        sam: UserRecord,
        token: String,
        tmdb: Loopback,
    }

    /// A UI after setup with Sam signed in and TMDB at `tmdb`, for which a page waits `wait`.
    async fn fixture_waiting(tmdb: Loopback, wait: Duration) -> Fixture {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let mut app = f.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        let sam = person(&f.store, "Sam").await;
        let token = new_token();
        let session = SessionRecord {
            user_id: sam.id.clone(),
            expires_at: crate::now_unix_secs() + 3600,
            credentials_version: 0,
        };
        f.store.put_session(token.clone(), session).await.unwrap();
        Fixture {
            ui: UiService::new(app).with_tmdb_wait(wait),
            store: f.store,
            sam,
            token,
            tmdb,
        }
    }

    /// [`fixture_waiting`] with a TMDB that answers every request with `status` and `body`.
    async fn fixture(status: u16, body: impl Into<String>) -> Fixture {
        let body = body.into();
        let tmdb = serve_fn(move |_| Reply::json(status, body.clone())).await;
        fixture_waiting(tmdb, Duration::from_secs(5)).await
    }

    impl Fixture {
        async fn get(&self, path: &str) -> (StatusCode, String) {
            let cookie = format!("{SESSION_COOKIE}={}", self.token);
            let resp = self
                .ui
                .handle(with_header(get(path), "cookie", &cookie))
                .await;
            (resp.status(), body_text(resp).await)
        }

        /// The addresses TMDB was asked for, without their queries.
        fn asked(&self) -> Vec<String> {
            self.tmdb
                .heads()
                .iter()
                .map(|head| {
                    let target = head.split(' ').nth(1).unwrap_or_default();
                    target.split('?').next().unwrap_or_default().to_string()
                })
                .collect()
        }
    }

    const PAGE: &str = "/ui/collection/1729197";

    /// TMDB's answer for the collection of the design, its films out of order.
    const CAIRO: &str = r#"{"id":1729197,"name":"The Cairo Trilogy",
        "overview":"Three thrillers by Tarik Saleh.","poster_path":"/cairo.jpg","parts":[
        {"id":1220566,"title":"Eagles of the Republic","release_date":"2025-08-15",
         "poster_path":"/eagles.jpg","overview":"An actor.","media_type":"movie"},
        {"id":428495,"title":"The Nile Hilton Incident","release_date":"2017-08-25",
         "poster_path":"/nile.jpg","overview":"A policeman.","media_type":"movie"},
        {"id":788977,"title":"Cairo Conspiracy","release_date":"2022-05-20",
         "poster_path":null,"overview":"A student.","media_type":"movie"}]}"#;

    /// Films with these release dates, each named by its place.
    fn films(dates: &[Option<&str>]) -> Vec<TmdbSearchResult> {
        dates
            .iter()
            .enumerate()
            .map(|(i, date)| {
                let film =
                    serde_json::json!({"id": i, "title": format!("F{i}"), "release_date": date});
                serde_json::from_value(film).unwrap()
            })
            .collect()
    }

    /// The cards a page draws, in order: each one's markup.
    fn cards(body: &str) -> Vec<&str> {
        body.split("<article ")
            .skip(1)
            .map(|card| card.split("</article>").next().unwrap_or_default())
            .collect()
    }

    /// The card of film `id`.
    fn card_of(body: &str, id: u64) -> &str {
        let link = format!(r#"href="/ui/title/m/{id}""#);
        cards(body)
            .into_iter()
            .find(|card| card.contains(&link))
            .unwrap_or_else(|| panic!("no card of {id} in {body}"))
    }

    /// [`assert_wording_naming`] for the page of a collection TMDB calls `name`.
    #[track_caller]
    fn assert_page_wording(body: &str, name: &str) {
        assert_wording_naming(body, &[COLLECTION_WORDS, &[name]].concat());
    }

    #[test]
    fn films_line_counts_the_films_and_gives_their_years() {
        for (dates, says) in [
            (
                &[Some("2017-08-25"), Some("2022-05-20"), Some("2025-08-15")][..],
                "3 films, 2017 to 2025",
            ),
            (&[Some("2019-01-01"), Some("2019-11-30")], "2 films, 2019"),
            (&[None, Some(""), None], "3 films"),
            (&[Some("2019-01-01")], "1 film, 2019"),
            (
                &[
                    Some("2017-08-25"),
                    Some("2022-05-20"),
                    Some("2025-08-15"),
                    None,
                ],
                "4 films, 2017 to 2025",
            ),
        ] {
            assert_eq!(films_line(&films(dates)), says, "{dates:?}");
        }
    }

    #[tokio::test]
    async fn a_collections_page_shows_its_films_in_order_of_release() {
        let f = fixture(200, CAIRO).await;
        let listed = "Eagles of the Republic";
        title(&f.store, MediaType::Movie, 1220566, listed, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1220566, false).await;
        let (status, body) = f.get(PAGE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains("<title>The Cairo Trilogy · DMM</title>"),
            "{body}"
        );
        assert!(body.contains("<h1>The Cairo Trilogy</h1>"), "{body}");
        assert!(body.contains("3 films, 2017 to 2025"), "{body}");
        assert!(body.contains("Three thrillers by Tarik Saleh."), "{body}");
        assert!(body.contains(r#"class="view-switch""#), "{body}");

        let drawn = cards(&body);
        let ids = ["card-m-428495", "card-m-788977", "card-m-1220566"];
        assert_eq!(drawn.len(), ids.len(), "{body}");
        for (card, id) in drawn.iter().zip(ids) {
            assert!(card.contains(&format!(r#"id="{id}""#)), "{id}: {card}");
            // Each card's buttons come back to it.
            let back = format!(r#"name="back" value="{PAGE}#{id}""#);
            assert!(card.contains(&back), "{back}: {card}");
        }
        for card in &drawn[..2] {
            assert!(card.contains("Not in the library"), "{card}");
            assert!(card.contains("Add to my list"), "{card}");
        }
        assert!(!drawn[2].contains("Add to my list"), "{}", drawn[2]);
        assert!(drawn[2].contains("Remove"), "{}", drawn[2]);
        assert_eq!(f.asked(), ["/collection/1729197"]);
        assert_page_wording(&body, "The Cairo Trilogy");
    }

    #[tokio::test]
    async fn a_film_with_no_record_gets_one_and_a_stored_record_stays() {
        let f = fixture(200, CAIRO).await;
        let kept = TitleRecord {
            title: "Cairo Conspiracy".into(),
            year: Some("2022".into()),
            overview: "As DMM read it.".into(),
            imdb_id: Some("tt9680440".into()),
            fetched_at: 1_000,
            ..Default::default()
        };
        f.store
            .put_title(MediaType::Movie, 788977, kept.clone())
            .await
            .unwrap();
        let (status, _) = f.get(PAGE).await;
        assert_eq!(status, StatusCode::OK);

        let stub = f.store.get_title(MediaType::Movie, 428495).await.unwrap();
        assert_eq!(
            (stub.title.as_str(), stub.year.as_deref(), stub.fetched_at),
            ("The Nile Hilton Incident", Some("2017"), 0)
        );
        assert_eq!(stub.poster_path.as_deref(), Some("/nile.jpg"));
        let after = f.store.get_title(MediaType::Movie, 788977).await;
        assert_eq!(after, Some(kept));
    }

    #[tokio::test]
    async fn an_add_from_a_card_is_said_in_that_card() {
        let f = fixture(200, CAIRO).await;
        list(&f.store, &f.sam, MediaType::Movie, 428495, false).await;
        let (_, body) = f.get(&format!("{PAGE}?did=added&title=m.428495")).await;
        let said = "The Nile Hilton Incident is on your list.";
        assert!(card_of(&body, 428495).contains(said), "{body}");
        assert_eq!(body.matches(r#"role="status""#).count(), 1, "{body}");
        assert_page_wording(&body, "The Cairo Trilogy");
    }

    /// A film TMDB no longer lists in the collection has no card, so its notice stands under the
    /// name.
    #[tokio::test]
    async fn a_notice_of_a_film_the_collection_does_not_hold_stands_under_the_name() {
        let f = fixture(200, CAIRO).await;
        title(&f.store, MediaType::Movie, 9, "Metropolis", None).await;
        list(&f.store, &f.sam, MediaType::Movie, 9, false).await;
        let (_, body) = f.get(&format!("{PAGE}?did=added&title=m.9")).await;
        let heading = "<h1>The Cairo Trilogy</h1>";
        let after = &body[body.find(heading).unwrap() + heading.len()..];
        let notice = after.find("</p>").map(|end| &after[..end]).unwrap();
        assert!(notice.contains(r#"role="status""#), "{notice}");
        assert!(notice.ends_with("Metropolis is on your list."), "{notice}");
    }

    #[tokio::test]
    async fn a_collection_tmdb_does_not_know_is_not_found() {
        let f = fixture(404, "{}").await;
        let (status, body) = f.get(PAGE).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("There is no page at this address."), "{body}");
        assert_eq!(f.asked(), ["/collection/1729197"]);
        assert_wording(&body);

        for path in [
            "/ui/collection/",
            "/ui/collection/abc",
            "/ui/collection/+1",
            "/ui/collection/1/2",
            "/ui/collection/18446744073709551616",
        ] {
            let (status, body) = f.get(path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert!(body.contains("<h1>Not found</h1>"), "{path}: {body}");
        }
        assert_eq!(f.asked().len(), 1, "no other address asks TMDB");
    }

    /// The page TMDB gives no answer for says what the change that led to it did, under its
    /// heading, as the Search page does, and its link keeps the notice and leads to the card.
    #[tokio::test]
    async fn an_add_is_still_said_when_tmdb_gives_no_answer() {
        let f = fixture(401, "{}").await;
        let nile = "The Nile Hilton Incident";
        title(&f.store, MediaType::Movie, 428495, nile, None).await;
        let added = format!("{PAGE}?did=added&title=m.428495");
        // An address that says what the lists do not hold is no notice.
        let (status, body) = f.get(&added).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!body.contains(r#"role="status""#), "{body}");

        list(&f.store, &f.sam, MediaType::Movie, 428495, false).await;
        let (status, body) = f.get(&format!("{added}&other=1")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let says = concat!(
            r#"<h1>Not read</h1><p class="notice good" role="status">"#,
            "The Nile Hilton Incident is on your list.</p>",
        );
        assert!(body.contains(says), "{body}");
        let again = format!(
            r#"<a href="{PAGE}?did=added&amp;title=m.428495#card-m-428495">Try again.</a>"#
        );
        assert!(body.contains(&again), "{body}");
        assert_wording_naming(&body, COLLECTION_WORDS);
    }

    /// TMDB failing, refusing DMM's key, answering with no list of films, and not answering at all
    /// each end in the same page, whose link asks again. The client waits a second or more before
    /// it asks again after a 500, so that case ends at the page's bound, as "held" does.
    #[tokio::test]
    async fn a_collection_tmdb_gives_no_answer_for_says_so() {
        let soon = Duration::from_millis(200);
        let patient = Duration::from_secs(5);
        let failing = serve_fn(|_| Reply::json(500, "{}")).await;
        let refusing = serve_fn(|_| Reply::json(401, "{}")).await;
        let with_no_list = serve_fn(|_| Reply::json(200, r#"{"id":1729197}"#)).await;
        let silent = serve_fn_or_hold(|_| None).await;
        for (what, tmdb, wait) in [
            ("500", failing, soon),
            ("401", refusing, patient),
            ("no list", with_no_list, patient),
            ("held", silent, soon),
        ] {
            let f = fixture_waiting(tmdb, wait).await;
            let answered = tokio::time::timeout(Duration::from_secs(8), f.get(PAGE)).await;
            let (status, body) = answered.unwrap_or_else(|_| panic!("{what}: no answer"));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {body}");
            let says = "TMDB gave no answer, so this collection could not be read.";
            assert!(body.contains(says), "{what}: {body}");
            let again = format!(r#"<a href="{PAGE}">Try again.</a>"#);
            assert!(body.contains(&again), "{what}: {body}");
            assert_wording_naming(&body, COLLECTION_WORDS);
        }
    }

    #[tokio::test]
    async fn a_collection_with_no_film_left_says_so() {
        let answer = r#"{"id":1729197,"name":"The Cairo Trilogy","parts":[
            {"id":1,"title":"","media_type":"movie"},{"id":2,"media_type":"movie"}]}"#;
        let f = fixture(200, answer).await;
        let (status, body) = f.get(PAGE).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("TMDB lists no films in this collection."),
            "{body}"
        );
        assert!(!body.contains(r#"class="titles"#), "{body}");
        assert!(!body.contains(r#"class="view-switch""#), "{body}");
        assert!(!body.contains("0 films"), "{body}");
        assert_page_wording(&body, "The Cairo Trilogy");
    }

    #[tokio::test]
    async fn a_name_with_markup_in_it_is_escaped() {
        let name = "Love & <b>War</b> Collection";
        let answer = serde_json::json!({
            "id": 1729197,
            "name": name,
            "overview": "<i>Two</i> films.",
            "parts": [{"id": 1, "title": "Love", "release_date": "2019-01-01"}],
        });
        let f = fixture(200, answer.to_string()).await;
        let (_, body) = f.get(PAGE).await;
        let escaped = "Love &amp; &lt;b&gt;War&lt;/b&gt; Collection";
        assert!(body.contains(&format!("<h1>{escaped}</h1>")), "{body}");
        let in_the_tab = format!("<title>{escaped} · DMM</title>");
        assert!(body.contains(&in_the_tab), "{body}");
        assert!(body.contains("&lt;i&gt;Two&lt;/i&gt; films."), "{body}");
        assert!(!body.contains("<b>") && !body.contains("<i>"), "{body}");
        assert_page_wording(&body, name);
    }

    /// Ruling 2 of the plan.
    #[tokio::test]
    async fn a_collection_with_no_name_is_headed_collection() {
        let f = fixture(200, CAIRO.replace("The Cairo Trilogy", " ")).await;
        let (_, body) = f.get(PAGE).await;
        let heading = "<h1>Collection</h1>";
        assert!(body.contains(heading), "{body}");
        // The line that says only "Collection" is taken out, and the page's title, "Collection ·
        // DMM", is among the words these pages may use.
        assert_wording_naming(&body.replace(heading, ""), COLLECTION_WORDS);
    }

    /// The library is read before TMDB is asked, as on the Search page.
    #[tokio::test]
    async fn a_library_that_cannot_be_read_asks_tmdb_nothing() {
        let f = fixture(200, CAIRO).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = f.get(PAGE).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        let says = "The library could not be read. Try again.";
        assert!(body.contains(says), "{body}");
        assert!(f.asked().is_empty());
        assert_wording(&body);
    }

    #[tokio::test]
    async fn the_page_needs_a_session() {
        let f = fixture(200, CAIRO).await;
        let resp = f.ui.handle(get(PAGE)).await;
        assert_eq!(
            location(&resp),
            "/ui/signin?next=%2Fui%2Fcollection%2F1729197"
        );
        assert!(f.asked().is_empty());
    }

    #[test]
    fn a_collections_address_is_made_and_known() {
        assert_eq!(collection_path(1729197), PAGE);
        assert!(is_collection_path(PAGE));
        assert!(!is_collection_path("/ui/collections"));
        assert!(!is_collection_path("/ui/title/m/1"));
    }
}
