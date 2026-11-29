//! The frame every UI page shares: the head, the navigation bar and the footer.

use crate::ui::http::safe_back;
use crate::ui::model::{is_poster_file, short_date, Card, CardStatus};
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

/// The ribbon over a poster: its text and the style class that colours it. A plain listed title
/// has none.
fn ribbon(status: &CardStatus) -> Option<(String, &'static str)> {
    Some(match status {
        CardStatus::Listed => return None,
        CardStatus::Kept => ("Kept".to_string(), "keep"),
        CardStatus::Leaving { on } => (format!("Leaving {}", short_date(*on)), "leave"),
        CardStatus::Fetching => ("Fetching".to_string(), "fetch"),
        CardStatus::NotFoundYet => ("Not found yet".to_string(), "miss"),
        CardStatus::Collection => ("Collection".to_string(), "other"),
        CardStatus::Unmatched => ("Unmatched".to_string(), "other"),
        CardStatus::NotInLibrary => ("Not in the library".to_string(), "other"),
    })
}

/// The first letter of a name, in capitals, for the badge that shows who lists a title.
fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

fn card_markup(card: &Card) -> Markup {
    // A poster that is not a poster file is never put in a URL, whoever built the card.
    let poster = card.poster.as_deref().filter(|file| is_poster_file(file));
    let poster_class = if poster.is_some() {
        "poster"
    } else {
        "poster noposter"
    };
    let class = match (card.on_my_list, card.kept_by_me) {
        (_, true) => "card mine kept",
        (true, false) => "card mine",
        (false, false) => "card",
    };
    html! {
        article class=(class) {
            div class=(poster_class) {
                @if let Some(file) = poster {
                    img src=(format!("/ui/posters/w342/{file}")) alt=(card.title)
                        width="342" height="513" loading="lazy";
                }
                span.fallback { (card.title) }
                @if let Some((text, class)) = ribbon(&card.status) {
                    span class=(format!("ribbon ribbon-{class}")) { (text) }
                }
            }
            div.info {
                h3.name {
                    (card.title)
                    @if let Some(year) = &card.year {
                        " " span.year { "(" (year) ")" }
                    }
                }
                p.reason { (card.reason) }
                @if let Some(detail) = &card.detail {
                    p.detail { (detail) }
                }
                @if !card.lister_names.is_empty() {
                    p.who {
                        @for name in &card.lister_names {
                            span.initial title=(name) { (initial(name)) }
                        }
                    }
                }
            }
        }
    }
}

/// The buttons that switch a title list between its views. Hidden until `app.js` shows them, so a
/// browser without the script has no buttons that do nothing.
pub(crate) fn view_switch() -> Markup {
    html! {
        div.view-switch role="group" aria-label="View" hidden {
            button type="button" data-view="grid" { "Grid" }
            button type="button" data-view="rows" { "Rows" }
        }
    }
}

/// One list for both views. app.js switches the container between the classes "grid" and "rows".
/// `back` is where a later action returns to; it is kept only when it is a path on this site.
pub(crate) fn title_list(cards: &[Card], back: &str) -> Markup {
    let back = safe_back(Some(back), "/ui/library");
    html! {
        div class="titles grid" data-back=(back) {
            @for card in cards {
                (card_markup(card))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::model::{Card, CardStatus};
    use crate::vfs::MediaType;

    fn card(title: &str, poster: Option<&str>) -> Card {
        Card {
            title_ref: Some((MediaType::Movie, 1)),
            title: title.into(),
            year: Some("2010".into()),
            poster: poster.map(str::to_string),
            status: CardStatus::Kept,
            lister_names: vec!["Sam".into(), "Jo".into()],
            reason: "On your list and Jo's, kept forever".into(),
            detail: Some("1080p BluRay".into()),
            on_my_list: true,
            kept_by_me: true,
        }
    }

    #[test]
    fn the_list_returns_to_a_safe_path_only() {
        let cards = [card("Alpha", None)];
        let html = |back| title_list(&cards, back).into_string();
        assert!(html("/ui/library?show=mine").contains(r#"data-back="/ui/library?show=mine""#));
        for bad in [
            "//evil.example/x",
            "https://evil.example",
            "/other",
            "",
            "/ui/\\x",
        ] {
            let out = html(bad);
            assert!(out.contains(r#"data-back="/ui/library""#), "{bad}: {out}");
            assert!(!out.contains("evil"), "{bad}: {out}");
        }
    }

    #[test]
    fn a_card_shows_its_status_year_reason_quality_and_the_initials_of_who_lists_it() {
        let out = title_list(&[card("Alpha", Some("a.jpg"))], "/ui/library").into_string();
        for part in [
            "Alpha",
            "2010",
            "Kept",
            "On your list and Jo's, kept forever",
            "1080p BluRay",
            r#"title="Sam""#,
            r#"title="Jo""#,
        ] {
            assert!(out.contains(part), "{part} in {out}");
        }
        assert!(out.contains(r#"class="poster""#));
        assert!(!out.contains("noposter"));
    }

    #[test]
    fn a_title_and_a_name_are_escaped() {
        let mut c = card("<b>x</b>", Some("a.jpg"));
        c.lister_names = vec!["<i>Sam</i>".into()];
        let out = title_list(&[c], "/ui/library").into_string();
        assert!(!out.contains("<b>x"), "{out}");
        assert!(!out.contains("<i>Sam"), "{out}");
        assert!(out.contains("&lt;b&gt;x&lt;/b&gt;"), "{out}");
    }

    #[test]
    fn the_view_switch_is_hidden_until_the_script_shows_it() {
        let out = view_switch().into_string();
        assert!(out.contains(r#"class="view-switch""#), "{out}");
        assert!(out.contains("hidden"), "{out}");
        assert!(out.contains(r#"data-view="grid""#) && out.contains(r#"data-view="rows""#));
    }

    #[test]
    fn a_poster_that_is_not_a_poster_file_shows_the_plain_block() {
        for bad in ["../x.jpg", "a/b.jpg", "a.gif", "", "x.jpg?y=1"] {
            let out = title_list(&[card("Alpha", Some(bad))], "/ui/library").into_string();
            assert!(!out.contains("<img"), "{bad}: {out}");
            assert!(out.contains("poster noposter"), "{bad}: {out}");
        }
    }
}
