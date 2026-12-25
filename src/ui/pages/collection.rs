//! A TMDB collection's page: its name, how many films it has and their years, TMDB's summary, and
//! the films in order of release through the shared title list.
//!
//! TMDB is asked each time the page is drawn, for no longer than `Ctx::tmdb_wait`, and DMM keeps
//! no copy of the collection. A film with no stored title record gets one as a search result does
//! (`search::with_records`). Each card's buttons post to the list routes and come back to
//! the card.
//!
//! One button adds the films the viewer neither lists nor has watched. Its form names the films it
//! counted, so a press adds those, and the page it leads back to says how many it added.

use super::search::{card_for, library_unreadable, with_records};
use super::watchlist::{
    add_films, list_notice, refused, NOTICE_FIELDS, PROGRESS_UNREAD, TO_PAGE_BEFORE,
};
use super::{form_error, not_found, thousands};
use crate::tmdb_client::{error_is_permanent, Collection, TmdbSearchResult};
use crate::ui::html::{layout, place_notice, title_list, view_switch, Nav, Notice, ADDING};
use crate::ui::http::{
    card_id, page, read_form, redirect, with_fields, Form, FormError, MAX_FORM_BYTES,
};
use crate::ui::model::{load_library, Card, Library, Stage};
use crate::ui::title_search::{year_of, Hit};
use crate::ui::Ctx;
use crate::vfs::MediaType;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::html;
use std::collections::HashMap;
use tracing::warn;

const COLLECTION_PREFIX: &str = "/ui/collection/";

/// The heading of a collection TMDB gives no name for.
const NAMELESS: &str = "Collection";

/// What the address of the page's button ends with, after the page's own.
const ADD_SUFFIX: &str = "/add";

/// The field of the page's address that names the films a press of its button added.
const ADDED: &str = "added";

/// The most films one press adds.
const MAX_FILMS: usize = 500;

/// What the log calls this page.
const ASKER: &str = "A collection's page";

pub(crate) fn is_collection_path(path: &str) -> bool {
    path.starts_with(COLLECTION_PREFIX)
}

/// The address of the page of TMDB's collection `id`.
pub(crate) fn collection_path(id: u64) -> String {
    format!("{COLLECTION_PREFIX}{id}")
}

/// A TMDB id: digits only that fit a `u64`, as a title's id is read.
fn tmdb_id(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// The collection a path names.
fn collection_of(path: &str) -> Option<u64> {
    tmdb_id(path.strip_prefix(COLLECTION_PREFIX)?)
}

/// The films a form's `films` or an address's `added` names: TMDB ids joined by commas, each kept
/// once in the order given. `None` when one is no id, as with an empty text, or when there are
/// more than [`MAX_FILMS`].
fn film_ids(text: &str) -> Option<Vec<u64>> {
    let named: Vec<u64> = text
        .split(',')
        .take(MAX_FILMS + 1)
        .map(tmdb_id)
        .collect::<Option<_>>()?;
    if named.len() > MAX_FILMS {
        return None;
    }
    let mut films = Vec::with_capacity(named.len());
    for id in named {
        if !films.contains(&id) {
            films.push(id);
        }
    }
    Some(films)
}

/// "1 film", "3 films".
fn films_count(n: usize) -> String {
    format!("{} film{}", thousands(n), if n == 1 { "" } else { "s" })
}

/// How many films there are and the years they came out in: "3 films, 2017 to 2025", or "2 films,
/// 2019" when all are of one year. A film with no date is counted and gives no year.
pub(crate) fn films_line(films: &[TmdbSearchResult]) -> String {
    let count = films_count(films.len());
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

/// Answer `GET /ui/collection/{id}` and `POST /ui/collection/{id}/add`.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let path = req.uri().path();
    let named = match *req.method() {
        Method::GET => collection_of(path),
        Method::POST => path.strip_suffix(ADD_SUFFIX).and_then(collection_of),
        _ => None,
    };
    match named {
        None => not_found(Some(&ctx.user)),
        Some(id) if req.method() == Method::POST => add_rest(ctx, id, req).await,
        Some(id) => show(ctx, id, req.uri().query()).await,
    }
}

/// The page's button: the films it adds, in the page's order, and its words.
struct Rest {
    films: Vec<u64>,
    words: String,
}

/// The button for the films of `cards` the viewer neither lists nor has watched to the end, which
/// counts them. A film they watched and no longer list is left out, since adding it starts a
/// rewatch, and the words then say that some are (rule 6 of the design). `None` with no film left,
/// or with more than a press adds ([`MAX_FILMS`]), which would be refused. Asked only when the
/// library holds the viewer's progress ([`Library::progress_read`]).
fn rest_of(hits: &[Hit], cards: &[Card], library: &Library) -> Option<Rest> {
    let not_listed = hits.iter().zip(cards).filter(|(_, card)| !card.on_my_list);
    let (watched, rest): (Vec<_>, Vec<_>) = not_listed.partition(|(hit, _)| {
        library
            .viewer_progress(&hit.key, None)
            .is_some_and(|p| p.stage == Stage::Watched)
    });
    let count = match rest.len() {
        0 => return None,
        1 => "film".to_string(),
        n if n > MAX_FILMS => return None,
        n => format!("{} films", thousands(n)),
    };
    let which = if watched.is_empty() {
        "not on your list"
    } else {
        "you have not watched or listed"
    };
    Some(Rest {
        films: rest.iter().map(|(hit, _)| hit.key.1).collect(),
        words: format!("Add the {count} {which}"),
    })
}

/// `films` as a form's `films` and an address's `added` carry them ([`film_ids`]).
fn joined(films: &[u64]) -> String {
    let ids: Vec<String> = films.iter().map(u64::to_string).collect();
    ids.join(",")
}

/// Answer a press of the page's button: put the films its form names on the viewer's own list, all
/// or none, and lead back to the page, whose address then carries those it added. The form names
/// the films the button counted, so TMDB is not asked for the collection again (rule 7).
async fn add_rest<B>(ctx: Ctx, id: u64, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let back = collection_path(id);
    let films = match read_form(req.into_body(), MAX_FORM_BYTES).await {
        Ok(form) => form
            .get("films")
            .and_then(film_ids)
            .ok_or(FormError::Malformed),
        Err(e) => Err(e),
    };
    let films = match films {
        Ok(films) => films,
        Err(e) => return form_error(e, Some(&ctx.user), &back, TO_PAGE_BEFORE),
    };
    match add_films(&ctx, &films).await {
        Ok(added) => redirect(&with_fields(&back, &[], &[(ADDED, &joined(&added))])),
        Err(why) => refused(&ctx, why, (back.into(), TO_PAGE_BEFORE)),
    }
}

/// What the page says of a press that led to it, from the films [`ADDED`] names in its address, so
/// that an address made by hand says nothing the viewer's list does not bear out.
///
/// It says how many were added while each is on the list and all were added at one time, as one
/// press adds them. When the address names none it says that nothing changed, while the list holds
/// one of `drawn`, the collection's films. With `drawn` unknown, on the page TMDB gave no answer
/// for, it does not say that.
fn rest_notice(
    ctx: &Ctx,
    query: Option<&str>,
    library: &Library,
    drawn: Option<&[Hit]>,
) -> Option<Notice> {
    let fields = Form::parse(query?.as_bytes()).ok()?;
    let added = fields.get(ADDED)?;
    let added_at: HashMap<u64, u64> = library
        .lists()
        .entries
        .iter()
        .filter(|e| e.user_id == ctx.user.id && e.media_type == MediaType::Movie)
        .map(|e| (e.tmdb_id, e.added_at))
        .collect();
    if added.is_empty() {
        let any_listed = drawn?.iter().any(|hit| added_at.contains_key(&hit.key.1));
        let says = "Those films were already on your list, so nothing changed.";
        return any_listed.then(|| Notice::plain(says));
    }
    let films = film_ids(added)?;
    let at = added_at.get(films.first()?)?;
    films
        .iter()
        .all(|id| added_at.get(id) == Some(at))
        .then(|| Notice::worked(format!("Added {} to your list.", films_count(films.len()))))
}

/// The page of collection `id`, whose address holds `query`.
async fn show(ctx: Ctx, id: u64, query: Option<&str>) -> Response<Body> {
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
    let (notice, in_card) = match rest_notice(&ctx, query, &library, Some(&hits)) {
        Some(notice) => (Some(notice), None),
        None => place_notice(list_notice(&ctx, query, &library).await, &cards),
    };
    // Without the viewer's progress nothing says which films they have watched, so there is no
    // button, and the page says why.
    let progress_read = library.progress_read();
    let rest = progress_read
        .then(|| rest_of(&hits, &cards, &library))
        .flatten();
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
                        @if !progress_read {
                            p.problem { (PROGRESS_UNREAD) }
                        }
                    }
                    // Before the summary, as a title's add button stands before its overview, so
                    // that a phone shows it on the first screen.
                    @if let Some(rest) = &rest {
                        div.buttons {
                            form.inline method="post" action=(format!("{}{ADD_SUFFIX}", collection_path(id))) data-busy=(ADDING) {
                                input type="hidden" name="films" value=(joined(&rest.films));
                                button.primary type="submit" { (rest.words) }
                            }
                        }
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
    let of_a_film = list_notice(ctx, query, library).await;
    let fields = query.and_then(|q| Form::parse(q.as_bytes()).ok());
    let kept: Vec<(&str, &str)> = NOTICE_FIELDS
        .iter()
        .chain(&[ADDED])
        .filter_map(|name| Some((*name, fields.as_ref()?.get(name)?)))
        .collect();
    let mut again = with_fields(&collection_path(id), &[], &kept);
    if let Some(notice) = &of_a_film {
        again = format!("{again}#{}", card_id(&notice.title));
    }
    let notice = rest_notice(ctx, query, library, None).or(of_a_film.map(|n| n.notice));
    page(
        StatusCode::SERVICE_UNAVAILABLE,
        layout(
            "Not read",
            Some(&ctx.user),
            Nav::None,
            html! {
                h1 { "Not read" }
                @if let Some(notice) = &notice {
                    (notice)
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
    use crate::app_state::AppState;
    use crate::auth::new_token;
    use crate::store::fail_writes::{fail_after_arm_store, syncs_per_commit};
    use crate::store::{movie_slot, Store};
    use crate::test_loopback::{serve_fn, serve_fn_or_hold, Loopback, Reply};
    use crate::titles::TitleRecord;
    use crate::tmdb_client::TmdbClient;
    use crate::ui::html::wording::{assert_wording, assert_wording_naming, COLLECTION_WORDS};
    use crate::ui::model::test_support::{list, person, title};
    use crate::ui::test_support::*;
    use crate::ui::{UiService, SESSION_COOKIE};
    use crate::users::{SessionRecord, UserRecord};
    use crate::watchlist::{EntryOrigin, ListEntry};
    use std::sync::Arc;
    use std::time::Duration;

    struct Fixture {
        ui: UiService,
        app: AppState,
        store: Store,
        sam: UserRecord,
        token: String,
        tmdb: Loopback,
    }

    /// A UI after setup with Sam signed in and TMDB at `tmdb`, for which a page waits `wait`.
    async fn fixture_waiting(tmdb: Loopback, wait: Duration) -> Fixture {
        fixture_on(Store::in_memory(), tmdb, wait).await
    }

    /// [`fixture_waiting`] over `store`.
    async fn fixture_on(store: Store, tmdb: Loopback, wait: Duration) -> Fixture {
        let f = before_setup_on(store, None).await;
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
            ui: UiService::new(app.clone()).with_tmdb_wait(wait),
            app,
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

        /// Send `form` to `path` as Sam: the status, where it leads, and the page.
        async fn post(&self, path: &str, form: &str) -> (StatusCode, Option<String>, String) {
            let resp = self.ui.handle(signed(post(path, form), &self.token)).await;
            let leads_to = resp
                .headers()
                .get("location")
                .map(|to| to.to_str().unwrap().to_string());
            (resp.status(), leads_to, body_text(resp).await)
        }

        /// Press the button of the collection with `form`, and return where the press leads.
        async fn press(&self, form: &str) -> String {
            let (status, leads_to, body) = self.post(ADD, form).await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
            leads_to.expect("a redirect leads somewhere")
        }

        /// Sam's entries, by TMDB id.
        async fn listed(&self) -> Vec<ListEntry> {
            let mut entries = self.store.all_list_entries().await;
            entries.retain(|e| e.user_id == self.sam.id && e.media_type == MediaType::Movie);
            entries.sort_by_key(|e| e.tmdb_id);
            entries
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
    const ADD: &str = "/ui/collection/1729197/add";

    /// The films of [`CAIRO`] in order of release.
    const TRILOGY: [u64; 3] = [428495, 788977, 1220566];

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

    // ── the button that adds the rest ─────────────────────────────────────────

    /// The page's button that adds the rest of the films: its words, and the ids its form sends.
    /// `None` when the page draws no form to the route.
    fn button_of(body: &str) -> Option<(String, String)> {
        let form = concat!(
            r#"<form class="inline" method="post" action="/ui/collection/1729197/add" "#,
            r#"data-busy="Adding…"><input type="hidden" name="films" value=""#,
        );
        let Some((_, after)) = body.split_once(form) else {
            assert!(!body.contains(ADD), "{body}");
            return None;
        };
        let (films, after) = after.split_once(r#"">"#).unwrap();
        let (button, _) = after.split_once("</button></form>").unwrap();
        let words = button
            .strip_prefix(r#"<button class="primary" type="submit">"#)
            .unwrap_or_else(|| panic!("not the filled button: {button}"));
        Some((words.to_string(), films.to_string()))
    }

    /// The notices of a page, each as whether it is in the good colour and what it says.
    fn notices(body: &str) -> Vec<(bool, String)> {
        let notice = regex::Regex::new(r#"<p class="notice( good)?"[^>]*>([^<]*)</p>"#).unwrap();
        notice
            .captures_iter(body)
            .map(|c| (c.get(1).is_some(), c[2].to_string()))
            .collect()
    }

    #[tokio::test]
    async fn the_button_counts_the_films_it_adds() {
        for (listed, watched, says) in [
            (0, 0, Some("Add the 3 films not on your list")),
            (1, 0, Some("Add the 2 films not on your list")),
            (2, 0, Some("Add the film not on your list")),
            (3, 0, None),
            (0, 1, Some("Add the 2 films you have not watched or listed")),
            (1, 1, Some("Add the film you have not watched or listed")),
            (2, 1, None),
        ] {
            let case = format!("{listed} listed, {watched} watched");
            let f = fixture(200, CAIRO).await;
            for id in &TRILOGY[..listed] {
                list(&f.store, &f.sam, MediaType::Movie, *id, false).await;
            }
            for id in &TRILOGY[listed..listed + watched] {
                played(&f.store, &f.sam, MediaType::Movie, *id, &[(0, 0)], 1_000).await;
            }
            let (status, body) = f.get(PAGE).await;
            assert_eq!(status, StatusCode::OK, "{case}");
            let sends = TRILOGY[listed + watched..]
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let drawn = says.map(|says| (says.to_string(), sends));
            assert_eq!(button_of(&body), drawn, "{case}");
            assert_eq!(
                body.matches("button class=\"primary\"").count(),
                usize::from(says.is_some()),
                "{case}: at most one filled button"
            );
            assert_page_wording(&body, "The Cairo Trilogy");
        }
    }

    /// A film stopped partway is not watched, nor is one only another user has watched, and one
    /// only another user lists is not on the list of the person the page is drawn for.
    #[tokio::test]
    async fn the_button_counts_a_film_partway_and_one_only_another_user_watched_or_lists() {
        let f = fixture(200, CAIRO).await;
        let jo = person(&f.store, "Jo").await;
        partway(&f.store, &f.sam, TRILOGY[0]).await;
        played(&f.store, &jo, MediaType::Movie, TRILOGY[1], &[(0, 0)], 1).await;
        list(&f.store, &jo, MediaType::Movie, TRILOGY[2], false).await;
        let (_, body) = f.get(PAGE).await;
        let (words, films) = button_of(&body).expect("the button");
        assert_eq!(words, "Add the 3 films not on your list");
        assert_eq!(films, "428495,788977,1220566");
    }

    /// A press adds [`MAX_FILMS`] at most, so there is no button that would be refused.
    #[tokio::test]
    async fn there_is_no_button_for_more_films_than_a_press_adds() {
        for (films, button) in [(MAX_FILMS, true), (MAX_FILMS + 1, false)] {
            let parts: Vec<serde_json::Value> = (1..=films)
                .map(|id| serde_json::json!({"id": id, "title": format!("F{id}")}))
                .collect();
            let answer = serde_json::json!({"id": 1729197, "name": "Films", "parts": parts});
            let f = fixture(200, answer.to_string()).await;
            let (_, body) = f.get(PAGE).await;
            assert_eq!(cards(&body).len(), films);
            assert_eq!(button_of(&body).is_some(), button, "{films} films");
        }
    }

    #[tokio::test]
    async fn with_the_watch_state_unread_there_is_no_button() {
        let f = fixture(200, CAIRO).await;
        f.store
            .put_raw_watch_row(&f.sam.id, MediaType::Movie, 9, b"from a later build");
        let (status, body) = f.get(PAGE).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(button_of(&body), None);
        let says = r#"<p class="problem">Your progress could not be read just now.</p>"#;
        assert!(body.contains(says), "{body}");
        assert_eq!(body.matches("Add to my list").count(), 3, "{body}");
        assert_page_wording(&body, "The Cairo Trilogy");
    }

    #[tokio::test]
    async fn a_press_adds_the_films_it_counted_in_one_write() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        let read = f.asked().len();
        for id in [428495, 788977, 9] {
            let missed = f.store.record_fetch_miss(movie_slot(id), 50).await;
            missed.unwrap();
        }
        let mut woken = f.app.reconcile_nudge.subscribe();

        let leads_to = f.press("films=428495,788977").await;

        assert_eq!(leads_to, format!("{PAGE}?added=428495%2C788977"));
        let entries = f.listed().await;
        let ids: Vec<u64> = entries.iter().map(|e| e.tmdb_id).collect();
        assert_eq!(ids, [428495, 788977]);
        for e in &entries {
            assert_eq!((e.origin, e.counts_from), (EntryOrigin::Ui, None));
            assert!(!e.keep_forever);
        }
        assert_eq!(entries[0].added_at, entries[1].added_at);
        tokio::time::timeout(Duration::from_secs(1), woken.changed())
            .await
            .expect("the reconcile job is woken")
            .unwrap();
        let misses: Vec<String> = f.store.all_fetch_misses().await.into_keys().collect();
        assert_eq!(misses, [movie_slot(9)]);
        assert_eq!(f.asked().len(), read, "the press asks TMDB nothing");
    }

    #[tokio::test]
    async fn a_second_press_adds_nothing_and_says_so() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        f.press("films=428495,788977").await;
        let first = f.listed().await;
        let woken = f.app.reconcile_nudge.subscribe();
        let leads_to = f.press("films=428495,788977").await;
        assert_eq!(leads_to, format!("{PAGE}?added="));
        assert_eq!(f.listed().await, first);
        assert!(!woken.has_changed().unwrap());
        let (_, body) = f.get(&leads_to).await;
        let says = "Those films were already on your list, so nothing changed.";
        assert_eq!(notices(&body), [(false, says.to_string())]);
        assert_page_wording(&body, "The Cairo Trilogy");
    }

    #[tokio::test]
    async fn a_film_listed_meanwhile_keeps_its_entry() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        list(&f.store, &f.sam, MediaType::Movie, 428495, true).await;
        let kept = f.listed().await;
        let leads_to = f.press("films=428495,788977").await;
        assert_eq!(leads_to, format!("{PAGE}?added=788977"));
        let after = f.listed().await;
        assert_eq!(after.len(), 2);
        assert_eq!(after[0], kept[0]);
        let (_, body) = f.get(&leads_to).await;
        let says = "Added 1 film to your list.";
        assert_eq!(notices(&body), [(true, says.to_string())]);
    }

    #[tokio::test]
    async fn the_notice_counts_only_films_that_are_on_the_list() {
        let f = fixture(200, CAIRO).await;
        // Nothing is on the list, so nothing was on it already.
        let (_, body) = f.get(&format!("{PAGE}?added=")).await;
        assert_eq!(notices(&body), []);
        for id in [428495, 788977] {
            list(&f.store, &f.sam, MediaType::Movie, id, false).await;
        }
        for (added, says) in [
            ("428495,788977", Some("Added 2 films to your list.")),
            ("428495", Some("Added 1 film to your list.")),
            ("428495,1220566", None),
            ("428495,x", None),
            ("428495,", None),
        ] {
            let (status, body) = f.get(&format!("{PAGE}?added={added}")).await;
            assert_eq!(status, StatusCode::OK, "{added}");
            let drawn: Vec<(bool, String)> = says
                .map(|says| (true, says.to_string()))
                .into_iter()
                .collect();
            assert_eq!(notices(&body), drawn, "{added}");
        }
        // It stands under the name.
        let (_, body) = f.get(&format!("{PAGE}?added=428495")).await;
        let heading = r#"<h1>The Cairo Trilogy</h1><p class="notice good" role="status">"#;
        assert!(body.contains(heading), "{body}");
        assert_page_wording(&body, "The Cairo Trilogy");
    }

    /// Films a person lists that are not in the collection say nothing of a press on its page.
    #[tokio::test]
    async fn the_notice_that_nothing_changed_needs_a_film_of_the_collection_on_the_list() {
        let f = fixture(200, CAIRO).await;
        let nothing_added = format!("{PAGE}?added=");
        list(&f.store, &f.sam, MediaType::Movie, 9, false).await;
        let (_, body) = f.get(&nothing_added).await;
        assert_eq!(notices(&body), []);
        list(&f.store, &f.sam, MediaType::Movie, 1220566, false).await;
        let (_, body) = f.get(&nothing_added).await;
        let says = "Those films were already on your list, so nothing changed.";
        assert_eq!(notices(&body), [(false, says.to_string())]);
    }

    /// One press gives its films one time, so an address that names films added at two times is
    /// not that of a press. A press's own address keeps its notice when it is loaded again.
    #[tokio::test]
    async fn the_notice_names_only_films_added_together() {
        let f = fixture(200, CAIRO).await;
        list(&f.store, &f.sam, MediaType::Movie, 428495, false).await;
        let leads_to = f.press("films=788977,1220566").await;
        for _ in 0..2 {
            let (_, body) = f.get(&leads_to).await;
            let says = "Added 2 films to your list.".to_string();
            assert_eq!(notices(&body), [(true, says)]);
        }
        let (_, body) = f.get(&format!("{PAGE}?added=428495,788977")).await;
        assert_eq!(notices(&body), []);
    }

    /// Without TMDB's answer the page does not know which films are in the collection, so it does
    /// not say that they were on the list already. Its link asks again, and that page says it.
    #[tokio::test]
    async fn a_press_is_still_said_when_tmdb_gives_no_answer() {
        let f = fixture(401, "{}").await;
        for id in [428495, 788977] {
            list(&f.store, &f.sam, MediaType::Movie, id, false).await;
        }
        for (added, says) in [
            ("428495%2C788977", Some("Added 2 films to your list.")),
            ("", None),
        ] {
            let path = format!("{PAGE}?added={added}");
            let (status, body) = f.get(&path).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            let drawn: Vec<(bool, String)> = says
                .map(|says| (true, says.to_string()))
                .into_iter()
                .collect();
            assert_eq!(notices(&body), drawn, "{added}");
            let again = format!(r#"<a href="{path}">Try again.</a>"#);
            assert!(body.contains(&again), "{body}");
            assert_wording_naming(&body, COLLECTION_WORDS);
        }
    }

    /// A TMDB that knows [`CAIRO`], and answers a film's details with `status` and `details`.
    async fn tmdb_with_details(status: u16, details: &'static str) -> Loopback {
        serve_fn(move |request| {
            if request.contains("/movie/") {
                Reply::json(status, details)
            } else {
                Reply::json(200, CAIRO)
            }
        })
        .await
    }

    /// The page was drawn, and the daily maintenance has since deleted the record of the second
    /// film, which nothing names. The first film's record holds an IMDB id, so it stays.
    async fn drawn_and_maintained(f: &Fixture) {
        let nile = TitleRecord {
            title: "The Nile Hilton Incident".into(),
            imdb_id: Some("tt5540188".into()),
            ..Default::default()
        };
        let put = f.store.put_title(MediaType::Movie, 428495, nile).await;
        put.unwrap();
        f.get(PAGE).await;
        assert_eq!(f.store.prune_unnamed_titles().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn a_film_whose_record_is_gone_is_read_again() {
        let details = r#"{"title":"Cairo Conspiracy","release_date":"2022-05-20",
            "external_ids":{"imdb_id":"tt9680440"}}"#;
        let tmdb = tmdb_with_details(200, details).await;
        let f = fixture_waiting(tmdb, Duration::from_secs(5)).await;
        drawn_and_maintained(&f).await;
        let leads_to = f.press("films=428495,788977").await;
        assert_eq!(leads_to, format!("{PAGE}?added=428495%2C788977"));
        assert_eq!(f.asked(), ["/collection/1729197", "/movie/788977"]);
        assert_eq!(f.listed().await.len(), 2);
        let read = f.store.get_title(MediaType::Movie, 788977).await.unwrap();
        assert_eq!(read.imdb_id.as_deref(), Some("tt9680440"));
    }

    #[tokio::test]
    async fn a_press_that_cannot_read_a_film_adds_none() {
        let tmdb = tmdb_with_details(500, "{}").await;
        let f = fixture_waiting(tmdb, Duration::from_secs(1)).await;
        drawn_and_maintained(&f).await;
        let (status, _, body) = f.post(ADD, "films=428495,788977").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let says = "That title could not be found, or its details could not be read. Try again.";
        assert!(body.contains(says), "{body}");
        let back = format!(r#"<a href="{PAGE}">Back to the page you came from.</a>"#);
        assert!(body.contains(&back), "{body}");
        assert!(f.listed().await.is_empty());
        assert_wording(&body);
    }

    /// Of many films whose records are gone, TMDB is asked for a few at a time, so a press it never
    /// answers holds few places in the client's pacing, and it still ends at the page's bound.
    #[tokio::test]
    async fn a_press_reads_missing_films_a_few_at_a_time() {
        let silent = serve_fn_or_hold(|_| None).await;
        let f = fixture_waiting(silent, Duration::from_secs(2)).await;
        let ids: Vec<String> = (1..=30).map(|id| id.to_string()).collect();
        let form = format!("films={}", ids.join(","));
        let pressed = tokio::time::timeout(Duration::from_secs(4), f.post(ADD, &form)).await;
        let (status, _, _) = pressed.expect("the press ends at the page's bound");
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(f.asked().len(), 4, "{:?}", f.asked());
        assert!(f.listed().await.is_empty());
    }

    /// The films go on the list in one commit: when only one more can be made they are all there,
    /// and when none can, none is.
    #[tokio::test]
    async fn a_press_makes_one_commit_for_all_its_films() {
        for commits in [0, 1] {
            let (store, switch) = fail_after_arm_store();
            let tmdb = serve_fn(|_| Reply::json(200, CAIRO)).await;
            let f = fixture_on(store, tmdb, Duration::from_secs(5)).await;
            f.get(PAGE).await;
            let per_commit = syncs_per_commit(&f.store, &switch).await;
            switch.arm_after(commits, per_commit);
            let (status, _, _) = f.post(ADD, "films=428495,788977,1220566").await;
            switch.disarm();
            let stored = switch.reopen().all_list_entries().await.len();
            let (expected, films) = match commits {
                0 => (StatusCode::INTERNAL_SERVER_ERROR, 0),
                _ => (StatusCode::SEE_OTHER, 3),
            };
            assert_eq!((status, stored), (expected, films), "{commits} commits");
        }
    }

    /// A browser that goes away while the films are being written drops the request. The films
    /// are on the list then, so DMM still forgets their misses and looks for them at once.
    #[tokio::test]
    async fn a_press_whose_browser_goes_away_is_finished() {
        let (store, switch) = fail_after_arm_store();
        let tmdb = serve_fn(|_| Reply::json(200, CAIRO)).await;
        let f = fixture_on(store, tmdb, Duration::from_secs(5)).await;
        f.get(PAGE).await;
        for id in [428495, 788977] {
            let missed = f.store.record_fetch_miss(movie_slot(id), 50).await;
            missed.unwrap();
        }
        let mut woken = f.app.reconcile_nudge.subscribe();
        switch.hold_commits();
        let writing = async {
            while !switch.commit_held() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            _ = f.post(ADD, "films=428495,788977") => panic!("the write is held"),
            reached = tokio::time::timeout(Duration::from_secs(10), writing) => {
                reached.expect("the press writes the films");
            }
        }
        switch.release_commits();
        tokio::time::timeout(Duration::from_secs(5), woken.changed())
            .await
            .expect("the reconcile job is woken")
            .unwrap();
        assert_eq!(f.listed().await.len(), 2);
        assert!(f.store.all_fetch_misses().await.is_empty());
    }

    /// The page was drawn before the row went bad, since it draws no button beside one it cannot
    /// read.
    #[tokio::test]
    async fn a_press_that_cannot_read_the_watch_state_adds_none() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        f.store
            .put_raw_watch_row(&f.sam.id, MediaType::Movie, 788977, b"from a later build");
        let (status, _, body) = f.post(ADD, "films=428495,788977").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let says = "The library could not be read. Try again.";
        assert!(body.contains(says), "{body}");
        assert!(f.listed().await.is_empty());
        assert_wording(&body);
    }

    /// An add reads TMDB before it takes the user-changes lock, and an admin can remove the person
    /// meanwhile. Neither the button nor an add of one title then writes entries nobody could take
    /// off. The test holds the lock, so the user is gone when the add takes it.
    #[tokio::test]
    async fn an_add_for_a_user_removed_meanwhile_writes_nothing() {
        for (path, form) in [
            (ADD, "films=788977"),
            ("/ui/list/add", "media_type=m&tmdb_id=788977"),
        ] {
            let details = r#"{"title":"Cairo Conspiracy","release_date":"2022-05-20"}"#;
            let tmdb = tmdb_with_details(200, details).await;
            let f = fixture_waiting(tmdb, Duration::from_secs(5)).await;
            let guard = crate::users::user_changes_guard().await;
            let removed = async {
                while f.asked().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                f.store.remove_user(f.sam.id.clone(), 5).await.unwrap();
                drop(guard);
            };
            let both = async { tokio::join!(f.post(path, form), removed) };
            let ((status, _, body), ()) = tokio::time::timeout(Duration::from_secs(20), both)
                .await
                .unwrap_or_else(|_| panic!("{path}: no answer"));
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
            assert!(body.contains("That user no longer exists."), "{body}");
            assert!(f.store.all_list_entries().await.is_empty(), "{path}");
        }
    }

    #[tokio::test]
    async fn a_film_watched_since_the_page_was_drawn_starts_a_rewatch() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        played(&f.store, &f.sam, MediaType::Movie, 428495, &[(0, 0)], 1_000).await;
        f.press("films=428495,788977").await;
        let entries = f.listed().await;
        assert_eq!(entries[0].counts_from, Some(entries[0].added_at));
        assert_eq!(entries[1].counts_from, None);
    }

    #[tokio::test]
    async fn a_form_with_no_films_or_a_wrong_one_is_refused() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        let many = |n: u64| {
            (1..=n)
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        for form in [
            "",
            "films=",
            "films=1,x",
            "films=428495,",
            "films=%2B1",
            &format!("films={}", many(501)),
        ] {
            let (status, _, body) = f.post(ADD, form).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{form}");
            assert!(body.contains("The form sent could not be read."), "{form}");
            assert_wording(&body);
        }
        assert!(f.listed().await.is_empty());
        assert_eq!(film_ids(&many(500)).map(|ids| ids.len()), Some(500));
        // A film named twice is one film.
        assert_eq!(film_ids("3,1,3"), Some(vec![3, 1]));
    }

    /// The button's address takes a form and nothing else, and the page's takes none.
    #[tokio::test]
    async fn the_page_is_read_and_the_buttons_address_is_posted_to() {
        let f = fixture(200, CAIRO).await;
        f.get(PAGE).await;
        assert_eq!(f.get(ADD).await.0, StatusCode::NOT_FOUND);
        let form = "films=428495";
        for path in [
            PAGE,
            "/ui/collection/add",
            "/ui/collection/abc/add",
            "/ui/collection/1729197/add/",
        ] {
            let (status, _, _) = f.post(path, form).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
        assert!(f.listed().await.is_empty());
    }

    #[test]
    fn a_collections_address_is_made_and_known() {
        assert_eq!(collection_path(1729197), PAGE);
        assert!(is_collection_path(PAGE));
        assert!(!is_collection_path("/ui/collections"));
        assert!(!is_collection_path("/ui/title/m/1"));
    }
}
