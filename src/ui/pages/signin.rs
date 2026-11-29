//! The sign-in page, signing in, and signing out.

use super::form_error;
use crate::auth::{sign_in, SignIn, SESSION_TTL_SECS};
use crate::store::Store;
use crate::ui::html::{layout, Nav};
use crate::ui::http::{cookie, page, read_form, redirect, safe_back, Form, MAX_FORM_BYTES};
use crate::ui::{UiService, SESSION_COOKIE};
use dav_server::body::Body;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Request, Response, StatusCode};
use maud::html;
use tracing::warn;

const WRONG: &str = "Wrong name or password.";
const THROTTLED: &str = "Too many attempts. Try again in a minute.";
const UNREACHABLE: &str = "Jellyfin could not be reached, so your password could not be checked.";
const NOT_STORED: &str = "Signing in did not finish. Try again.";

/// Where a user goes after signing in when no safe `next` says otherwise.
const HOME: &str = "/ui/library";

/// The sign-in form. `name` is filled in, `next` is carried along when it is a safe way back,
/// and `message` says why the last attempt failed. The hint about Jellyfin passwords shows only
/// when Jellyfin is configured.
fn form_page(
    status: StatusCode,
    name: &str,
    next: Option<&str>,
    message: Option<&str>,
    jellyfin: bool,
) -> Response<Body> {
    let next = Some(safe_back(next, "")).filter(|n| !n.is_empty());
    page(
        status,
        layout(
            "Sign in",
            None,
            Nav::None,
            html! {
                div.signin {
                    h1 { "Sign in" }
                    @if let Some(message) = message {
                        p.problem role="alert" { (message) }
                    }
                    form method="post" action="/ui/signin" {
                        @if let Some(next) = next {
                            input type="hidden" name="next" value=(next);
                        }
                        label for="name" { "Name" }
                        input #name type="text" name="name" value=(name)
                            autocomplete="username" required autofocus;
                        label for="password" { "Password" }
                        input #password type="password" name="password"
                            autocomplete="current-password" required;
                        button type="submit" { "Sign in" }
                    }
                    @if jellyfin {
                        p.hint { "A user linked to Jellyfin can use their Jellyfin password." }
                    }
                }
            },
        ),
    )
}

/// `GET /ui/signin`: the form, or for a signed-in user a redirect to `next` or the library.
pub(crate) fn show(query: Option<&str>, signed_in: bool, jellyfin: bool) -> Response<Body> {
    let query = Form::parse(query.unwrap_or_default().as_bytes()).ok();
    let next = query.as_ref().and_then(|q| q.get("next"));
    if signed_in {
        return redirect(safe_back(next, HOME));
    }
    form_page(StatusCode::OK, "", next, None, jellyfin)
}

/// `POST /ui/signin`: check the name and password, and on success set the session cookie and go to
/// `next` or the library.
pub(crate) async fn submit<B>(ui: &UiService, req: Request<B>, now: u64) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let secure = behind_tls(req.headers());
    let form = match read_form(req.into_body(), MAX_FORM_BYTES).await {
        Ok(form) => form,
        Err(e) => return form_error(e, None),
    };
    let name = form.get("name").unwrap_or_default();
    let password = form.get("password").unwrap_or_default();
    let next = form.get("next");
    let jellyfin = ui.app.jellyfin_client.as_deref();
    let failed = |status, message| form_page(status, name, next, Some(message), jellyfin.is_some());
    match sign_in(&ui.app.store, jellyfin, &ui.throttle, name, password, now).await {
        SignIn::Ok { token, .. } => {
            let mut resp = redirect(safe_back(next, HOME));
            let cookie = format!(
                "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/ui; Max-Age={SESSION_TTL_SECS}{}",
                if secure { "; Secure" } else { "" }
            );
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, value);
            }
            resp
        }
        SignIn::WrongCredentials => failed(StatusCode::UNAUTHORIZED, WRONG),
        SignIn::Throttled(wait) => {
            let mut resp = failed(StatusCode::TOO_MANY_REQUESTS, THROTTLED);
            let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(secs));
            resp
        }
        SignIn::JellyfinUnreachable => failed(StatusCode::SERVICE_UNAVAILABLE, UNREACHABLE),
        SignIn::SessionNotStored => failed(StatusCode::INTERNAL_SERVER_ERROR, NOT_STORED),
    }
}

/// `POST /ui/signout`: forget the session the cookie names, clear the cookie and go to the form.
pub(crate) async fn sign_out(store: &Store, headers: &HeaderMap) -> Response<Body> {
    if let Some(token) = cookie(headers, SESSION_COOKIE) {
        if let Err(e) = store.remove_session(token.to_string()).await {
            warn!("Could not remove a session at sign-out: {e}");
        }
    }
    let mut resp = redirect("/ui/signin");
    clear_session_cookie(&mut resp, headers);
    resp
}

/// Make `resp` clear the session cookie, `Secure` when the request came through a TLS proxy.
pub(crate) fn clear_session_cookie(resp: &mut Response<Body>, headers: &HeaderMap) {
    let cleared = format!(
        "{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/ui; Max-Age=0{}",
        if behind_tls(headers) { "; Secure" } else { "" }
    );
    if let Ok(value) = HeaderValue::from_str(&cleared) {
        resp.headers_mut().insert(header::SET_COOKIE, value);
    }
}

/// Whether a TLS proxy in front says the browser used https (`X-Forwarded-Proto`, first hop).
fn behind_tls(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}
