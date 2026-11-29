//! The UI pages. Each answers with a whole response.

pub(crate) mod setup;
pub(crate) mod signin;

use super::html::{layout, Nav};
use super::http::{page, redirect, FormError};
use super::Ctx;
use crate::users::{UserError, UserRecord};
use dav_server::body::Body;
use hyper::{Method, Response, StatusCode};
use maud::{html, Markup};
use tracing::warn;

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

/// What a page says when a user change was refused. The setup pages and the users page share
/// it. A store failure's own text is logged at warn and never shown.
pub(crate) fn user_error_message(e: &UserError) -> &'static str {
    match e {
        UserError::NameInvalid => "A name needs 1 to 40 characters.",
        UserError::NameTaken => "That name is already in use.",
        UserError::PasswordTooShort => "A password needs at least 8 characters.",
        UserError::NeedsCredential => "A user needs a password or a Jellyfin account.",
        UserError::JellyfinAccountTaken => "That Jellyfin account is linked to another user.",
        UserError::LastAdmin => "The last admin cannot be removed or demoted.",
        UserError::AdminNeedsLocalPassword => {
            "At least one admin must keep a password of their own."
        }
        UserError::NotFound => "That user no longer exists.",
        UserError::Store(text) => {
            warn!("A user change could not be saved: {text}");
            "The change could not be saved. Try again."
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_user_change_reads_as_one_of_the_shared_sentences() {
        assert_eq!(
            user_error_message(&UserError::NeedsCredential),
            "A user needs a password or a Jellyfin account."
        );
        assert_eq!(
            user_error_message(&UserError::JellyfinAccountTaken),
            "That Jellyfin account is linked to another user."
        );
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            assert_eq!(
                user_error_message(&UserError::Store("disk full".into())),
                "The change could not be saved. Try again."
            );
        });
        assert!(
            logs.contains("disk full"),
            "the store's text is logged: {logs}"
        );
    }
}
