//! The UI pages. Each answers with a whole response.

pub(crate) mod setup;
pub(crate) mod signin;

use super::html::{layout, Nav};
use super::http::{page, redirect, FormError};
use super::Ctx;
use crate::users::UserRecord;
use dav_server::body::Body;
use hyper::{Method, Response, StatusCode};
use maud::{html, Markup};

/// Answer a request from a signed-in user.
pub(crate) fn signed_in(ctx: Ctx, method: &Method, path: &str) -> Response<Body> {
    match (method, path) {
        (&Method::GET, "/ui" | "/ui/") => redirect("/ui/library"),
        _ => not_found(Some(&ctx.user)),
    }
}

/// A short page with a heading and a line of text, for a refusal or an error.
pub(crate) fn message(
    status: StatusCode,
    user: Option<&UserRecord>,
    heading: &str,
    text: Markup,
) -> Response<Body> {
    page(
        status,
        layout(
            heading,
            user,
            Nav::None,
            html! {
                h1 { (heading) }
                p { (text) }
            },
        ),
    )
}

pub(crate) fn not_found(user: Option<&UserRecord>) -> Response<Body> {
    message(
        StatusCode::NOT_FOUND,
        user,
        "Not found",
        html! { "There is no page at this address. " a href="/ui/library" { "Go to the library." } },
    )
}

/// The answer to a form that could not be read: 413 when it is too large, 400 otherwise.
pub(crate) fn form_error(error: FormError, user: Option<&UserRecord>) -> Response<Body> {
    match error {
        FormError::TooLarge => message(
            StatusCode::PAYLOAD_TOO_LARGE,
            user,
            "Form too large",
            html! { "The form sent was larger than this page accepts." },
        ),
        FormError::Malformed => message(
            StatusCode::BAD_REQUEST,
            user,
            "Form not readable",
            html! { "The form sent could not be read." },
        ),
    }
}
