//! The UI pages. Each answers with a whole response.

pub(crate) mod about;
pub(crate) mod collection;
pub(crate) mod copy;
pub(crate) mod finished;
pub(crate) mod library;
mod releases;
pub(crate) mod search;
pub(crate) mod settings;
pub(crate) mod setup;
pub(crate) mod signin;
mod steps;
pub(crate) mod title;
pub(crate) mod users;
pub(crate) mod watchlist;

use super::html::{layout, Nav};
use super::http::{page, redirect, Form, FormError};
use super::Ctx;
use crate::jellyfin_client::{JellyfinClient, JellyfinUser};
use crate::users::{UserError, UserRecord};
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use tracing::warn;

/// Where a signed-in user starts: their own watchlist. Signing in, `/ui` and the pages that lead
/// nowhere else go there.
pub(crate) const HOME: &str = "/ui/watchlist";

/// The longest a page waits for TMDB before it answers as it does when TMDB fails (finding 47 of
/// the follow-up): the search's view, whose requests share it, the find for an IMDB number with
/// the read of a show after it, an add's read of its title, a title's page that reads its title
/// before it draws, a title's check of what can be fetched, whose reads of TMDB share it, and a
/// collection's page.
/// It is well inside the minute after which `app.js` puts a waiting button back. Only reads from
/// TMDB are bounded: a write to the store is never cut off. A read dropped at the bound keeps the
/// place it reserved in the client's pacing, and the client's own tries and the background jobs
/// are not bounded.
pub(crate) const TMDB_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The longest a title's release list may take as a whole: its reads of TMDB, the search and the
/// season counts. The page reads its title from TMDB within [`TMDB_WAIT`] before the list starts,
/// so the two together stay inside the minute after which `app.js` puts a waiting button back. A
/// search dropped at the bound keeps the place it reserved in the scraper's limiter, so a second
/// search, sent once the button is back, waits behind it there.
pub(crate) const LIST_WAIT: std::time::Duration = std::time::Duration::from_secs(40);

/// The link to [`HOME`] that a page which leads nowhere else ends with.
pub(crate) fn home_link() -> Markup {
    html! { a href=(HOME) { "Go to your watchlist." } }
}

/// A count with its thousands grouped by commas, as the pages write one: "1,210".
pub(crate) fn thousands(n: impl std::fmt::Display) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Answer a request from a signed-in user.
pub(crate) async fn signed_in<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let path = req.uri().path().to_string();
    if users::is_users_path(&path) {
        return users::handle(ctx, req).await;
    }
    if finished::is_finished_path(&path) {
        return finished::handle(ctx, req).await;
    }
    if settings::is_settings_path(&path) {
        return settings::handle(ctx, req).await;
    }
    if library::is_poster_path(&path) && req.method() == Method::GET {
        return library::poster(ctx, &path).await;
    }
    if library::is_library_path(&path) && req.method() == Method::GET {
        return library::handle(ctx, req).await;
    }
    if watchlist::is_watchlist_path(&path) && req.method() == Method::GET {
        return watchlist::handle(ctx, req.uri().query()).await;
    }
    if watchlist::is_list_path(&path) && req.method() == Method::POST {
        return watchlist::change(ctx, req).await;
    }
    if search::is_search_path(&path) && req.method() == Method::GET {
        return search::handle(ctx, req).await;
    }
    if collection::is_collection_path(&path) {
        return collection::handle(ctx, req).await;
    }
    if title::is_title_path(&path) {
        return title::handle(ctx, req).await;
    }
    if copy::is_copy_path(&path) {
        return copy::handle(ctx, req).await;
    }
    match (req.method(), path.as_str()) {
        (&Method::GET, "/ui" | "/ui/") => redirect(HOME),
        (&Method::GET, "/ui/about") => about::show(&ctx.user),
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

/// The page for an address that has none. A signed-in user is offered their watchlist; anyone
/// else `/ui`, which sends a person to sign-in or to setup, or, if they are signed in, to their
/// watchlist.
pub(crate) fn not_found(user: Option<&UserRecord>) -> Response<Body> {
    let way_on = match user {
        Some(_) => home_link(),
        None => html! { a href="/ui" { "Go to the start page." } },
    };
    message(
        StatusCode::NOT_FOUND,
        user,
        "Not found",
        html! { "There is no page at this address. " (way_on) },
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
        UserError::Unreadable => "That user's record could not be read, so nothing was changed.",
        UserError::JellyfinUnreadable => {
            "Jellyfin could not be read, so the link was not made. Try again."
        }
        UserError::ChangedMeanwhile => {
            "That user was changed while the link was being made, so it was not made. Try again."
        }
        UserError::Store(text) => {
            warn!("A user change could not be saved: {text}");
            "The change could not be saved. Try again."
        }
    }
}

// ── choosing a Jellyfin account ──────────────────────────────────────────────

/// The Jellyfin accounts a link can be chosen from.
pub(crate) enum JellyfinUsers {
    NotConfigured,
    Unreadable,
    Listed(Vec<JellyfinUser>),
}

/// The list Jellyfin gives now, read for one request. A failed read is logged at warn.
pub(crate) async fn jellyfin_users(client: Option<&JellyfinClient>) -> JellyfinUsers {
    let Some(client) = client else {
        return JellyfinUsers::NotConfigured;
    };
    match client.users().await {
        Ok(users) => JellyfinUsers::Listed(users),
        Err(e) => {
            warn!("The Jellyfin user list could not be read: {e}");
            JellyfinUsers::Unreadable
        }
    }
}

pub(crate) const JELLYFIN_UNREADABLE: &str =
    "Jellyfin could not be read, so no Jellyfin account can be linked now. A user then needs a password.";

/// The link a form's `jellyfin` field chose: none for an empty choice, or a Jellyfin account on the
/// list read for this request, with the list's name for it and never a name from the form. Err with
/// the reason when the list has no such account or cannot be read.
pub(crate) async fn chosen_link(
    client: Option<&JellyfinClient>,
    form: &Form,
) -> Result<Option<(String, String)>, &'static str> {
    let Some(id) = form.get("jellyfin").filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    match jellyfin_users(client).await {
        JellyfinUsers::Listed(users) => users
            .into_iter()
            .find(|u| u.id == id)
            .map(|u| Some((u.id, u.name)))
            .ok_or("That Jellyfin account is not on the list Jellyfin gave."),
        JellyfinUsers::NotConfigured | JellyfinUsers::Unreadable => Err(JELLYFIN_UNREADABLE),
    }
}

/// The label of a form's password field: optional with a Jellyfin account only while one can be
/// chosen (finding 37 of the follow-up). Without Jellyfin each user needs a password, and while
/// Jellyfin cannot be read a new user does too (fix round 1, P-M2), as the form says beside it.
pub(crate) fn password_label(users: &JellyfinUsers) -> &'static str {
    match users {
        JellyfinUsers::NotConfigured | JellyfinUsers::Unreadable => "Password",
        JellyfinUsers::Listed(_) => "Password (optional with a Jellyfin account)",
    }
}

/// The Jellyfin account field of a form: a choice from the list Jellyfin gave, or a line saying why
/// there is none.
pub(crate) fn jellyfin_field(users: &JellyfinUsers, selected: Option<&str>) -> Markup {
    match users {
        JellyfinUsers::NotConfigured => html! {
            p.hint { "Jellyfin is not set up, so each user needs a password." }
        },
        JellyfinUsers::Unreadable => html! { p.problem { (JELLYFIN_UNREADABLE) } },
        JellyfinUsers::Listed(list) => html! {
            label for="jellyfin" { "Jellyfin account (optional)" }
            select #jellyfin name="jellyfin" {
                option value="" { "Not linked" }
                @for u in list {
                    @if selected == Some(u.id.as_str()) {
                        option value=(u.id) selected { (u.name) }
                    } @else {
                        option value=(u.id) { (u.name) }
                    }
                }
            }
            p.hint {
                "A user linked to Jellyfin can sign in with their Jellyfin password, and what they "
                "watch there shapes their watchlist."
            }
        },
    }
}

/// The answer to a form that could not be read: 413 when it is too large, 400 otherwise. It says
/// what went wrong and links to `back` with the words `to`: the page the form came from, or the
/// sign-in page when nobody is signed in.
pub(crate) fn form_error(
    error: FormError,
    user: Option<&UserRecord>,
    back: &str,
    to: &str,
) -> Response<Body> {
    let (status, heading, what) = match error {
        FormError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Form too large",
            "The form sent was larger than this page accepts.",
        ),
        FormError::Malformed => (
            StatusCode::BAD_REQUEST,
            "Form not readable",
            "The form sent could not be read.",
        ),
    };
    message(
        status,
        user,
        heading,
        html! { (what) " " a href=(back) { (to) } },
    )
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
