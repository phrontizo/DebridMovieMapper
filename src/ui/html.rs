//! The frame every UI page shares: the head, the navigation bar and the footer.

use crate::users::{Role, UserRecord};
use maud::{html, Markup, DOCTYPE};

/// The navigation entry a page belongs to, shown as the current one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nav {
    Library,
    Watchlist,
    Search,
    Users,
    None,
}

/// The notice TMDB's terms ask every page that shows its data to carry.
const TMDB_NOTICE: &str =
    "This product uses the TMDB API but is not endorsed or certified by TMDB.";

/// A whole page around `body`. With a signed-in `user`, the page opens with the navigation (Users
/// for an admin only), the user's name and a sign-out button. Every value is escaped by `maud`.
pub(crate) fn layout(title: &str, user: Option<&UserRecord>, active: Nav, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) }
                link rel="stylesheet" href="/ui/static/app.css";
                script src="/ui/static/app.js" defer {}
            }
            body {
                @if let Some(user) = user {
                    header.bar {
                        nav aria-label="Main" {
                            (nav_link("/ui/library", "Library", active == Nav::Library))
                            (nav_link("/ui/watchlist", "My watchlist", active == Nav::Watchlist))
                            (nav_link("/ui/search", "Search", active == Nav::Search))
                            @if user.role == Role::Admin {
                                (nav_link("/ui/users", "Users", active == Nav::Users))
                            }
                        }
                        div.who {
                            span { (user.name) }
                            form method="post" action="/ui/signout" {
                                button type="submit" { "Sign out" }
                            }
                        }
                    }
                }
                main { (body) }
                footer { p { (TMDB_NOTICE) } }
            }
        }
    }
}

fn nav_link(href: &str, label: &str, current: bool) -> Markup {
    html! {
        @if current {
            a.current href=(href) aria-current="page" { (label) }
        } @else {
            a href=(href) { (label) }
        }
    }
}
