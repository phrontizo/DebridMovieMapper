//! The web UI, served under `/ui` on the WebDAV listener.
//!
//! Every request passes the browser guards first: the `Host` allowlist (DNS rebinding) and, for a
//! POST, the same-origin check (cross-site form posts). The static files are open, and so is the
//! Jellyfin webhook, which a secret in its path protects ([`UiService::webhook`]). Until first-start
//! setup is finished, the setup pages are open too and every other route leads to them; afterwards
//! the sign-in routes are open and every other route needs a session. Every response carries the
//! headers `http::harden` adds, among them a content security policy that allows only the
//! service's own files and refuses framing.

#[cfg(test)]
mod browser;
pub(crate) mod html;
pub(crate) mod http;
pub(crate) mod model;
pub(crate) mod pages;

use crate::app_state::AppState;
use crate::auth::SignInThrottle;
use crate::jellyfin_sync::{apply_event, is_jellyfin_id, WEBHOOK_SECRET};
use crate::users::UserRecord;
use dav_server::body::Body;
use http::{host_is_allowed, is_cross_origin, redirect, FormError};
use hyper::header::{self, HeaderMap};
use hyper::{Method, Request, Response, StatusCode};
use maud::html;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use tracing::{debug, warn};

/// The cookie that carries the session token.
pub const SESSION_COOKIE: &str = "dmm_session";

const APP_CSS: &str = include_str!("static/app.css");
const APP_JS: &str = include_str!("static/app.js");
/// TMDB's logo, which the About page shows as TMDB's terms ask.
const TMDB_LOGO: &str = include_str!("static/tmdb.svg");

/// The fingerprints of the stylesheet and the script this build serves (`http::fingerprint`),
/// worked out once.
static APP_CSS_FINGERPRINT: LazyLock<String> = LazyLock::new(|| http::fingerprint(APP_CSS));
static APP_JS_FINGERPRINT: LazyLock<String> = LazyLock::new(|| http::fingerprint(APP_JS));

/// The address every page links the stylesheet at: its path, with its fingerprint as `v`, so a
/// new build's page asks for an address no browser has kept.
pub(crate) fn app_css_href() -> String {
    format!("/ui/static/app.css?v={}", *APP_CSS_FINGERPRINT)
}

/// The address every page links the script at, as [`app_css_href`] links the stylesheet.
pub(crate) fn app_js_href() -> String {
    format!("/ui/static/app.js?v={}", *APP_JS_FINGERPRINT)
}

/// Whether a path belongs to the UI: `/ui` or anything under `/ui/`, and not a sibling such as `/uix`.
pub fn is_ui_path(p: &str) -> bool {
    p == "/ui" || p.starts_with("/ui/")
}

/// Answers every `/ui` request.
#[derive(Clone)]
pub struct UiService {
    app: AppState,
    throttle: Arc<SignInThrottle>,
    /// The watch reading the setup pages share (`pages::setup`).
    setup_watch: Arc<tokio::sync::Mutex<Option<pages::setup::HeldWatch>>>,
    /// Held while a setup page reads, changes and writes the draft, so two forms sent together
    /// cannot lose one another's change.
    setup_draft: Arc<tokio::sync::Mutex<()>>,
    /// The posters fetched from TMDB, kept in memory.
    posters: Arc<pages::library::PosterCache>,
    /// The answers of the checks of what is available for a title, and the one check that may run.
    checks: Arc<pages::title::AvailabilityChecks>,
    /// The moves to another debrid account or Jellyfin server that wait for an admin's
    /// confirmation on the Settings page, in memory only.
    moves: Arc<pages::settings::PendingMoves>,
    /// How long a page waits for TMDB: [`pages::TMDB_WAIT`], or less in a test.
    tmdb_wait: std::time::Duration,
}

/// A signed-in request, handed to every page.
pub(crate) struct Ctx {
    pub app: AppState,
    /// The configuration as it was when the request came in, taken once
    /// (`ConfigHandle::get`): a page reads every value it shows from this snapshot, so a save
    /// that lands while it is drawn cannot give one page two values of a setting.
    pub config: Arc<crate::config::Config>,
    pub user: UserRecord,
    /// The request's time, in seconds since the Unix epoch.
    pub now: u64,
    /// The scheme and host the browser used for the request (`http::request_origin`), for an
    /// address the page shows in full.
    pub origin: Option<String>,
    /// The posters already fetched.
    pub(crate) posters: Arc<pages::library::PosterCache>,
    /// The checks of what is available for a title.
    pub(crate) checks: Arc<pages::title::AvailabilityChecks>,
    /// The moves waiting for an admin's confirmation (`pages::settings::PendingMoves`).
    pub(crate) moves: Arc<pages::settings::PendingMoves>,
    /// How long the page waits for TMDB at most ([`pages::TMDB_WAIT`]).
    pub(crate) tmdb_wait: std::time::Duration,
}

impl UiService {
    pub fn new(app: AppState) -> Self {
        Self {
            app,
            throttle: Arc::new(SignInThrottle::new()),
            setup_watch: Arc::new(tokio::sync::Mutex::new(None)),
            setup_draft: Arc::new(tokio::sync::Mutex::new(())),
            posters: Arc::new(pages::library::PosterCache::new(
                pages::library::POSTER_CACHE_BYTES,
            )),
            checks: Arc::new(pages::title::AvailabilityChecks::new(
                pages::title::CHECK_WAIT,
            )),
            moves: Arc::new(pages::settings::PendingMoves::new()),
            tmdb_wait: pages::TMDB_WAIT,
        }
    }

    /// This service with its pages waiting `wait` for TMDB at most, so a test of the bound need
    /// not wait [`pages::TMDB_WAIT`].
    #[cfg(test)]
    pub(crate) fn with_tmdb_wait(mut self, wait: std::time::Duration) -> Self {
        self.tmdb_wait = wait;
        self
    }

    /// Answer one `/ui` request.
    pub async fn handle<B>(&self, req: Request<B>) -> Response<Body>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: bytes::Buf + Send,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let mut resp = self.respond(req).await;
        // Every page sets these already. Setting them again here means no route can leave them out.
        http::harden(resp.headers_mut());
        resp
    }

    async fn respond<B>(&self, req: Request<B>) -> Response<Body>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: bytes::Buf + Send,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        // The request's one reading of the configuration, which every check and page below uses.
        let config = self.app.config.get();

        // DNS rebinding: a page on an attacker's domain whose name now resolves to this server is
        // same-origin as far as the browser knows, so only its Host gives it away. A request with
        // no Host header isn't from a browser.
        if let Some(host) = req.headers().get(header::HOST) {
            let allowed = host
                .to_str()
                .is_ok_and(|h| host_is_allowed(h, &config.watchlist.ui_allowed_hosts));
            if !allowed {
                warn!(
                    "Rejecting {method} {} for Host {host:?}: not a local-network name \
                     (add it to UI_ALLOWED_HOSTS to allow it)",
                    logged_path(&path)
                );
                return pages::message(
                    StatusCode::MISDIRECTED_REQUEST,
                    None,
                    "Host name not accepted",
                    html! { "This host name is not accepted. Add it to UI_ALLOWED_HOSTS to use it." },
                );
            }
        }

        // A cross-site form post, checked for every POST before any route runs, sign-in and
        // sign-out included.
        if method == Method::POST && is_cross_origin(&req) {
            let headers = req.headers();
            warn!(
                "Rejecting cross-origin POST to {}: Origin {:?}, Host {:?}, Sec-Fetch-Site {:?} \
                 (behind a reverse proxy, forward the browser's Host header unchanged)",
                logged_path(&path),
                headers.get(header::ORIGIN),
                headers.get(header::HOST),
                headers.get("sec-fetch-site"),
            );
            return pages::message(
                StatusCode::FORBIDDEN,
                None,
                "Request refused",
                html! { "The form was sent from another site, so it was refused." },
            );
        }

        let now = crate::now_unix_secs();
        // The stylesheet and the script answer for their path whatever the query says; the query
        // only decides how long the browser may keep the answer.
        let query = req.uri().query();
        match (&method, path.as_str()) {
            (&Method::GET, "/ui/static/app.css") => {
                return http::fingerprinted_asset(
                    "text/css; charset=utf-8",
                    APP_CSS,
                    &APP_CSS_FINGERPRINT,
                    query,
                )
            }
            (&Method::GET, "/ui/static/app.js") => {
                return http::fingerprinted_asset(
                    "text/javascript; charset=utf-8",
                    APP_JS,
                    &APP_JS_FINGERPRINT,
                    query,
                )
            }
            (&Method::GET, "/ui/static/tmdb.svg") => {
                return http::asset("image/svg+xml", TMDB_LOGO)
            }
            _ => {}
        }

        // Until first-start setup is finished, every page leads to it; afterwards it is gone. A
        // mark that cannot be read is not taken for an unfinished setup.
        let setup_finished = match self.app.store.try_setup_finished_at().await {
            Ok(at) => at.is_some(),
            Err(e) => {
                warn!("A UI request could not read whether first-start setup is finished: {e}");
                return store_unreadable();
            }
        };
        // The webhook needs no session, and does not lead to setup.
        if let Some(given) = path.strip_prefix(WEBHOOK_PATH) {
            return self.webhook(req, given, setup_finished, now).await;
        }
        if pages::setup::is_setup_path(&path) {
            if setup_finished {
                return redirect(pages::HOME);
            }
            return pages::setup::handle(self, req, now, config).await;
        }
        if !setup_finished {
            return redirect("/ui/setup");
        }

        match (&method, path.as_str()) {
            (&Method::GET, "/ui/signin") => {
                let signed_in = match self.session_user(req.headers(), now).await {
                    Ok(user) => user.is_some(),
                    Err(()) => return store_unreadable(),
                };
                let jellyfin = self.app.jellyfin_client.get().is_some();
                return pages::signin::show(req.uri().query(), signed_in, jellyfin);
            }
            (&Method::POST, "/ui/signin") => return pages::signin::submit(self, req, now).await,
            (&Method::POST, "/ui/signout") => {
                return pages::signin::sign_out(&self.app.store, req.headers()).await
            }
            _ => {}
        }

        let user = match self.session_user(req.headers(), now).await {
            Ok(user) => user,
            Err(()) => return store_unreadable(),
        };
        let Some(user) = user else {
            if method == Method::GET {
                let back = req
                    .uri()
                    .path_and_query()
                    .map_or(path.as_str(), |pq| pq.as_str());
                let back: String = form_urlencoded::byte_serialize(back.as_bytes()).collect();
                return redirect(&format!("/ui/signin?next={back}"));
            }
            return pages::message(
                StatusCode::UNAUTHORIZED,
                None,
                "Signed out",
                html! { "You are not signed in. " a href="/ui/signin" { "Sign in" } " and try again." },
            );
        };
        pages::signed_in(
            Ctx {
                app: self.app.clone(),
                config,
                user,
                now,
                origin: http::request_origin(req.headers()),
                posters: self.posters.clone(),
                checks: self.checks.clone(),
                moves: self.moves.clone(),
                tmdb_wait: self.tmdb_wait,
            },
            req,
        )
        .await
    }

    /// The user whose session the request's cookie names. A session that has expired, whose user
    /// no longer exists, or whose `credentials_version` is not the user's (their credentials
    /// changed after it was opened), is no session, and its row is removed. `Err` when the
    /// session's user cannot be read ([`Store::try_get_user`]): the failure is logged at warn and
    /// the session is left as it is, so a fault in reading the users signs nobody out.
    async fn session_user(&self, headers: &HeaderMap, now: u64) -> Result<Option<UserRecord>, ()> {
        let Some(token) = http::cookie(headers, SESSION_COOKIE) else {
            return Ok(None);
        };
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let Some(session) = self.app.store.get_session(token.to_string()).await else {
            return Ok(None);
        };
        if session.expires_at > now {
            match self.app.store.try_get_user(session.user_id).await {
                Ok(Some(user)) if user.credentials_version == session.credentials_version => {
                    return Ok(Some(user));
                }
                Ok(_) => {}
                Err(e) => {
                    warn!("A session's user could not be read: {e}");
                    return Err(());
                }
            }
        }
        if let Err(e) = self.app.store.remove_session(token.to_string()).await {
            warn!("Could not remove a session that has ended: {e}");
        }
        Ok(None)
    }

    /// `POST /ui/api/jellyfin/webhook/{secret}`: an event from Jellyfin's Webhook plugin, `given`
    /// being what the path holds after [`WEBHOOK_PATH`]. It needs no session; the secret protects
    /// it, and nothing logged here holds the path or the secret.
    ///
    /// It answers 404 to any other method, before setup is finished, without a Jellyfin client,
    /// with no secret stored, and to a secret that does not match. The body is JSON of at most
    /// `MAX_FORM_BYTES` (413 past that) with the string fields `UserId` and `ItemId`, each a
    /// Jellyfin id ([`is_jellyfin_id`]), and anything else answers 400 before Jellyfin is asked.
    /// An event whose `SaveReason` is the string `PlaybackProgress` answers 204 and is neither
    /// applied nor counted: Jellyfin saves that way about every ten seconds of each stream, and the
    /// stop event and the save at the end carry what matters. Otherwise it answers 204 whatever
    /// [`apply_event`] returns, and only an event it applied moves `AppState::jellyfin_events` on
    /// to the request's time (`fetch_max`, so an event that finishes late never moves it back): an
    /// unknown user or item, or a failure (logged at warn), leaves it as it was.
    async fn webhook<B>(
        &self,
        req: Request<B>,
        given: &str,
        setup_finished: bool,
        now: u64,
    ) -> Response<Body>
    where
        B: hyper::body::Body,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        if req.method() != Method::POST
            || !setup_finished
            || self.app.jellyfin_client.get().is_none()
        {
            return pages::not_found(None);
        }
        let stored = self
            .app
            .store
            .ui_setting(WEBHOOK_SECRET)
            .await
            .unwrap_or_default();
        if stored.is_empty() || !secrets_match(given, &stored) {
            debug!("Refused a Jellyfin webhook request whose secret does not match");
            return pages::not_found(None);
        }
        let body = match http::read_body(req.into_body(), http::MAX_FORM_BYTES).await {
            Ok(body) => body,
            Err(FormError::TooLarge) => {
                return pages::message(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    None,
                    "Event too large",
                    html! { "The event sent was larger than DMM accepts." },
                )
            }
            Err(FormError::Malformed) => return unreadable_event(),
        };
        let event = match serde_json::from_slice::<WebhookEvent>(&body) {
            Ok(event) if is_jellyfin_id(&event.user_id) && is_jellyfin_id(&event.item_id) => event,
            _ => return unreadable_event(),
        };
        if event
            .save_reason
            .as_ref()
            .and_then(serde_json::Value::as_str)
            == Some("PlaybackProgress")
        {
            return no_content();
        }
        match apply_event(&self.app, &event.user_id, &event.item_id, now).await {
            Ok(true) => {
                self.app.jellyfin_events.fetch_max(now, Ordering::SeqCst);
            }
            Ok(false) => debug!("A Jellyfin webhook event named a user or item that is not known"),
            Err(e) => warn!("A Jellyfin webhook event could not be applied: {e}"),
        }
        no_content()
    }
}

/// The plain page a request gets when what every request reads (whether setup is finished, the
/// session's user) cannot be read. It changes nothing.
fn store_unreadable() -> Response<Body> {
    pages::message(
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
        "Library unavailable",
        html! { "The library could not be read. Try again." },
    )
}

/// An empty 204.
fn no_content() -> Response<Body> {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    resp
}

/// Where Jellyfin's Webhook plugin sends its events: this path, then the secret.
pub(crate) const WEBHOOK_PATH: &str = "/ui/api/jellyfin/webhook/";

/// `path` as a log line may show it. A path that contains `webhook` in any case may carry the
/// webhook's secret, even one an admin mistyped or re-cased that does not reach the webhook, so it
/// is not shown; any other path is shown as it is.
fn logged_path(path: &str) -> &str {
    if path.to_ascii_lowercase().contains("webhook") {
        "(a webhook path, not logged)"
    } else {
        path
    }
}

/// The fields of a Webhook plugin event that the service reads. It ignores the others.
#[derive(serde::Deserialize)]
struct WebhookEvent {
    #[serde(rename = "UserId")]
    user_id: String,
    #[serde(rename = "ItemId")]
    item_id: String,
    /// Why Jellyfin saved the user data, for a User Data Saved event. Any JSON value, so one that
    /// is not a string is handled as an event with no reason.
    #[serde(rename = "SaveReason")]
    save_reason: Option<serde_json::Value>,
}

/// The answer to a webhook body that is not JSON with a `UserId` and an `ItemId` that are
/// Jellyfin ids. What it held is not logged.
fn unreadable_event() -> Response<Body> {
    debug!("Refused a Jellyfin webhook event without a UserId and an ItemId that are Jellyfin ids");
    pages::message(
        StatusCode::BAD_REQUEST,
        None,
        "Event not readable",
        html! { "The event sent has no UserId and ItemId that are Jellyfin ids." },
    )
}

/// Whether `given` is `stored`, compared in constant time. Every byte position up to the longer
/// of the two is compared, and the difference in length is folded into the result instead of
/// being checked first, so how long the comparison takes says nothing about how much of `given`
/// was right.
fn secrets_match(given: &str, stored: &str) -> bool {
    let (given, stored) = (given.as_bytes(), stored.as_bytes());
    let mut diff = given.len() ^ stored.len();
    for i in 0..given.len().max(stored.len()) {
        let a = given.get(i).copied().unwrap_or(0);
        let b = stored.get(i).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    std::hint::black_box(diff) == 0
}

/// Requests, responses and a UI before setup, for the UI's tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{UiService, SESSION_COOKIE};
    use crate::app_state::AppState;
    use crate::auth::new_token;
    use crate::jellyfin_client::JellyfinClient;
    use crate::provider::{DebridProvider, MockProvider};
    use crate::setup::{SetupDraft, SETUP_DRAFT};
    use crate::store::Store;
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::users::{add_user, NewUser, Role, SessionRecord, UserRecord};
    use bytes::Bytes;
    use dav_server::body::Body;
    use http_body_util::Full;
    use hyper::{Method, Request, Response};
    use std::sync::Arc;

    pub(crate) type Req = Request<Full<Bytes>>;

    /// A same-origin request from a browser on `localhost:8080`.
    pub(crate) fn request(method: Method, path: &str, body: &[u8]) -> Req {
        Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8080")
            .header("origin", "http://localhost:8080")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Full::new(Bytes::copy_from_slice(body)))
            .unwrap()
    }

    pub(crate) fn get(path: &str) -> Req {
        request(Method::GET, path, b"")
    }

    pub(crate) fn post(path: &str, form: &str) -> Req {
        post_bytes(path, form.as_bytes())
    }

    pub(crate) fn post_bytes(path: &str, body: &[u8]) -> Req {
        request(Method::POST, path, body)
    }

    pub(crate) fn with_header(mut req: Req, name: &'static str, value: &str) -> Req {
        req.headers_mut().insert(name, value.parse().unwrap());
        req
    }

    pub(crate) async fn body_text(resp: Response<Body>) -> String {
        use futures_util::StreamExt;
        let mut body = resp.into_body();
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(out).unwrap()
    }

    pub(crate) fn location(resp: &Response<Body>) -> &str {
        resp.headers()["location"].to_str().unwrap()
    }

    /// The part of `body` from the first card that holds `name` to the end of that card.
    pub(crate) fn card_of<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body
            .match_indices("<article")
            .map(|(at, _)| at)
            .find(|at| {
                body[*at..]
                    .split("</article>")
                    .next()
                    .unwrap()
                    .contains(name)
            })
            .unwrap_or_else(|| panic!("no card for {name} in {body}"));
        body[at..].split("</article>").next().unwrap()
    }

    /// Each group of a watchlist page, in order: its heading, and the names on its cards in order.
    pub(crate) fn groups(body: &str) -> Vec<(String, Vec<String>)> {
        body.split(r#"<section class="group">"#)
            .skip(1)
            .map(|section| {
                let section = section.split("</section>").next().unwrap();
                let heading = section
                    .split("<h2>")
                    .nth(1)
                    .and_then(|h| h.split("</h2>").next())
                    .unwrap_or_else(|| panic!("no heading in {section}"))
                    .to_string();
                let names = section
                    .split(r#"<h3 class="name">"#)
                    .skip(1)
                    .map(|h3| {
                        // The name is the text of the link in the heading, before the year the
                        // link holds (finding 41 of the follow-up).
                        let link = h3.split("</a>").next().unwrap();
                        let text = &link[link.find('>').unwrap() + 1..];
                        text.split(r#" <span class="year">"#)
                            .next()
                            .unwrap()
                            .to_string()
                    })
                    .collect();
                (heading, names)
            })
            .collect()
    }

    /// A watch state change: `user` played `items` of the title to the end at `at`.
    pub(crate) async fn played(
        store: &Store,
        user: &UserRecord,
        media_type: crate::vfs::MediaType,
        id: u64,
        items: &[(u32, u32)],
        at: u64,
    ) {
        let updates = items
            .iter()
            .map(|(season, episode)| crate::watch_state::WatchUpdate {
                media_type: media_type.clone(),
                tmdb_id: id,
                item: crate::watch_state::ItemWatch {
                    season: *season,
                    episode: *episode,
                    played: true,
                    position_secs: 0,
                    last_played_at: Some(at),
                },
            })
            .collect();
        store.merge_watch(user.id.clone(), updates).await.unwrap();
    }

    /// A watch state change: `user` stopped the film `id` ten minutes in, at 1000.
    pub(crate) async fn partway(store: &Store, user: &UserRecord, id: u64) {
        let update = crate::watch_state::WatchUpdate {
            media_type: crate::vfs::MediaType::Movie,
            tmdb_id: id,
            item: crate::watch_state::ItemWatch {
                season: 0,
                episode: 0,
                played: false,
                position_secs: 600,
                last_played_at: Some(1_000),
            },
        };
        store
            .merge_watch(user.id.clone(), vec![update])
            .await
            .unwrap();
    }

    /// A user with the password "password1".
    pub(crate) async fn person(store: &Store, name: &str, role: Role) -> UserRecord {
        let new = NewUser {
            name: name.into(),
            role,
            password: Some("password1".into()),
            jellyfin: None,
        };
        add_user(store, new, 2).await.unwrap()
    }

    /// A new session for `user`, and its token.
    pub(crate) async fn session(store: &Store, user: &UserRecord) -> String {
        let token = new_token();
        let rec = SessionRecord {
            user_id: user.id.clone(),
            expires_at: crate::now_unix_secs() + 3600,
            credentials_version: 0,
        };
        store.put_session(token.clone(), rec).await.unwrap();
        token
    }

    /// `req` sent with the session cookie for `token`.
    pub(crate) fn signed(req: Req, token: &str) -> Req {
        with_header(req, "cookie", &format!("{SESSION_COOKIE}={token}"))
    }

    /// A UI over an empty library whose first-start setup is not finished, and whose first read
    /// of the library is done (`AppState::first_scan`).
    pub(crate) struct BeforeSetup {
        pub ui: UiService,
        pub store: Store,
        pub app: AppState,
    }

    /// [`BeforeSetup`], with a Jellyfin client for `jellyfin` (a base URL) when given.
    pub(crate) async fn before_setup(jellyfin: Option<&str>) -> BeforeSetup {
        before_setup_on(Store::in_memory(), jellyfin).await
    }

    /// [`before_setup`] over `store`.
    pub(crate) async fn before_setup_on(store: Store, jellyfin: Option<&str>) -> BeforeSetup {
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app =
            crate::tasks::test_support::app_before_setup(store.clone(), provider, None, false)
                .await;
        app.jellyfin_client.set(jellyfin.map(|base| {
            Arc::new(
                JellyfinClient::new(base.to_string(), "test-key".into(), "/media".into()).unwrap(),
            )
        }));
        app.first_scan
            .done
            .store(true, std::sync::atomic::Ordering::SeqCst);
        BeforeSetup {
            ui: UiService::new(app.clone()),
            store,
            app,
        }
    }

    /// Mark the stored draft's connections screen as sent and accepted, for a test that walks
    /// setup from the admin step and has no connection to test.
    pub(crate) async fn connections_accepted(store: &Store) {
        let mut draft = stored_draft(store).await;
        draft.connections_done = true;
        put_draft(store, &draft).await;
    }

    /// The draft as stored, or the empty one.
    pub(crate) async fn stored_draft(store: &Store) -> SetupDraft {
        store
            .ui_setting(SETUP_DRAFT)
            .await
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap_or_default()
    }

    pub(crate) async fn put_draft(store: &Store, draft: &SetupDraft) {
        store
            .set_ui_setting(SETUP_DRAFT, serde_json::to_string(draft).unwrap())
            .await
            .unwrap();
    }

    /// A fake Jellyfin on which `jf-sam` has played the first episode of each show in `shows`
    /// (TMDB ids), on 1 January 2026.
    pub(crate) async fn fake_jellyfin_with_episodes(shows: &[u64]) -> Loopback {
        let series: Vec<serde_json::Value> = shows
            .iter()
            .map(|id| serde_json::json!({"Id": format!("ser{id}"), "ProviderIds": {"Tmdb": id.to_string()}}))
            .collect();
        let episodes: Vec<serde_json::Value> = shows
            .iter()
            .map(|id| {
                serde_json::json!({
                    "Id": format!("ep{id}"), "Type": "Episode", "SeriesId": format!("ser{id}"),
                    "ParentIndexNumber": 1, "IndexNumber": 1,
                    "UserData": {"Played": true, "PlaybackPositionTicks": 0,
                                 "LastPlayedDate": "2026-01-01T00:00:00Z"}
                })
            })
            .collect();
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            let page = |items: &Vec<serde_json::Value>| {
                serde_json::json!({"Items": items, "TotalRecordCount": items.len()}).to_string()
            };
            if target == "/Users" {
                return Reply::json(200, r#"[{"Id":"jf-sam","Name":"sam"}]"#);
            }
            if target.contains("includeItemTypes=Series") {
                return Reply::json(200, page(&series));
            }
            if target.contains("userId=jf-sam") {
                return Reply::json(200, page(&episodes));
            }
            Reply::json(200, page(&Vec::new()))
        })
        .await
    }

    /// Each form `body` draws, in order, as its `action` and the words its pressed button shows
    /// while the form waits (`data-busy`), or `None` for a form that has none.
    pub(crate) fn busy_words(body: &str) -> Vec<(String, Option<String>)> {
        let form = regex::Regex::new(r"<form\b[^>]*>").unwrap();
        let attribute = |tag: &str, name: &str| {
            regex::Regex::new(&format!(r#"\s{name}="([^"]*)""#))
                .unwrap()
                .captures(tag)
                .map(|c| c[1].to_string())
        };
        form.find_iter(body)
            .map(|tag| {
                let tag = tag.as_str();
                (
                    attribute(tag, "action").unwrap_or_default(),
                    attribute(tag, "data-busy"),
                )
            })
            .collect()
    }

    /// The address of each form in `body` marked as one whose wait can rightly take minutes
    /// (`data-busy-long`), which `app.js` puts back after no time of its own.
    pub(crate) fn long_waits(body: &str) -> Vec<String> {
        let form = regex::Regex::new(r"<form\b[^>]*>").unwrap();
        let action = regex::Regex::new(r#"\saction="([^"]*)""#).unwrap();
        form.find_iter(body)
            .map(|tag| tag.as_str())
            .filter(|tag| tag.contains(" data-busy-long"))
            .map(|tag| {
                action
                    .captures(tag)
                    .map(|c| c[1].to_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The words the form with `action` in `body` shows while it waits, failing when `body` draws
    /// no such form or draws it more than once with different words.
    #[track_caller]
    pub(crate) fn busy_words_of(body: &str, action: &str) -> Option<String> {
        let mut words: Vec<Option<String>> = busy_words(body)
            .into_iter()
            .filter(|(a, _)| a == action)
            .map(|(_, w)| w)
            .collect();
        words.dedup();
        assert_eq!(words.len(), 1, "the forms to {action} in {body}");
        words.remove(0)
    }

    /// The value of the hidden `revision` field on a page, or "" when it has none.
    pub(crate) fn revision_on(body: &str) -> String {
        let marker = "name=\"revision\" value=\"";
        body.find(marker)
            .map(|at| {
                let rest = &body[at + marker.len()..];
                rest[..rest.find('"').unwrap_or(0)].to_string()
            })
            .unwrap_or_default()
    }

    /// A fake Jellyfin with the users `jf-sam` ("sam") and `jf-jo` ("jo"). `jf-sam` has played
    /// movie 1. With `fail_items`, the item listing answers 404, so every watch read fails.
    pub(crate) async fn fake_jellyfin(fail_items: bool) -> Loopback {
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            if target == "/Users" {
                return Reply::json(
                    200,
                    r#"[{"Id":"jf-sam","Name":"sam"},{"Id":"jf-jo","Name":"jo"}]"#,
                );
            }
            if fail_items {
                return Reply::json(404, "{}");
            }
            if target.contains("userId=jf-sam") && !target.contains("includeItemTypes=Series") {
                return Reply::json(
                    200,
                    r#"{"Items":[{"Id":"i1","Type":"Movie","ProviderIds":{"Tmdb":"1"},
                        "UserData":{"Played":true,"PlaybackPositionTicks":0,
                        "LastPlayedDate":"2026-01-01T00:00:00Z"}}],"TotalRecordCount":1}"#,
                );
            }
            Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#)
        })
        .await
    }

    /// A rule of the stylesheet: the at-rule whose block holds it (such as the dark theme's
    /// `@media (prefers-color-scheme: dark)`, or empty), its selectors, and its declarations.
    pub(crate) struct CssRule {
        pub(crate) at: String,
        pub(crate) selectors: String,
        pub(crate) body: String,
    }

    impl CssRule {
        /// The rule's selectors, each trimmed, joined by ", " on one line.
        pub(crate) fn selector_list(&self) -> String {
            self.selectors
                .split(',')
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(", ")
        }

        /// Whether `selector` is one of the rule's selectors.
        pub(crate) fn selects(&self, selector: &str) -> bool {
            self.selectors.split(',').any(|s| s.trim() == selector)
        }

        /// Each declaration of the rule, as its property and its value, trimmed.
        pub(crate) fn declarations(&self) -> Vec<(&str, &str)> {
            self.body
                .split(';')
                .filter_map(|d| d.split_once(':'))
                .map(|(p, v)| (p.trim(), v.trim()))
                .collect()
        }
    }

    /// Each rule of the stylesheet `css`, in order, its comments left out. A rule inside an
    /// at-rule's block, such as `@media`, is read as any other, with the at-rule it sits in, so
    /// the dark theme's rules and the narrow screens' are among them.
    pub(crate) fn css_rules(css: &str) -> Vec<CssRule> {
        let css = regex::Regex::new(r"(?s)/\*.*?\*/")
            .unwrap()
            .replace_all(css, "");
        let mut out = Vec::new();
        let (mut at, mut prelude, mut body, mut in_rule) =
            (String::new(), String::new(), String::new(), false);
        for c in css.chars() {
            match c {
                // An at-rule's block holds rules, which are read as they come.
                '{' if !in_rule && prelude.trim_start().starts_with('@') => {
                    at = prelude.trim().to_string();
                    prelude.clear();
                }
                '{' if !in_rule => in_rule = true,
                '}' if in_rule => {
                    out.push(CssRule {
                        at: at.clone(),
                        selectors: prelude.trim().to_string(),
                        body: std::mem::take(&mut body),
                    });
                    prelude.clear();
                    in_rule = false;
                }
                // The end of an at-rule's block.
                '}' => {
                    prelude.clear();
                    at.clear();
                }
                _ if in_rule => body.push(c),
                _ => prelude.push(c),
            }
        }
        out
    }

    /// The first rule of the stylesheet, outside any at-rule, whose one selector is `selector`.
    pub(crate) fn css_rule<'a>(rules: &'a [CssRule], selector: &str) -> &'a CssRule {
        rules
            .iter()
            .find(|r| r.at.is_empty() && r.selector_list() == selector)
            .unwrap_or_else(|| panic!("no rule for {selector} alone"))
    }

    /// The label of each filled button in `body`, in order, its markup left out: a screen's main
    /// action (`primary`) and the confirming button of a confirmation that deletes (`deletes`),
    /// wherever the class stands among the button's attributes and its other classes. Every other
    /// button is plain.
    pub(crate) fn filled_buttons(body: &str) -> Vec<String> {
        let button = regex::Regex::new(r#"(?s)<button\b([^>]*)>(.*?)</button>"#).unwrap();
        let filled =
            regex::Regex::new(r#"\bclass="(?:[^"]*\s)?(?:primary|deletes)(?:\s[^"]*)?""#).unwrap();
        let tags = regex::Regex::new(r"<[^>]*>").unwrap();
        button
            .captures_iter(body)
            .filter(|c| filled.is_match(&c[1]))
            .map(|c| tags.replace_all(&c[2], "").trim().to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::html::{layout, Nav};
    use super::http::{Form, MAX_FORM_BYTES};
    use super::test_support::*;
    use super::*;
    use crate::jellyfin_client::JellyfinClient;
    use crate::provider::{DebridProvider, MockProvider};
    use crate::setup::{RowChoice, SetupStep, SETUP_DRAFT};
    use crate::store::Store;
    use crate::users::{add_user, NewUser, Role, SessionRecord, UserRecord};
    use crate::vfs::MediaType;
    use hyper::{Response, StatusCode};
    use std::sync::Arc;

    fn with_session(req: Req, token: &str) -> Req {
        with_header(req, "cookie", &format!("{SESSION_COOKIE}={token}"))
    }

    fn form(text: &str) -> Form {
        Form::parse(text.as_bytes()).unwrap()
    }

    fn set_cookie(resp: &Response<Body>) -> Option<String> {
        resp.headers()
            .get("set-cookie")
            .map(|v| v.to_str().unwrap().to_string())
    }

    struct Fixture {
        ui: UiService,
        store: Store,
        sam: UserRecord,
    }

    /// A UI over an empty library with one user, Sam: an admin with the local password
    /// "password1" who is also linked to the Jellyfin account "sam". With `jellyfin`, the app has
    /// a Jellyfin client for that base URL.
    async fn fixture(jellyfin: Option<&str>) -> Fixture {
        let store = Store::in_memory();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = crate::tasks::test_support::test_app(store.clone(), provider, None, false).await;
        app.jellyfin_client.set(jellyfin.map(|base| {
            Arc::new(
                JellyfinClient::new(base.to_string(), "test-key".into(), "/media".into()).unwrap(),
            )
        }));
        let sam = add_user(
            &store,
            NewUser {
                name: "Sam".into(),
                role: Role::Admin,
                password: Some("password1".into()),
                jellyfin: Some(("jf-sam".into(), "sam".into())),
            },
            1,
        )
        .await
        .unwrap();
        Fixture {
            ui: UiService::new(app),
            store,
            sam,
        }
    }

    /// Sign Sam in and return the session token from the cookie.
    async fn sign_in_sam(ui: &UiService) -> String {
        let resp = ui
            .handle(post("/ui/signin", "name=Sam&password=password1"))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let cookie = set_cookie(&resp).expect("a session cookie");
        cookie["dmm_session=".len()..]
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    /// A sign-in reads the user and their password hash, then checks the password. When a reset
    /// lands between the two and ends the user's sessions, the sign-in still verifies against the
    /// old hash and stores its session afterwards; that session carries the old credentials
    /// version, so its next request is not signed in and its row is removed.
    #[tokio::test]
    async fn a_sign_in_that_verified_before_a_reset_does_not_survive_it() {
        let f = fixture(None).await;
        let checks = crate::auth::hold_password_checks().await;
        let signing_in = tokio::spawn({
            let ui = f.ui.clone();
            async move {
                ui.handle(post("/ui/signin", "name=Sam&password=password1"))
                    .await
            }
        });
        // Long enough for the sign-in to read Sam and reach the held password check.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        crate::users::set_password(&f.store, &f.sam.id, Some("password2"))
            .await
            .unwrap();
        f.store
            .remove_sessions_of(f.sam.id.clone(), None)
            .await
            .unwrap();
        drop(checks);
        let resp = signing_in.await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SEE_OTHER,
            "the old hash verified"
        );
        let cookie = set_cookie(&resp).expect("a session cookie");
        let token = cookie["dmm_session=".len()..]
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let resp = f.ui.handle(with_session(get("/ui/library"), &token)).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
        assert!(f.store.get_session(token).await.is_none());
    }

    /// An admin who changes their own password stays signed in with the session that sent the
    /// form, while their other sessions end.
    #[tokio::test]
    async fn an_admin_who_changes_their_own_password_stays_signed_in() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        let other = sign_in_sam(&f.ui).await;
        let resp =
            f.ui.handle(with_session(
                post(
                    &format!("/ui/users/{}/password", f.sam.id),
                    "password=password2",
                ),
                &token,
            ))
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=password&user={}", f.sam.id)
        );

        let resp = f.ui.handle(with_session(get("/ui/users"), &token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = f.ui.handle(with_session(get("/ui/users"), &other)).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fusers");
    }

    /// After a reset from the settings, Sam signs in with the new password and not the old one,
    /// and the session Sam had before it no longer signs in.
    #[tokio::test]
    async fn a_password_reset_from_the_settings_takes_the_new_password_and_ends_old_sessions() {
        let f = fixture(None).await;
        let before = sign_in_sam(&f.ui).await;
        crate::users::reset_password_from_settings(&f.store, "Sam", "n3w-secret-pass").await;

        let resp = f.ui.handle(with_session(get("/ui/users"), &before)).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fusers");
        let old =
            f.ui.handle(post("/ui/signin", "name=Sam&password=password1"))
                .await;
        assert_ne!(old.status(), StatusCode::SEE_OTHER);
        assert!(set_cookie(&old).is_none());
        let new =
            f.ui.handle(post("/ui/signin", "name=Sam&password=n3w-secret-pass"))
                .await;
        assert_eq!(new.status(), StatusCode::SEE_OTHER);
        assert!(set_cookie(&new).is_some());
    }

    /// When whether setup is finished cannot be read, every page answers 500 with a plain page,
    /// where it used to lead to setup's pages.
    #[tokio::test]
    async fn an_unreadable_setup_mark_answers_500_and_does_not_lead_to_setup() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        f.store
            .make_ui_table_unreadable(crate::store::UiTable::Meta);
        for path in ["/ui/library", "/ui/setup", "/ui/signin"] {
            let resp = f.ui.handle(with_session(get(path), &token)).await;
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            let body = body_text(resp).await;
            assert!(
                body.contains("The library could not be read. Try again."),
                "{path}: {body}"
            );
            super::html::wording::assert_wording(&body);
        }
    }

    /// When a session's user cannot be read, the request answers 500 and the session stays: a
    /// fault in reading the users does not sign anyone out.
    #[tokio::test]
    async fn an_unreadable_user_answers_500_and_keeps_the_session() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        f.store
            .make_ui_table_unreadable(crate::store::UiTable::Users);
        let resp = f.ui.handle(with_session(get("/ui/library"), &token)).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_text(resp).await;
        assert!(
            body.contains("The library could not be read. Try again."),
            "{body}"
        );
        assert!(f.store.get_session(token).await.is_some());
    }

    /// A session row an older build stored has no credentials version; it is accepted for a user
    /// whose version is 0, as every user's is until their credentials change.
    #[tokio::test]
    async fn a_session_stored_before_versions_is_accepted_for_a_user_at_version_0() {
        let f = fixture(None).await;
        assert_eq!(f.sam.credentials_version, 0);
        let token = crate::auth::new_token();
        let old = format!(
            r#"{{"user_id":"{}","expires_at":{}}}"#,
            f.sam.id,
            crate::now_unix_secs() + 3600
        );
        f.store.put_raw_session_row(&token, old.as_bytes());
        let resp = f.ui.handle(with_session(get("/ui/users"), &token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn ui_paths_are_ui_and_its_siblings_are_not() {
        for p in ["/ui", "/ui/", "/ui/signin", "/ui/static/app.css"] {
            assert!(is_ui_path(p), "{p}");
        }
        for p in ["/", "/uix", "/ui-old", "/Movies/ui", "/Ui"] {
            assert!(!is_ui_path(p), "{p}");
        }
    }

    #[tokio::test]
    async fn a_foreign_host_is_refused_with_421_and_a_cross_origin_post_with_403() {
        let f = fixture(None).await;
        // DNS rebinding: Host and Origin both name the attacker's domain, so only the Host
        // allowlist stops it, on every route, sign-in included.
        let rebound = |req: Req| {
            let req = with_header(req, "host", "rebind.attacker.example:8080");
            with_header(req, "origin", "http://rebind.attacker.example:8080")
        };
        for req in [
            get("/ui/signin"),
            get("/ui/library"),
            get("/ui/static/app.css"),
            post("/ui/signin", "name=Sam&password=password1"),
            post("/ui/signout", ""),
        ] {
            let path = req.uri().path().to_string();
            let resp = f.ui.handle(rebound(req)).await;
            assert_eq!(resp.status(), StatusCode::MISDIRECTED_REQUEST, "{path}");
            assert!(set_cookie(&resp).is_none(), "{path}");
        }

        // A cross-origin POST is refused before the route runs: sign-in sets no cookie, and
        // sign-out leaves the session in place.
        let token = sign_in_sam(&f.ui).await;
        let evil = |req: Req| with_header(req, "origin", "https://evil.example");
        let resp =
            f.ui.handle(evil(post("/ui/signin", "name=Sam&password=password1")))
                .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(set_cookie(&resp).is_none());
        let resp =
            f.ui.handle(evil(with_session(post("/ui/signout", ""), &token)))
                .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(f.store.get_session(token.clone()).await.is_some());
        let resp =
            f.ui.handle(with_header(
                with_session(post("/ui/signout", ""), &token),
                "sec-fetch-site",
                "cross-site",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(f.store.get_session(token).await.is_some());
    }

    #[tokio::test]
    async fn a_page_without_a_session_redirects_to_sign_in_with_the_path_to_return_to() {
        let f = fixture(None).await;
        let resp = f.ui.handle(get("/ui/library")).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
        // A cookie that names no session is no session.
        let resp =
            f.ui.handle(with_session(get("/ui/library"), &"0".repeat(64)))
                .await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
    }

    #[tokio::test]
    async fn a_post_without_a_session_answers_401() {
        let f = fixture(None).await;
        let resp =
            f.ui.handle(post("/ui/watchlist/add", "media_type=m&tmdb_id=1"))
                .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().get("location").is_none());
    }

    #[tokio::test]
    async fn signing_in_sets_a_session_cookie_that_opens_the_ui() {
        let f = fixture(None).await;
        let ui = &f.ui;
        let resp = ui
            .handle(post("/ui/signin", "name=Sam&password=password1"))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        // Signing in lands on the user's own watchlist (finding 16).
        assert_eq!(location(&resp), "/ui/watchlist");
        let cookie = resp.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(
            cookie.starts_with("dmm_session=")
                && cookie.contains("HttpOnly")
                && cookie.contains("SameSite=Strict")
                && cookie.contains("Path=/ui")
        );
        assert!(cookie.contains("Max-Age=2592000"), "{cookie}");
        assert!(!cookie.contains("Secure"), "{cookie}");
        let token = cookie["dmm_session=".len()..].split(';').next().unwrap();
        assert_eq!(
            ui.handle(with_session(get("/ui/signin"), token))
                .await
                .headers()["location"],
            "/ui/watchlist"
        );
        let stored = f.store.get_session(token.to_string()).await.unwrap();
        assert_eq!(stored.user_id, f.sam.id);
    }

    #[tokio::test]
    async fn the_cookie_is_secure_behind_a_tls_proxy() {
        let f = fixture(None).await;
        let resp =
            f.ui.handle(with_header(
                post("/ui/signin", "name=Sam&password=password1"),
                "x-forwarded-proto",
                "https",
            ))
            .await;
        assert!(set_cookie(&resp).unwrap().contains("; Secure"));
    }

    #[tokio::test]
    async fn a_wrong_password_shows_the_message_and_sets_no_cookie() {
        let f = fixture(None).await;
        let resp =
            f.ui.handle(post("/ui/signin", "name=Sam&password=wrongpass1"))
                .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(set_cookie(&resp).is_none());
        let body = body_text(resp).await;
        assert!(body.contains("Wrong name or password."));
        assert!(!body.contains("wrongpass1"), "the password is never echoed");
        assert!(
            body.contains("value=\"Sam\""),
            "the name is kept in the form"
        );
    }

    #[tokio::test]
    async fn an_unknown_name_reads_the_same_as_a_wrong_password() {
        let f = fixture(None).await;
        let wrong =
            f.ui.handle(post("/ui/signin", "name=Sam&password=wrongpass1"))
                .await;
        let unknown =
            f.ui.handle(post("/ui/signin", "name=Nobody&password=wrongpass1"))
                .await;
        assert_eq!(wrong.status(), unknown.status());
        let (wrong, unknown) = (body_text(wrong).await, body_text(unknown).await);
        assert_eq!(wrong.replace("Sam", "Nobody"), unknown);
    }

    #[tokio::test]
    async fn the_sixth_attempt_after_five_failures_is_refused() {
        let f = fixture(None).await;
        for _ in 0..5 {
            let resp =
                f.ui.handle(post("/ui/signin", "name=Sam&password=wrongpass1"))
                    .await;
            assert!(body_text(resp).await.contains("Wrong name or password."));
        }
        // Even the right password is refused while the name is locked.
        let resp =
            f.ui.handle(post("/ui/signin", "name=sam&password=password1"))
                .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(set_cookie(&resp).is_none());
        let body = body_text(resp).await;
        assert!(body.contains("Too many attempts. Try again in a minute."));
        assert!(!body.contains("Wrong name or password."));
    }

    #[tokio::test]
    async fn an_expired_session_is_treated_as_none() {
        let f = fixture(None).await;
        let token = crate::auth::new_token();
        f.store
            .put_session(
                token.clone(),
                SessionRecord {
                    user_id: f.sam.id.clone(),
                    expires_at: crate::now_unix_secs() - 1,
                    credentials_version: 0,
                },
            )
            .await
            .unwrap();
        let resp = f.ui.handle(with_session(get("/ui/library"), &token)).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
        let resp = f.ui.handle(with_session(get("/ui/signin"), &token)).await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the sign-in form, no redirect"
        );
        let resp =
            f.ui.handle(with_session(post("/ui/anything", ""), &token))
                .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(f.store.get_session(token).await.is_none());
    }

    #[tokio::test]
    async fn a_session_whose_user_is_gone_is_treated_as_none_and_removed() {
        let f = fixture(None).await;
        let token = crate::auth::new_token();
        f.store
            .put_session(
                token.clone(),
                SessionRecord {
                    user_id: "0123456789abcdef".into(),
                    expires_at: crate::now_unix_secs() + 3600,
                    credentials_version: 0,
                },
            )
            .await
            .unwrap();
        let resp = f.ui.handle(with_session(get("/ui/library"), &token)).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
        assert!(f.store.get_session(token).await.is_none());
    }

    #[tokio::test]
    async fn signing_out_removes_the_session_row_and_clears_the_cookie() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        let resp =
            f.ui.handle(with_session(post("/ui/signout", ""), &token))
                .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/signin");
        let cookie = set_cookie(&resp).unwrap();
        assert!(cookie.starts_with("dmm_session=;"), "{cookie}");
        assert!(cookie.contains("Max-Age=0") && cookie.contains("Path=/ui"));
        assert!(f.store.get_session(token.clone()).await.is_none());
        let resp = f.ui.handle(with_session(get("/ui/library"), &token)).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
        // Signing out with no session still lands on the sign-in page.
        let resp = f.ui.handle(post("/ui/signout", "")).await;
        assert_eq!(location(&resp), "/ui/signin");
    }

    #[tokio::test]
    async fn next_is_followed_only_when_it_is_a_ui_path() {
        let f = fixture(None).await;
        for (next, to) in [
            ("https%3A%2F%2Fevil.example", "/ui/watchlist"),
            ("https://evil.example", "/ui/watchlist"),
            ("%2F%2Fevil.example", "/ui/watchlist"),
            ("%2Fui%2F%2Fevil.example", "/ui/watchlist"),
            ("%2Fui%2F%5Cevil.example", "/ui/watchlist"),
            ("%2Fui", "/ui/watchlist"),
            // A dot segment could lead out of the UI, so it is no way back (L-M4 of round 1).
            ("%2Fui%2F..%2Fx", "/ui/watchlist"),
            ("%2Fui%2Flibrary", "/ui/library"),
        ] {
            let resp =
                f.ui.handle(post(
                    "/ui/signin",
                    &format!("name=Sam&password=password1&next={next}"),
                ))
                .await;
            assert_eq!(location(&resp), to, "next={next}");
        }
        // The same rule holds for a signed-in visit to the sign-in page.
        let token = sign_in_sam(&f.ui).await;
        let resp =
            f.ui.handle(with_session(
                get("/ui/signin?next=%2F%2Fevil.example"),
                &token,
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let resp =
            f.ui.handle(with_session(get("/ui/signin?next=%2Fui%2Flibrary"), &token))
                .await;
        assert_eq!(location(&resp), "/ui/library");
    }

    #[tokio::test]
    async fn the_sign_in_form_carries_a_safe_next_and_drops_another() {
        let f = fixture(None).await;
        let body = body_text(f.ui.handle(get("/ui/signin?next=%2Fui%2Fwatchlist")).await).await;
        assert!(
            body.contains("name=\"next\" value=\"/ui/watchlist\""),
            "{body}"
        );
        // Sign in is the page's one filled button (finding 13).
        assert_eq!(filled_buttons(&body), ["Sign in"], "{body}");
        let body = body_text(
            f.ui.handle(get("/ui/signin?next=https%3A%2F%2Fevil.example"))
                .await,
        )
        .await;
        assert!(!body.contains("evil.example"));
        assert!(!body.contains("name=\"next\""));
        super::html::wording::assert_wording(&body);
        // A page that is not there says so in the pages' words.
        let token = sign_in_sam(&f.ui).await;
        let body = body_text(f.ui.handle(with_session(get("/ui/nowhere"), &token)).await).await;
        assert!(body.contains("There is no page at this address."), "{body}");
        super::html::wording::assert_wording(&body);
    }

    /// A page that is not there, drawn for someone with no session, leads to `/ui`, which sends each
    /// person where they belong, and not to a watchlist they may not have (finding P-M4 of round
    /// 1): the webhook's address read with a GET, and an unknown setup form while setup runs.
    #[tokio::test]
    async fn a_page_that_is_not_there_leads_someone_signed_out_to_the_start_page() {
        let f = fixture(None).await;
        let before = before_setup(None).await;
        for (ui, req) in [
            (&f.ui, get("/ui/api/jellyfin/webhook/anything")),
            (&before.ui, post("/ui/setup/nowhere", "")),
        ] {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = ui.handle(req).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{what}");
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"<p>There is no page at this address. <a href="/ui">Go to the start page.</a></p>"#
                ),
                "{what}: {body}"
            );
            assert!(!body.contains("/ui/watchlist"), "{what}: {body}");
            super::html::wording::assert_wording(&body);
        }
    }

    // Review Focus 5
    #[tokio::test(start_paused = true)]
    async fn an_unreachable_jellyfin_is_reported_as_such_and_a_local_password_still_works() {
        // Jo has only a Jellyfin link; Sam (admin) has a local password and a link. The Jellyfin
        // client points at 127.0.0.1:9.
        let f = fixture(Some("http://127.0.0.1:9")).await;
        add_user(
            &f.store,
            NewUser {
                name: "Jo".into(),
                role: Role::User,
                password: None,
                jellyfin: Some(("jf-jo".into(), "jo".into())),
            },
            1,
        )
        .await
        .unwrap();
        let ui = &f.ui;
        let resp = ui
            .handle(post("/ui/signin", "name=Jo&password=whatever1"))
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(set_cookie(&resp).is_none());
        let jo = body_text(resp).await;
        assert!(
            jo.contains("Jellyfin could not be reached, so your password could not be checked.")
        );
        assert!(!jo.contains("Wrong name or password."));
        assert_eq!(
            ui.handle(post("/ui/signin", "name=Sam&password=password1"))
                .await
                .status(),
            StatusCode::SEE_OTHER
        );
    }

    // Review Focus 4
    #[tokio::test]
    async fn an_oversized_form_answers_413_and_a_malformed_one_400() {
        let f = fixture(None).await;
        let ui = &f.ui;
        let big = format!("name={}&password=x", "a".repeat(MAX_FORM_BYTES));
        let resp = ui.handle(post("/ui/signin", &big)).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        // Each says what went wrong, and leads back to sign-in, since nobody is signed in.
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"The form sent was larger than this page accepts. <a href="/ui/signin">Back to sign-in.</a>"#
            ),
            "{body}"
        );
        super::html::wording::assert_wording(&body);
        let resp = ui
            .handle(post_bytes("/ui/signin", &[0xff, 0xfe, b'=', 0xff]))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"The form sent could not be read. <a href="/ui/signin">Back to sign-in.</a>"#
            ),
            "{body}"
        );
    }

    #[test]
    fn a_form_title_needs_a_known_type_and_a_numeric_id() {
        assert_eq!(
            form("media_type=m&tmdb_id=27205").title(),
            Some((MediaType::Movie, 27205))
        );
        assert_eq!(
            form("media_type=s&tmdb_id=1399").title(),
            Some((MediaType::Show, 1399))
        );
        assert_eq!(form("media_type=s&tmdb_id=abc").title(), None);
        assert_eq!(form("media_type=x&tmdb_id=1").title(), None);
        assert_eq!(form("tmdb_id=1").title(), None);
        assert_eq!(form("media_type=m").title(), None);
    }

    /// The About page carries what TMDB's terms ask for: its logo, linked to its site, and the
    /// notice in the terms' wording. A signed-in user reaches it; nobody else does.
    #[tokio::test]
    async fn the_about_page_credits_tmdb_and_needs_a_session() {
        let f = fixture(None).await;
        let resp = f.ui.handle(get("/ui/about")).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fabout");

        let token = sign_in_sam(&f.ui).await;
        let resp = f.ui.handle(with_session(get("/ui/about"), &token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        for part in [
            "<h1>About</h1>",
            r#"<a href="https://www.themoviedb.org" target="_blank" rel="noopener noreferrer"><img class="tmdb-logo" src="/ui/static/tmdb.svg" alt="TMDB""#,
            "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.",
            "THIRD-PARTY-NOTICES",
            concat!("Version ", env!("CARGO_PKG_VERSION")),
        ] {
            assert!(body.contains(part), "{part} in {body}");
        }
        // The page gives the full name once and says DMM after it, calls TorBox or Real-Debrid
        // the debrid service, and names what DMM works with where it credits it.
        for part in [
            "DebridMovieMapper (DMM) serves the films and shows kept at the debrid service as a \
             library for a media server, and keeps that library by its users' watchlists.",
            "DMM works with Real-Debrid or TorBox as the debrid service, finds releases through a \
             Torrentio addon, and can read watch state from Jellyfin. Trailers open on YouTube.",
            "DMM is open source, under the MIT licence.",
        ] {
            assert!(body.contains(part), "{part} in {body}");
        }
        let read = super::html::wording::readable(&body);
        assert_eq!(read.matches("DebridMovieMapper").count(), 1, "{read}");
        assert!(!read.to_lowercase().contains("account"), "{read}");
        super::html::wording::assert_wording_naming(&body, super::html::wording::ABOUT_NAMES);
    }

    /// The logo is drawn with attributes only: a style rule or a script in it would be refused by
    /// the policy the file is served under, and the logo would lose its colours.
    #[test]
    fn the_tmdb_logo_holds_no_style_rule_and_no_script() {
        let logo = include_str!("static/tmdb.svg");
        assert!(logo.starts_with("<svg "), "{logo}");
        for refused in ["<style", "style=", "<script", "href="] {
            assert!(!logo.contains(refused), "{refused}");
        }
        assert!(logo.contains(r##"fill="url(#linear-gradient)""##));
    }

    /// Asked for by its path alone, each static file is served without a session. The stylesheet
    /// and the script are checked again each time, since the pages link them by a fingerprint;
    /// the logo may be kept for an hour.
    #[tokio::test]
    async fn the_static_files_are_served_without_a_session() {
        let f = fixture(None).await;
        for (path, kind, text, cache) in [
            (
                "/ui/static/app.css",
                "text/css; charset=utf-8",
                include_str!("static/app.css"),
                "no-cache",
            ),
            (
                "/ui/static/app.js",
                "text/javascript; charset=utf-8",
                include_str!("static/app.js"),
                "no-cache",
            ),
            (
                "/ui/static/tmdb.svg",
                "image/svg+xml",
                include_str!("static/tmdb.svg"),
                "public, max-age=3600",
            ),
        ] {
            let resp = f.ui.handle(get(path)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(resp.headers()["content-type"], kind);
            assert_eq!(resp.headers()["cache-control"], cache, "{path}");
            assert_eq!(body_text(resp).await, text);
        }
    }

    /// The stylesheet's and the script's addresses as `page` links them, each with the `v` it
    /// carries: `(address, v)`, in that order.
    fn linked_files(page: &str) -> [(String, String); 2] {
        [("href", "/ui/static/app.css"), ("src", "/ui/static/app.js")].map(|(attribute, path)| {
            let start = format!(r#"{attribute}="{path}?v="#);
            let at = page
                .find(&start)
                .unwrap_or_else(|| panic!("no {start} in {page}"));
            let rest = &page[at + start.len()..];
            let v = &rest[..rest.find('"').unwrap()];
            (format!("{path}?v={v}"), v.to_string())
        })
    }

    /// A page links the stylesheet and the script with the fingerprint of the content served at
    /// them as `v`, and that address answers with the content and may be kept for good.
    #[tokio::test]
    async fn a_page_links_the_stylesheet_and_the_script_by_a_fingerprint_of_what_is_served() {
        let f = fixture(None).await;
        let page = body_text(f.ui.handle(get("/ui/signin")).await).await;
        let [css, js] = linked_files(&page);
        for ((address, v), text) in [(css, APP_CSS), (js, APP_JS)] {
            let resp = f.ui.handle(get(&address)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{address}");
            assert_eq!(
                resp.headers()["cache-control"],
                "public, max-age=31536000, immutable",
                "{address}"
            );
            let served = body_text(resp).await;
            assert_eq!(served, text, "{address}");
            assert_eq!(v, http::fingerprint(&served), "{address}");
        }
    }

    /// Every page links the files by their fingerprints, whoever it is for: the sign-in page, a
    /// signed-in page, an error page, a refused host's page and a setup page.
    #[tokio::test]
    async fn every_page_links_the_files_of_its_own_build() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        let before = before_setup(None).await;
        let pages = [
            ("sign-in", f.ui.handle(get("/ui/signin")).await),
            (
                "library",
                f.ui.handle(with_session(get("/ui/library"), &token)).await,
            ),
            (
                "404",
                f.ui.handle(with_session(get("/ui/nope"), &token)).await,
            ),
            (
                "421",
                f.ui.handle(with_header(get("/ui/signin"), "host", "evil.example"))
                    .await,
            ),
            ("setup", before.ui.handle(get("/ui/setup")).await),
        ];
        for (what, resp) in pages {
            let page = body_text(resp).await;
            let [(_, css), (_, js)] = linked_files(&page);
            assert_eq!(css, http::fingerprint(APP_CSS), "{what}");
            assert_eq!(js, http::fingerprint(APP_JS), "{what}");
            for bare in [r#""/ui/static/app.css""#, r#""/ui/static/app.js""#] {
                assert!(!page.contains(bare), "{what}: {bare} in {page}");
            }
        }
    }

    /// An address with no `v`, or with one that is not the fingerprint of what is served now
    /// (an older page's, a mangled one, or a second `v` after an older one), answers with the
    /// current content and `no-cache`, so it never pins an old file. The current `v` is kept for
    /// good wherever it stands in the query.
    #[tokio::test]
    async fn an_address_with_no_fingerprint_or_another_gets_the_current_file_checked_each_time() {
        let f = fixture(None).await;
        for (path, kind, text) in [
            ("/ui/static/app.css", "text/css; charset=utf-8", APP_CSS),
            (
                "/ui/static/app.js",
                "text/javascript; charset=utf-8",
                APP_JS,
            ),
        ] {
            let current = http::fingerprint(text);
            let older = http::fingerprint("what an older build served");
            for (address, cache) in [
                (path.to_string(), "no-cache"),
                (format!("{path}?v={older}"), "no-cache"),
                (format!("{path}?v="), "no-cache"),
                (format!("{path}?v={current}0"), "no-cache"),
                (format!("{path}?w={current}"), "no-cache"),
                (format!("{path}?v={older}&v={current}"), "no-cache"),
                (
                    format!("{path}?v={current}"),
                    "public, max-age=31536000, immutable",
                ),
                (
                    format!("{path}?x=1&v={current}"),
                    "public, max-age=31536000, immutable",
                ),
            ] {
                let resp = f.ui.handle(get(&address)).await;
                assert_eq!(resp.status(), StatusCode::OK, "{address}");
                assert_eq!(resp.headers()["content-type"], kind, "{address}");
                assert_eq!(resp.headers()["cache-control"], cache, "{address}");
                assert_eq!(body_text(resp).await, text, "{address}");
            }
        }
    }

    /// The addresses a page links need no session, before setup or after it, and a host that is
    /// not allowed is still refused on them.
    #[tokio::test]
    async fn the_linked_files_need_no_session_and_still_pass_the_host_check() {
        let f = fixture(None).await;
        let page = body_text(f.ui.handle(get("/ui/signin")).await).await;
        let before = before_setup(None).await;
        for (address, _) in linked_files(&page) {
            for ui in [&f.ui, &before.ui] {
                let resp = ui.handle(get(&address)).await;
                assert_eq!(resp.status(), StatusCode::OK, "{address}");
                let rebound = with_header(get(&address), "host", "rebind.attacker.example");
                let resp = ui.handle(rebound).await;
                assert_eq!(resp.status(), StatusCode::MISDIRECTED_REQUEST, "{address}");
            }
        }
    }

    #[tokio::test]
    async fn a_signed_in_user_is_sent_from_ui_to_their_watchlist_and_gets_404_elsewhere() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        for path in ["/ui", "/ui/"] {
            let resp = f.ui.handle(with_session(get(path), &token)).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
            assert_eq!(location(&resp), "/ui/watchlist", "{path}");
        }
        let resp = f.ui.handle(with_session(get("/ui/nope"), &token)).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_text(resp).await;
        assert!(body.contains("Sam") && body.contains("action=\"/ui/signout\""));
        // The way on from a page that is not there is the user's own watchlist (finding 16).
        assert!(
            body.contains(
                r#"<p>There is no page at this address. <a href="/ui/watchlist">Go to your watchlist.</a></p>"#
            ),
            "{body}"
        );
        super::html::wording::assert_wording(&body);
    }

    #[tokio::test]
    async fn every_page_carries_the_csp_and_refuses_framing() {
        let f = fixture(None).await;
        let token = sign_in_sam(&f.ui).await;
        let big = format!("name={}", "a".repeat(MAX_FORM_BYTES));
        let requests = [
            get("/ui/signin"),
            get("/ui/library"),
            post("/ui/anything", ""),
            post("/ui/signin", "name=Sam&password=wrongpass1"),
            post("/ui/signin", &big),
            post_bytes("/ui/signin", &[0xff]),
            with_header(get("/ui/signin"), "host", "evil.example"),
            with_header(post("/ui/signin", ""), "origin", "https://evil.example"),
            with_session(get("/ui"), &token),
            with_session(get("/ui/nope"), &token),
            with_session(get("/ui/title/m/1"), &token),
            with_session(get("/ui/title/m/1/availability"), &token),
            get("/ui/title/m/1/availability"),
            get("/ui/static/app.css"),
            get("/ui/static/app.js"),
            get(&format!(
                "/ui/static/app.css?v={}",
                http::fingerprint(APP_CSS)
            )),
            get(&format!(
                "/ui/static/app.js?v={}",
                http::fingerprint(APP_JS)
            )),
        ];
        for req in requests {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = f.ui.handle(req).await;
            let h = resp.headers();
            assert_eq!(
                h["content-security-policy"],
                "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; \
                 img-src 'self'; form-action 'self'; frame-ancestors 'none'",
                "{what}"
            );
            // Notes, "Tests the brief does not list": app.js fetches a title's availability.
            assert!(
                h["content-security-policy"]
                    .to_str()
                    .unwrap()
                    .contains("connect-src 'self'"),
                "{what}"
            );
            assert_eq!(h["x-frame-options"], "DENY", "{what}");
            assert_eq!(h["x-content-type-options"], "nosniff", "{what}");
            assert_eq!(h["referrer-policy"], "same-origin", "{what}");
            let cache = if what.contains("/ui/static/") && what.contains("?v=") {
                "public, max-age=31536000, immutable"
            } else if what.contains("/ui/static/") {
                "no-cache"
            } else {
                "no-store"
            };
            assert_eq!(h["cache-control"], cache, "{what}");
        }
    }

    fn user(name: &str, role: Role) -> UserRecord {
        UserRecord {
            id: "0123456789abcdef".into(),
            name: name.into(),
            role,
            password_hash: None,
            jellyfin_user_id: None,
            jellyfin_username: None,
            created_at: 0,
            tracking_since: None,
            credentials_version: 0,
        }
    }

    #[test]
    fn the_layout_escapes_the_user_name_and_links_to_the_about_page() {
        let page = layout(
            "Library",
            Some(&user("<b>Sam</b>", Role::Admin)),
            Nav::Library,
            maud::html! { p { "body" } },
        )
        .into_string();
        assert!(page.contains("&lt;b&gt;Sam&lt;/b&gt;"), "{page}");
        assert!(!page.contains("<b>Sam</b>"));
        // The credits are on the About page, and every page's footer leads there.
        assert!(
            page.contains(
                r#"<footer><p><span class="dmm">DMM</span> <a href="/ui/about">About</a></p></footer>"#
            ),
            "{page}"
        );
        assert!(!page.contains("endorsed"), "{page}");
        for link in [
            "href=\"/ui/library\"",
            "href=\"/ui/watchlist\"",
            "href=\"/ui/search\"",
            "href=\"/ui/users\"",
        ] {
            assert!(page.contains(link), "{link}");
        }
        // The user's own list comes first in the navigation, and the library second (finding 16).
        let nav = page
            .split(r#"<nav aria-label="Main">"#)
            .nth(1)
            .and_then(|rest| rest.split("</nav>").next())
            .unwrap_or_else(|| panic!("no navigation in {page}"));
        let labels: Vec<&str> = nav
            .split("</a>")
            .filter_map(|link| link.rsplit('>').next())
            .filter(|label| !label.is_empty())
            .collect();
        assert_eq!(
            labels,
            [
                "My watchlist",
                "Library",
                "Search",
                "Users",
                "Finished titles",
                "Settings"
            ],
            "{nav}"
        );
        assert!(page.contains("action=\"/ui/signout\""));
        let css = format!(
            "href=\"/ui/static/app.css?v={}\"",
            http::fingerprint(APP_CSS)
        );
        let js = format!("src=\"/ui/static/app.js?v={}\"", http::fingerprint(APP_JS));
        assert!(page.contains(&css), "{css} in {page}");
        assert!(page.contains(&js), "{js} in {page}");

        // Users is for admins only, and a page without a user has no navigation, and no footer
        // link either, since the About page needs a session (finding 8).
        let page = layout(
            "Library",
            Some(&user("Jo", Role::User)),
            Nav::Library,
            maud::html! {},
        )
        .into_string();
        assert!(!page.contains("href=\"/ui/users\""));
        assert!(page.contains(
            r#"<footer><p><span class="dmm">DMM</span> <a href="/ui/about">About</a></p></footer>"#
        ));
        let page = layout("Sign in", None, Nav::None, maud::html! {}).into_string();
        assert!(!page.contains("href=\"/ui/library\""));
        assert!(!page.contains("/ui/signout"));
        assert!(!page.contains("/ui/about"), "{page}");
        assert!(!page.contains("<footer"), "{page}");
    }

    /// The part of `page` between the first `open` and the `close` after it.
    fn between<'a>(page: &'a str, open: &str, close: &str) -> &'a str {
        page.split_once(open)
            .and_then(|(_, rest)| rest.split_once(close))
            .map(|(inside, _)| inside)
            .unwrap_or_else(|| panic!("no {open} … {close} in {page}"))
    }

    /// Findings 36 and 43 of the follow-up: every page's title ends with " · DMM". The bar starts
    /// with DMM in plain text, then holds My watchlist, Library and Search, then "Menu", an empty
    /// `details` whose `summary` opens the group that follows it: an admin's Users, Finished titles
    /// and Settings, then the person's name and Sign out. One markup serves every width, so no
    /// link is drawn twice, and the current page is marked inside the group too. The footer names
    /// DMM before About, and a page drawn without the bar names DMM above its heading. DMM is never
    /// a link.
    #[test]
    fn the_frame_names_dmm_and_puts_the_rest_of_the_bar_behind_menu() {
        let page = layout(
            "Users",
            Some(&user("Alex", Role::Admin)),
            Nav::Users,
            maud::html! { h1 { "Users" } },
        )
        .into_string();
        assert!(page.contains("<title>Users · DMM</title>"), "{page}");
        assert!(
            page.contains(r#"<header class="bar"><p class="dmm">DMM</p><nav aria-label="Main">"#),
            "{page}"
        );
        let nav = between(&page, r#"<nav aria-label="Main">"#, "</nav>");
        let (row, group) = nav
            .split_once(r#"<details class="menu"><summary>Menu</summary></details>"#)
            .unwrap_or_else(|| panic!("no empty details with Menu in {nav}"));
        assert_eq!(
            row,
            concat!(
                r#"<a href="/ui/watchlist">My watchlist</a>"#,
                r#"<a href="/ui/library">Library</a>"#,
                r#"<a href="/ui/search">Search</a>"#
            )
        );
        assert_eq!(
            group,
            concat!(
                r#"<div class="rest">"#,
                r#"<a class="current" href="/ui/users" aria-current="page">Users</a>"#,
                r#"<a href="/ui/finished">Finished titles</a>"#,
                r#"<a href="/ui/settings">Settings</a>"#,
                r#"<div class="who"><span>Alex</span>"#,
                r#"<form method="post" action="/ui/signout"><button type="submit">Sign out</button></form>"#,
                "</div></div>"
            )
        );
        for href in [
            "/ui/watchlist",
            "/ui/library",
            "/ui/search",
            "/ui/users",
            "/ui/finished",
            "/ui/settings",
            "/ui/about",
        ] {
            assert_eq!(
                page.matches(&format!(r#"href="{href}""#)).count(),
                1,
                "{href}"
            );
        }
        assert!(
            page.contains(
                r#"<footer><p><span class="dmm">DMM</span> <a href="/ui/about">About</a></p></footer>"#
            ),
            "{page}"
        );
        assert!(!regex::Regex::new(r"<a\b[^>]*>[^<]*DMM")
            .unwrap()
            .is_match(&page));

        // A member's group holds their name and Sign out alone.
        let page = layout(
            "My watchlist",
            Some(&user("Jo", Role::User)),
            Nav::Watchlist,
            maud::html! {},
        )
        .into_string();
        assert!(page.contains("<title>My watchlist · DMM</title>"), "{page}");
        let nav = between(&page, r#"<nav aria-label="Main">"#, "</nav>");
        assert!(
            nav.starts_with(r#"<a class="current" href="/ui/watchlist" aria-current="page">"#),
            "{nav}"
        );
        assert!(
            nav.ends_with(concat!(
                r#"<details class="menu"><summary>Menu</summary></details>"#,
                r#"<div class="rest"><div class="who"><span>Jo</span>"#,
                r#"<form method="post" action="/ui/signout"><button type="submit">Sign out</button></form>"#,
                "</div></div>"
            )),
            "{nav}"
        );

        // A page drawn for nobody has no bar, and names DMM above its heading.
        let page =
            layout("Sign in", None, Nav::None, maud::html! { h1 { "Sign in" } }).into_string();
        assert!(page.contains("<title>Sign in · DMM</title>"), "{page}");
        assert!(
            page.contains(r#"<body><header class="plain"><p class="dmm">DMM</p></header><main><h1>Sign in</h1>"#),
            "{page}"
        );
        assert!(!page.contains("<nav"), "{page}");
        assert!(!page.contains("<details"), "{page}");
    }

    /// Finding 6: signing in can wait on Jellyfin, so its form carries the words its button shows
    /// while it waits; signing out waits on nothing and carries none.
    #[tokio::test]
    async fn signing_in_says_what_it_waits_for_and_signing_out_says_nothing() {
        let f = fixture(None).await;
        let body = body_text(f.ui.handle(get("/ui/signin")).await).await;
        assert_eq!(
            busy_words(&body),
            [("/ui/signin".to_string(), Some("Signing in…".to_string()))]
        );
        let token = sign_in_sam(&f.ui).await;
        let resp = f.ui.handle(with_session(get("/ui/about"), &token)).await;
        let body = body_text(resp).await;
        assert_eq!(busy_words(&body), [("/ui/signout".to_string(), None)]);
    }

    /// Finding 8: the footer links to the About page only on a page drawn for a signed-in user,
    /// which only a finished setup serves, and the link leads there. A page drawn for nobody, the
    /// sign-in page, a setup screen or an error page with no session, has no footer link.
    #[tokio::test]
    async fn the_footer_links_to_about_only_for_a_signed_in_user() {
        let footer = |body: &str| body.contains(r#"<a href="/ui/about">About</a>"#);
        let setup = before_setup(None).await;
        let resp = setup.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("First-start setup"), "{body}");
        assert!(!footer(&body), "a setup screen: {body}");
        let resp = setup.ui.handle(post("/ui/setup/no-such-form", "")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_text(resp).await;
        assert!(body.contains("<h1>Not found</h1>"), "{body}");
        assert!(!footer(&body), "an unknown setup form: {body}");

        let f = fixture(Some("http://127.0.0.1:9")).await;
        for (what, req) in [
            ("the sign-in page", get("/ui/signin")),
            (
                "the webhook's address read with a GET",
                get("/ui/api/jellyfin/webhook/x"),
            ),
        ] {
            let resp = f.ui.handle(req).await;
            let body = body_text(resp).await;
            assert!(body.contains("<h1>"), "{what}: {body}");
            assert!(!footer(&body), "{what}: {body}");
        }
        let token = sign_in_sam(&f.ui).await;
        for path in ["/ui/library", "/ui/about", "/ui/no-such-page"] {
            let resp = f.ui.handle(with_session(get(path), &token)).await;
            let body = body_text(resp).await;
            assert!(footer(&body), "{path}: {body}");
        }
    }

    // ── first-start setup ─────────────────────────────────────────────────────

    use crate::setup::test_support::{admin, draft, own, tokens, ADMIN};

    #[tokio::test]
    async fn before_setup_every_page_leads_to_setup_and_static_files_still_load() {
        let f = before_setup(None).await;
        for req in [
            get("/ui"),
            get("/ui/"),
            get("/ui/library"),
            get("/ui/signin"),
            get("/ui/nope?x=1"),
            get("/ui/setupx"),
            post("/ui/signin", "name=Sam&password=password1"),
            post("/ui/signout", ""),
            post("/ui/watchlist/add", "media_type=m&tmdb_id=1"),
        ] {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = f.ui.handle(req).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{what}");
            assert_eq!(location(&resp), "/ui/setup", "{what}");
            assert!(set_cookie(&resp).is_none(), "{what}");
        }
        for path in ["/ui/static/app.css", "/ui/static/app.js"] {
            assert_eq!(
                f.ui.handle(get(path)).await.status(),
                StatusCode::OK,
                "{path}"
            );
        }
        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("action=\"/ui/setup/admin\""), "{body}");
        // The guards still run before any setup route.
        let resp =
            f.ui.handle(with_header(
                get("/ui/setup"),
                "host",
                "rebind.attacker.example",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::MISDIRECTED_REQUEST);
        let resp =
            f.ui.handle(with_header(
                post("/ui/setup/admin", "name=Eve&password=password1"),
                "origin",
                "https://evil.example",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
    }

    /// Once setup is finished, its pages lead to My watchlist, where a signed-in person starts
    /// (finding 16 of the follow-up).
    #[tokio::test]
    async fn after_setup_the_setup_pages_lead_to_the_watchlist() {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        for req in [
            get("/ui/setup"),
            get("/ui/setup/users"),
            post("/ui/setup/admin", "name=Eve&password=password1"),
            post(
                "/ui/setup/users/add",
                "name=Mallory&password=password1&role=admin",
            ),
            post("/ui/setup/confirm", ""),
        ] {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = f.ui.handle(req).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{what}");
            assert_eq!(location(&resp), "/ui/watchlist", "{what}");
        }
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
        assert!(f.store.all_users().await.is_empty());
    }

    #[tokio::test]
    async fn the_trakt_step_is_absent_when_no_trakt_lists_are_stored() {
        let f = before_setup(None).await;
        let resp =
            f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
                .await;
        assert_eq!(location(&resp), "/ui/setup");
        connections_accepted(&f.store).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(!body.contains("Trakt"), "{body}");
        f.ui.handle(post("/ui/setup/users/done", "")).await;
        assert_eq!(stored_draft(&f.store).await.step, SetupStep::Library);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("Existing library") && !body.contains("Trakt"),
            "{body}"
        );
        // The Trakt step's form is refused, and going back skips it.
        let before = stored_draft(&f.store).await;
        let resp = f.ui.handle(post("/ui/setup/trakt", "")).await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(stored_draft(&f.store).await, before);
        f.ui.handle(post("/ui/setup/back", "")).await;
        assert_eq!(stored_draft(&f.store).await.step, SetupStep::Users);

        // With a Trakt list stored, the step is there, after the users.
        f.store
            .put_trakt_tokens("sam-trakt".into(), tokens("sam"))
            .await
            .unwrap();
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Trakt lists"), "{body}");
        f.ui.handle(post("/ui/setup/users/done", "")).await;
        assert_eq!(stored_draft(&f.store).await.step, SetupStep::Trakt);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("action=\"/ui/setup/trakt\"") && body.contains("sam"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_draft_holds_a_hash_and_never_the_password() {
        let f = before_setup(None).await;
        f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
            .await;
        connections_accepted(&f.store).await;
        let stored = f.store.ui_setting(SETUP_DRAFT).await.unwrap();
        assert!(stored.contains("$argon2id$"), "{stored}");
        assert!(!stored.contains("password1"), "{stored}");
        // A refused form is shown again without the password, and nothing is stored.
        let resp =
            f.ui.handle(post("/ui/setup/users/add", "name=&password=secret-two"))
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(!body_text(resp).await.contains("secret-two"));
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await.unwrap(), stored);
        let resp =
            f.ui.handle(post(
                "/ui/setup/users/add",
                "name=Jo&password=secret-two&role=user",
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        let stored = f.store.ui_setting(SETUP_DRAFT).await.unwrap();
        assert!(!stored.contains("secret-two") && !stored.contains("password1"));
        let draft = stored_draft(&f.store).await;
        assert_eq!(draft.users.len(), 2);
        let hash = draft.users[1].password_hash.as_deref().unwrap();
        assert!(crate::auth::verify_password("secret-two", hash));
    }

    #[tokio::test]
    async fn setup_can_be_left_and_resumed_at_the_same_step() {
        let f = before_setup(None).await;
        f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
            .await;
        connections_accepted(&f.store).await;
        // A new UiService over the same store, as after a restart.
        let again = UiService::new(f.app.clone());
        let body = body_text(again.handle(get("/ui/setup")).await).await;
        assert!(body.contains("action=\"/ui/setup/users/add\""), "{body}");
        assert!(
            body.contains("<li class=\"current\" aria-current=\"step\">3 Users</li>"),
            "{body}"
        );
        assert!(body.contains("Sam"));
    }

    #[tokio::test]
    async fn the_confirm_page_says_how_many_leave_and_how_many_are_fetched() {
        let f = before_setup(None).await;
        for id in [1, 2, 3] {
            own(&f.store, MediaType::Movie, id).await;
        }
        // Sam's Trakt list has movie 27205 and show 1399 (10 episodes), neither in the library.
        f.store
            .put_trakt_tokens("sam-trakt".into(), tokens("sam"))
            .await
            .unwrap();
        for (media_type, id) in [(MediaType::Movie, 27205), (MediaType::Show, 1399)] {
            f.store
                .put_wanted(crate::store::WantedRecord {
                    user: "sam-trakt".into(),
                    tmdb_id: id,
                    media_type: media_type.clone(),
                    sources: crate::store::WantedSources {
                        watchlist: true,
                        in_progress: false,
                    },
                    watched_state: match media_type {
                        MediaType::Movie => crate::store::WatchedState::Movie { watched: false },
                        MediaType::Show => crate::store::WatchedState::Show {
                            watched_episodes: vec![],
                            trakt_behind: true,
                        },
                    },
                    show_status: None,
                    imdb_id: None,
                })
                .await
                .unwrap();
        }
        f.store
            .put_title(
                MediaType::Show,
                1399,
                crate::titles::TitleRecord {
                    title: "Show".into(),
                    year: None,
                    status: None,
                    overview: String::new(),
                    poster_path: None,
                    imdb_id: None,
                    episode_count: Some(10),
                    fetched_at: 1,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut d = draft(vec![admin()]);
        d.trakt_map.insert("sam-trakt".into(), Some(ADMIN.into()));
        for id in [2, 3] {
            d.rows.insert(
                crate::store::title_key(&MediaType::Movie, id),
                RowChoice {
                    lists: vec![],
                    keep_forever: false,
                },
            );
        }
        put_draft(&f.store, &d).await;
        let before = crate::now_unix_secs();
        let resp = f.ui.handle(get("/ui/setup")).await;
        let after = crate::now_unix_secs();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("1 title goes on a list."), "{body}");
        let leaves = |at: u64| {
            format!(
                "2 titles go on no list and leave the library on {}.",
                pages::setup::date_text(at + 604_800)
            )
        };
        assert!(
            body.contains(&leaves(before)) || body.contains(&leaves(after)),
            "{body}"
        );
        assert!(
            body.contains("DMM will start fetching 1 film and 10 episodes of 1 show."),
            "{body}"
        );
        assert!(body.contains("action=\"/ui/setup/confirm\""));
        super::html::wording::assert_wording(&body);
    }

    // Notes ruling 5
    #[tokio::test]
    async fn a_failed_jellyfin_read_stops_the_library_step_and_the_confirmation() {
        let jellyfin = fake_jellyfin(true).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![sam]);
        put_draft(&f.store, &d).await;
        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains("Jellyfin could not be read"), "{body}");
        assert!(body.contains("href=\"/ui/setup\">Try again</a>"), "{body}");
        assert!(!body.contains("action=\"/ui/setup/confirm\""), "{body}");
        let resp = f.ui.handle(post("/ui/setup/confirm", "")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_text(resp).await.contains("Jellyfin could not be read"));
        assert_eq!(f.store.setup_finished_at().await, None);
        assert!(f.store.all_users().await.is_empty());
        assert!(f.store.all_list_entries().await.is_empty());
        assert_eq!(stored_draft(&f.store).await, d);
        // The library step says the same, and its form stores nothing.
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_text(resp).await.contains("Jellyfin could not be read"));
        let resp =
            f.ui.handle(post("/ui/setup/library", "row=m.1&action=next"))
                .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(stored_draft(&f.store).await, d);
    }

    // Notes ruling 14
    #[tokio::test]
    async fn confirming_nudges_the_jobs_drops_the_reading_and_leads_to_sign_in() {
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        put_draft(&f.store, &draft(vec![admin()])).await;
        // The confirm page takes the reading the confirmation uses.
        assert_eq!(f.ui.handle(get("/ui/setup")).await.status(), StatusCode::OK);
        assert!(f.ui.setup_watch.lock().await.is_some());
        let mut nudged = f.app.reconcile_nudge.subscribe();
        let resp = f.ui.handle(post("/ui/setup/confirm", "")).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        // "Finish setup" leads to My watchlist, by way of the sign-in page (finding 16 of the
        // follow-up).
        assert_eq!(location(&resp), "/ui/watchlist");
        assert!(set_cookie(&resp).is_none(), "setup creates no session");
        tokio::time::timeout(std::time::Duration::from_secs(5), nudged.changed())
            .await
            .expect("the jobs are nudged")
            .unwrap();
        assert!(f.ui.setup_watch.lock().await.is_none());
        assert!(f.store.setup_finished_at().await.is_some());
        assert_eq!(f.store.all_users().await.len(), 1);
        assert_eq!(f.store.all_list_entries().await.len(), 1);
        let resp = f.ui.handle(get("/ui/watchlist")).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fwatchlist");
        let resp =
            f.ui.handle(post("/ui/signin", "name=Sam&password=password1"))
                .await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "the test draft's hash is no real password"
        );
    }

    /// Finding 16 of the follow-up: the admin who finishes setup signs in and lands on My
    /// watchlist. With nothing on their list, it names what to do next and links to it.
    #[tokio::test]
    async fn after_setup_the_admin_lands_on_a_watchlist_that_says_what_to_do_next() {
        let f = before_setup(None).await;
        let admin = crate::setup::DraftUser {
            password_hash: Some(crate::auth::hash_password("password1").unwrap()),
            ..admin()
        };
        put_draft(&f.store, &draft(vec![admin])).await;
        assert_eq!(f.ui.handle(get("/ui/setup")).await.status(), StatusCode::OK);
        let resp = f.ui.handle(post("/ui/setup/confirm", "")).await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let resp = f.ui.handle(get("/ui/watchlist")).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fwatchlist");
        let resp =
            f.ui.handle(post(
                "/ui/signin",
                "name=Sam&password=password1&next=%2Fui%2Fwatchlist",
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let cookie = set_cookie(&resp).expect("a session cookie");
        let token = cookie["dmm_session=".len()..]
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let resp =
            f.ui.handle(with_session(get("/ui/watchlist"), &token))
                .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("<h1>My watchlist</h1>"), "{body}");
        assert!(
            body.contains(
                r#"<p class="dim">Nothing is on your list yet. <a href="/ui/search">Search</a> for a film or show to add it.</p>"#
            ),
            "{body}"
        );
        super::html::wording::assert_wording(&body);
    }

    // ── the Jellyfin webhook ──────────────────────────────────────────────────

    use crate::test_loopback::{serve_fn, Loopback, Reply};

    /// The secret the fixture stores.
    const SECRET: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
    /// Sam's Jellyfin account, and the item of movie 1 on it.
    const JF_SAM: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
    const ITEM: &str = "17171717171717171717171717171717";

    struct Hook {
        ui: UiService,
        store: Store,
        app: crate::app_state::AppState,
        jellyfin: Loopback,
    }

    /// A UI after setup with the webhook secret `SECRET` stored, over a library holding movie 1,
    /// with one user, Sam, linked to the Jellyfin account `JF_SAM` and tracked since 100. On the
    /// fake Jellyfin, Sam is ten minutes into movie 1 (item `ITEM`), last played at 500. With
    /// `fail`, every Jellyfin request answers 404.
    async fn hook(fail: bool) -> Hook {
        let jellyfin = serve_fn(move |req| {
            // Jellyfin reads an id with or without the dashes of a GUID.
            let target = req.split(' ').nth(1).unwrap_or_default().replace('-', "");
            if fail {
                return Reply::json(404, "{}");
            }
            // A lookup of the item, or the account's whole listing.
            let items = if target.contains(&format!("userId={JF_SAM}"))
                && (target.contains(&format!("ids={ITEM}")) || !target.contains("ids="))
            {
                serde_json::json!([{
                    "Id": ITEM, "Type": "Movie", "ProviderIds": {"Tmdb": "1"},
                    "UserData": {"Played": false, "PlaybackPositionTicks": 6_000_000_000u64,
                                 "LastPlayedDate": "1970-01-01T00:08:20Z"}
                }])
            } else {
                serde_json::json!([])
            };
            let total = items.as_array().map_or(0, Vec::len);
            Reply::json(
                200,
                serde_json::json!({"Items": items, "TotalRecordCount": total}).to_string(),
            )
        })
        .await;
        let f = before_setup(Some(&jellyfin.base)).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        f.store
            .set_ui_setting(WEBHOOK_SECRET, SECRET.into())
            .await
            .unwrap();
        own(&f.store, MediaType::Movie, 1).await;
        f.store
            .put_user(UserRecord {
                id: "0123456789abcdef".into(),
                name: "Sam".into(),
                role: Role::Admin,
                password_hash: None,
                jellyfin_user_id: Some(JF_SAM.into()),
                jellyfin_username: Some("sam".into()),
                created_at: 1,
                tracking_since: Some(100),
                credentials_version: 0,
            })
            .await
            .unwrap();
        Hook {
            ui: f.ui,
            store: f.store,
            app: f.app,
            jellyfin,
        }
    }

    /// A POST as the Webhook plugin sends it: to the service's name on the Docker network, with
    /// no Origin, no Referer and no cookie.
    fn hook_post(secret: &str, body: &str) -> Req {
        Request::builder()
            .method(Method::POST)
            .uri(format!("/ui/api/jellyfin/webhook/{secret}"))
            .header("host", "debridmoviemapper:8080")
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(bytes::Bytes::copy_from_slice(
                body.as_bytes(),
            )))
            .unwrap()
    }

    /// `req` sent to its path with `/ui/api/jellyfin/webhook/` written in other cases.
    fn recased(mut req: Req) -> Req {
        let path = req
            .uri()
            .path()
            .replace("/api/jellyfin/webhook/", "/API/Jellyfin/WebHook/");
        *req.uri_mut() = path.parse().unwrap();
        req
    }

    /// An event as the plugin's generic destination sends it, with the fields this service
    /// ignores.
    fn event(user_id: &str, item_id: &str) -> String {
        serde_json::json!({
            "NotificationType": "PlaybackStop", "ServerName": "jellyfin",
            "UserId": user_id, "ItemId": item_id, "Name": "Movie 1", "ItemType": "Movie"
        })
        .to_string()
    }

    #[tokio::test]
    async fn the_webhook_accepts_an_event_without_a_session_and_answers_204() {
        use crate::watchlist::EntryOrigin;
        let h = hook(false).await;
        let before = crate::now_unix_secs();
        let resp = h.ui.handle(hook_post(SECRET, &event(JF_SAM, ITEM))).await;
        let after = crate::now_unix_secs();

        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(resp.headers().get("set-cookie").is_none());
        assert_eq!(body_text(resp).await, "");
        let at = h.app.jellyfin_events.load(Ordering::SeqCst);
        assert!((before..=after).contains(&at), "{at}");
        let w = h
            .store
            .get_watch("0123456789abcdef".into(), MediaType::Movie, 1)
            .await
            .unwrap();
        assert_eq!(w.items[0].position_secs, 600);
        // The list rules ran: Sam started a library movie after tracking began.
        let entries: Vec<_> = h
            .store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.tmdb_id, e.origin))
            .collect();
        assert_eq!(entries, vec![(1, EntryOrigin::StartedWatching)]);
    }

    #[tokio::test]
    async fn the_webhook_refuses_a_wrong_secret_with_404_and_reads_nothing_from_jellyfin() {
        let h = hook(false).await;
        let mut flipped = SECRET.to_string();
        flipped.replace_range(63.., "1");
        let longer = format!("{SECRET}0");
        let with_slash = format!("{SECRET}/");
        let upper = SECRET.to_uppercase();
        for secret in [
            flipped.as_str(),
            &SECRET[..63],
            &SECRET[..1],
            "",
            &longer,
            &with_slash,
            &upper,
        ] {
            let resp = h.ui.handle(hook_post(secret, &event(JF_SAM, ITEM))).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{secret}");
        }
        // The right secret on any other method is not found either.
        for method in [Method::GET, Method::PUT, Method::DELETE] {
            let mut req = hook_post(SECRET, &event(JF_SAM, ITEM));
            *req.method_mut() = method.clone();
            let resp = h.ui.handle(req).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method}");
            assert!(resp.headers().get("location").is_none(), "{method}");
        }
        assert!(h.jellyfin.heads().is_empty(), "{:#?}", h.jellyfin.heads());
        assert_eq!(h.app.jellyfin_events.load(Ordering::SeqCst), 0);
        assert!(h.store.all_watch().await.is_empty());
    }

    // Task 22 notes, ruling 3
    #[tokio::test]
    async fn with_no_stored_secret_any_secret_answers_404() {
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        for secret in [SECRET, "", "x"] {
            let resp = f.ui.handle(hook_post(secret, &event(JF_SAM, ITEM))).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{secret:?}");
        }
        // An empty secret stored is no secret.
        f.store
            .set_ui_setting(WEBHOOK_SECRET, String::new())
            .await
            .unwrap();
        let resp = f.ui.handle(hook_post("", &event(JF_SAM, ITEM))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Before setup is finished, the route answers 404 too, and does not lead to setup.
        let f = before_setup(Some(&jellyfin.base)).await;
        f.store
            .set_ui_setting(WEBHOOK_SECRET, SECRET.into())
            .await
            .unwrap();
        let resp = f.ui.handle(hook_post(SECRET, &event(JF_SAM, ITEM))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(resp.headers().get("location").is_none());
        // Nor is it there without a Jellyfin client.
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        f.store
            .set_ui_setting(WEBHOOK_SECRET, SECRET.into())
            .await
            .unwrap();
        let resp = f.ui.handle(hook_post(SECRET, &event(JF_SAM, ITEM))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(jellyfin.heads().is_empty(), "{:#?}", jellyfin.heads());
    }

    #[tokio::test]
    async fn a_webhook_body_missing_a_field_answers_400_and_an_oversized_one_413() {
        let h = hook(false).await;
        let user_only = serde_json::json!({ "UserId": JF_SAM }).to_string();
        let item_only = serde_json::json!({ "ItemId": ITEM }).to_string();
        let numbers = serde_json::json!({ "UserId": 5, "ItemId": ITEM }).to_string();
        let form = format!("UserId={JF_SAM}&ItemId={ITEM}");
        for body in [
            "",
            "{}",
            "null",
            user_only.as_str(),
            &item_only,
            &numbers,
            &form,
            "{\"UserId\":",
        ] {
            let resp = h.ui.handle(hook_post(SECRET, body)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        let padded = serde_json::json!({
            "UserId": JF_SAM, "ItemId": ITEM, "Overview": "a".repeat(MAX_FORM_BYTES)
        })
        .to_string();
        let resp = h.ui.handle(hook_post(SECRET, &padded)).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let said = body_text(resp).await;
        assert!(
            said.contains("The event sent was larger than DMM accepts."),
            "{said}"
        );
        super::html::wording::assert_wording(&said);
        assert!(h.jellyfin.heads().is_empty(), "{:#?}", h.jellyfin.heads());
        assert_eq!(h.app.jellyfin_events.load(Ordering::SeqCst), 0);
    }

    // Task 22 notes, ruling 2
    #[tokio::test]
    async fn an_id_that_is_not_a_jellyfin_id_answers_400_and_makes_no_jellyfin_request() {
        let h = hook(false).await;
        let two = format!("{ITEM},{ITEM}");
        let longer = format!("{ITEM}0");
        for (user_id, item_id) in [
            ("jf-sam", ITEM),
            (JF_SAM, "../../Users"),
            (JF_SAM, two.as_str()),
            (JF_SAM, &longer),
            (JF_SAM, &ITEM[1..]),
            (JF_SAM, ""),
            ("", ITEM),
            (JF_SAM, "1717171717171717171717171717171g"),
        ] {
            let resp =
                h.ui.handle(hook_post(SECRET, &event(user_id, item_id)))
                    .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "{user_id} {item_id}"
            );
        }
        assert!(h.jellyfin.heads().is_empty(), "{:#?}", h.jellyfin.heads());
        assert!(h.store.all_watch().await.is_empty());
        // The ids as GUIDs, with dashes, are Jellyfin ids.
        let guid = |id: &str| {
            format!(
                "{}-{}-{}-{}-{}",
                &id[..8],
                &id[8..12],
                &id[12..16],
                &id[16..20],
                &id[20..]
            )
        };
        let resp =
            h.ui.handle(hook_post(SECRET, &event(&guid(JF_SAM), &guid(ITEM))))
                .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(h.store.all_watch().await.len(), 1);
    }

    // Task 22 notes, ruling 4
    #[tokio::test]
    async fn a_failed_event_answers_204_and_leaves_the_event_time_alone() {
        let h = hook(true).await;
        h.app.jellyfin_events.store(1234, Ordering::SeqCst);
        let resp = h.ui.handle(hook_post(SECRET, &event(JF_SAM, ITEM))).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(!h.jellyfin.heads().is_empty(), "Jellyfin was asked");
        assert_eq!(h.app.jellyfin_events.load(Ordering::SeqCst), 1234);
        assert!(h.store.all_watch().await.is_empty());

        // An event for an account no user is linked to answers 204 and does not count either.
        let h = hook(false).await;
        let other = "6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b";
        let resp = h.ui.handle(hook_post(SECRET, &event(other, ITEM))).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(h.app.jellyfin_events.load(Ordering::SeqCst), 0);
    }

    // Fix round 1, finding 3
    #[tokio::test]
    async fn an_event_saved_for_playback_progress_answers_204_and_reads_nothing() {
        let h = hook(false).await;
        let saved = |reason: serde_json::Value| {
            serde_json::json!({
                "NotificationType": "UserDataSaved", "SaveReason": reason,
                "UserId": JF_SAM, "ItemId": ITEM
            })
            .to_string()
        };
        let resp =
            h.ui.handle(hook_post(SECRET, &saved("PlaybackProgress".into())))
                .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(h.jellyfin.heads().is_empty(), "{:#?}", h.jellyfin.heads());
        assert_eq!(h.app.jellyfin_events.load(Ordering::SeqCst), 0);
        assert!(h.store.all_watch().await.is_empty());

        // Any other reason is applied, as is an event with none.
        for reason in [
            serde_json::json!("PlaybackFinished"),
            serde_json::json!("playbackprogress"),
            serde_json::json!(3),
            serde_json::Value::Null,
        ] {
            let asked = h.jellyfin.heads().len();
            h.app.jellyfin_events.store(0, Ordering::SeqCst);
            let resp = h.ui.handle(hook_post(SECRET, &saved(reason.clone()))).await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT, "{reason}");
            assert!(h.jellyfin.heads().len() > asked, "{reason}");
            assert_ne!(h.app.jellyfin_events.load(Ordering::SeqCst), 0, "{reason}");
        }
        assert_eq!(h.store.all_watch().await.len(), 1);
    }

    // Task 22 notes, ruling 1
    #[tokio::test]
    async fn the_secret_is_never_logged() {
        let h = hook(false).await;
        let failing = hook(true).await;
        let wrong = SECRET.replace('0', "9");
        let padded = serde_json::json!({
            "UserId": JF_SAM, "ItemId": ITEM, "Overview": "a".repeat(MAX_FORM_BYTES)
        })
        .to_string();
        let (statuses, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            let mut statuses = Vec::new();
            let requests = [
                hook_post(&wrong, &event(JF_SAM, ITEM)),
                hook_post(SECRET, &event(JF_SAM, ITEM)),
                with_header(
                    hook_post(SECRET, &event(JF_SAM, ITEM)),
                    "host",
                    "rebind.attacker.example",
                ),
                with_header(
                    hook_post(&wrong, &event(JF_SAM, ITEM)),
                    "host",
                    "rebind.attacker.example",
                ),
                with_header(
                    hook_post(SECRET, &event(JF_SAM, ITEM)),
                    "origin",
                    "https://evil.example",
                ),
                hook_post(SECRET, "{}"),
                hook_post(SECRET, &event("jf-sam", ITEM)),
                hook_post(SECRET, &padded),
                // A re-cased URL is not the webhook, and its path still holds the secret.
                with_header(
                    recased(hook_post(SECRET, &event(JF_SAM, ITEM))),
                    "host",
                    "rebind.attacker.example",
                ),
                with_header(
                    recased(hook_post(SECRET, &event(JF_SAM, ITEM))),
                    "origin",
                    "https://evil.example",
                ),
                recased(hook_post(SECRET, &event(JF_SAM, ITEM))),
            ];
            for req in requests {
                statuses.push(h.ui.handle(req).await.status().as_u16());
            }
            let resp = failing
                .ui
                .handle(hook_post(SECRET, &event(JF_SAM, ITEM)))
                .await;
            statuses.push(resp.status().as_u16());
            statuses
        })
        .await;
        assert_eq!(
            statuses,
            vec![404, 204, 421, 421, 403, 400, 400, 413, 421, 403, 401, 204]
        );
        // The guards and the failed event did log, so the capture saw them.
        assert_eq!(logs.matches("Rejecting").count(), 5, "{logs}");
        assert!(
            logs.contains("A Jellyfin webhook event could not be applied"),
            "{logs}"
        );
        for secret in [SECRET, wrong.as_str()] {
            assert!(!logs.contains(secret), "{logs}");
        }
        assert!(!logs.contains("/ui/api/jellyfin/webhook/0"), "{logs}");
        assert!(!logs.contains("/ui/api/jellyfin/webhook/9"), "{logs}");
    }

    #[test]
    fn secrets_match_only_when_every_byte_and_the_length_match() {
        assert!(secrets_match(SECRET, SECRET));
        assert!(!secrets_match(&SECRET[..63], SECRET));
        assert!(!secrets_match(SECRET, &SECRET[..63]));
        assert!(!secrets_match(&format!("{SECRET}0"), SECRET));
        assert!(!secrets_match("", SECRET));
        assert!(!secrets_match(&SECRET.to_uppercase(), SECRET));
        let mut flipped = SECRET.to_string();
        flipped.replace_range(..1, "1");
        assert!(!secrets_match(&flipped, SECRET));
    }
}
