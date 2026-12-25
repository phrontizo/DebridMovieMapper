//! The frame every UI page shares: the head, the navigation bar and, for a signed-in user, the
//! footer, which links to the About page.

use crate::ui::http::{card_id, media_code, safe_back};
use crate::ui::model::{is_poster_file, short_date, Card, CardStatus, FetchState};
use crate::users::{Role, UserRecord};
use crate::vfs::MediaType;
use maud::{html, Markup, DOCTYPE};

/// The navigation entry a page belongs to, shown as the current one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nav {
    Watchlist,
    Library,
    Search,
    Users,
    Finished,
    Settings,
    None,
}

/// What every page's title ends with, after the page's own name (finding 43 of the follow-up).
const TITLE_END: &str = " · DMM";

/// A whole page around `body`, titled `title` and DMM's name. With a signed-in `user`, the page
/// opens with the bar: DMM's name in plain text, then the navigation, the user's own watchlist first
/// and then the library and Search, then "Menu" and the group it opens: Users, Finished titles and
/// Settings for an admin only, the user's name and a sign-out button. It ends with a footer that
/// names DMM and links to the About page. One markup serves every width (finding 36 of the
/// follow-up): above 48 rem the stylesheet draws the bar in one row with no "Menu" and shows the
/// group, and up to 48 rem, where the row has no room for DMM's name, the footer names it and the
/// group shows only while "Menu", an empty `details`, is open. A page drawn for nobody (sign-in, a
/// setup screen, an error page with no session) has no bar and no footer, since the About page
/// needs a session and leads elsewhere without one, and names DMM above its heading; no page is
/// drawn for a user before setup is finished. Every value is escaped by `maud`. The page links the
/// stylesheet and the script of its own build, by the fingerprint of their content
/// (`ui::app_css_href`).
pub(crate) fn layout(title: &str, user: Option<&UserRecord>, active: Nav, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) (TITLE_END) }
                link rel="stylesheet" href=(crate::ui::app_css_href());
                script src=(crate::ui::app_js_href()) defer {}
            }
            body {
                @if let Some(user) = user {
                    header.bar {
                        p.dmm { "DMM" }
                        nav aria-label="Main" {
                            (nav_link("/ui/watchlist", "My watchlist", active == Nav::Watchlist))
                            (nav_link("/ui/library", "Library", active == Nav::Library))
                            (nav_link("/ui/search", "Search", active == Nav::Search))
                            // Up to 48 rem the group after it shows only while this is open
                            // (`details[open] ~ .rest`), with no script.
                            details.menu { summary { "Menu" } }
                            div.rest {
                                @if user.role == Role::Admin {
                                    (nav_link("/ui/users", "Users", active == Nav::Users))
                                    (nav_link("/ui/finished", "Finished titles", active == Nav::Finished))
                                    (nav_link("/ui/settings", "Settings", active == Nav::Settings))
                                }
                                div.who {
                                    span { (user.name) }
                                    form method="post" action="/ui/signout" {
                                        button type="submit" { "Sign out" }
                                    }
                                }
                            }
                        }
                    }
                } @else {
                    header.plain { p.dmm { "DMM" } }
                }
                main { (body) }
                // The credits TMDB's terms ask for are on the About page.
                @if user.is_some() {
                    footer { p { span.dmm { "DMM" } " " a href="/ui/about" { "About" } } }
                }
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

/// The ribbon over a title's poster, as a card and the title's page both draw it: the state's
/// words, in the class that gives the state its colour. A plain listed title has none. On a
/// title's page, whose status line under the name says the same, `hidden` keeps it from a screen
/// reader.
pub(crate) fn ribbon_mark(status: &CardStatus, hidden: bool) -> Markup {
    html! {
        @if let Some((text, class)) = ribbon(status) {
            @if hidden {
                span class=(format!("ribbon ribbon-{class}")) aria-hidden="true" { (text) }
            } @else {
                span class=(format!("ribbon ribbon-{class}")) { (text) }
            }
        }
    }
}

/// The ribbon over a poster: its text and the style class that colours it. A plain listed title
/// has none. "Waiting" states a plain fact, as "In a set" does, and takes the neutral class;
/// "Cannot be fetched" takes the problem colour of "Not found yet", since both say that a listed
/// title has no copy and DMM is not getting one (findings 34 and 37 of the follow-up).
fn ribbon(status: &CardStatus) -> Option<(String, &'static str)> {
    Some(match status {
        CardStatus::Listed => return None,
        CardStatus::Kept => ("Kept".to_string(), "keep"),
        CardStatus::Leaving { on } => (format!("Leaving {}", short_date(*on)), "leave"),
        CardStatus::Waiting => (FetchState::Waiting.label().to_string(), "other"),
        CardStatus::Fetching => (FetchState::Fetching.label().to_string(), "fetch"),
        CardStatus::NotFoundYet { .. } => (FetchState::NotFoundYet.label().to_string(), "miss"),
        CardStatus::CannotBeFetched => (FetchState::CannotBeFetched.label().to_string(), "miss"),
        CardStatus::InASet(_) | CardStatus::InAnUnsplitSet => ("In a set".to_string(), "other"),
        CardStatus::Unmatched => ("Unmatched".to_string(), "other"),
        CardStatus::SetAside => ("Set aside".to_string(), "other"),
        CardStatus::NotInLibrary => ("Not in the library".to_string(), "other"),
    })
}

/// The first letter of a name, in capitals, for the circle that shows who lists a title.
fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

/// The path of a title's page.
pub(crate) fn title_path(title: &(MediaType, u64)) -> String {
    format!("/ui/title/{}/{}", media_code(&title.0), title.1)
}

/// What a page says under its heading after a change. One that says only that what the person did
/// was done is in the good colour (`notice good`); any other is plain.
pub(crate) struct Notice {
    text: String,
    worked: bool,
}

impl Notice {
    /// A notice that what the person did was done.
    pub(crate) fn worked(text: impl Into<String>) -> Self {
        Notice {
            text: text.into(),
            worked: true,
        }
    }

    /// Any other notice: one that says nothing was changed, or that part of a change was not done.
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Notice {
            text: text.into(),
            worked: false,
        }
    }
}

impl Notice {
    /// The notice, with `id` when it stands in a card, where it carries the card's id so that the
    /// browser lands on it (round 2 of task 10).
    fn markup(&self, id: Option<&str>) -> Markup {
        html! {
            @if self.worked {
                p.notice.good id=[id] role="status" { (self.text) }
            } @else {
                p.notice id=[id] role="status" { (self.text) }
            }
        }
    }
}

impl maud::Render for Notice {
    fn render(&self) -> Markup {
        self.markup(None)
    }
}

/// What the button of an add to a list says while the add waits: it asks TMDB for the title's
/// details first ([`list_form`]). Keeping and removing wait on nothing.
pub(crate) const ADDING: &str = "Adding…";

/// A form that posts one change of a list for `title` to `action` (one of the `/ui/list/`
/// routes), carrying the title, the `extra` fields (a `keep`, or the `user_id` of the list an admin
/// changes), and `back` as the way back. `back` must already have passed `safe_back`. With
/// `primary` its button is the screen's one filled button; otherwise it is plain. `busy` is what
/// the pressed button says while the change waits on another service (`data-busy`, which `app.js`
/// shows), for a change that does.
pub(crate) fn list_form(
    action: &str,
    title: &(MediaType, u64),
    extra: &[(&str, &str)],
    back: &str,
    label: &str,
    primary: bool,
    busy: Option<&str>,
) -> Markup {
    html! {
        form.inline method="post" action=(action) data-busy=[busy] {
            input type="hidden" name="media_type" value=(media_code(&title.0));
            input type="hidden" name="tmdb_id" value=(title.1);
            @for (name, value) in extra {
                input type="hidden" name=(name) value=(value);
            }
            input type="hidden" name="back" value=(back);
            @if primary {
                button.primary type="submit" { (label) }
            } @else {
                button type="submit" { (label) }
            }
        }
    }
}

/// The buttons that change the viewer's own list for a card's title: "Add to my list" for a title
/// they do not list, else "Keep forever" or "Stop keeping", and "Remove". An unmatched item has
/// none. They are plain: a grid of titles has no main action. Each comes back to `page`, the page
/// the card is on, at the card ([`card_id`]).
fn card_buttons(card: &Card, page: &str) -> Markup {
    let Some(title) = &card.title_ref else {
        return html! {};
    };
    let back = format!("{page}#{}", card_id(title));
    let back = back.as_str();
    html! {
        div.buttons {
            @if !card.on_my_list {
                (list_form("/ui/list/add", title, &[], back, "Add to my list", false, Some(ADDING)))
            } @else {
                @if card.kept_by_me {
                    (list_form("/ui/list/keep", title, &[("keep", "0")], back, "Stop keeping", false, None))
                } @else {
                    (list_form("/ui/list/keep", title, &[("keep", "1")], back, "Keep forever", false, None))
                }
                (list_form("/ui/list/remove", title, &[], back, "Remove", false, None))
            }
        }
    }
}

/// A card. Its name is one link that holds its year, so that a year that wraps wraps inside it
/// (finding 41 of the follow-up); an unmatched item's name is no link. The poster links to the
/// same page and is the target that opens the title. A card of a title has the title's
/// [`card_id`], on the card, or on `notice`, the notice of a change made from it, which stands
/// under its buttons, when it carries one.
fn card_markup(card: &Card, page: &str, notice: Option<&Notice>) -> Markup {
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
    let picture = html! {
        @if let Some(file) = poster {
            img src=(format!("/ui/posters/w342/{file}")) alt=(card.title)
                width="342" height="513" loading="lazy";
        }
        span.fallback { (card.title) }
        (ribbon_mark(&card.status, false))
    };
    let year = html! {
        @if let Some(year) = &card.year {
            " " span.year { "(" (year) ")" }
        }
    };
    // Where a change made from the card lands: the card, or, when the card carries the notice of
    // that change, the notice, which the stylesheet sets near the window's bottom, so that as much
    // of the card as fits stands above it (round 2 of task 10).
    let id = card.title_ref.as_ref().map(card_id);
    // A title's card leads to the title's page; an unmatched or set aside item's, on an admin's
    // page, to its copy's page.
    let link = card
        .title_ref
        .as_ref()
        .map(title_path)
        .or_else(|| card.copy.clone());
    let (on_card, on_notice) = match notice {
        Some(notice) => (None, Some(notice.markup(id.as_deref()))),
        None => (id, None),
    };
    html! {
        article class=(class) id=[on_card] {
            div class=(poster_class) {
                // The poster leads to the title's page as the name does. The name is the link a
                // keyboard and a screen reader get, so this one is kept out of their way.
                @if let Some(link) = &link {
                    a href=(link) tabindex="-1" aria-hidden="true" { (picture) }
                } @else {
                    (picture)
                }
            }
            div.info {
                h3.name {
                    @if let Some(link) = &link {
                        a href=(link) { (card.title) (year) }
                    } @else {
                        (card.title) (year)
                    }
                }
                // The viewer's progress is the card's main fact, so it comes first; then where
                // they stopped in a show under way, or what is coming of a running show.
                @if let Some(progress) = &card.progress {
                    p.progress { (progress.text) }
                }
                @if let Some(coming) = &card.coming {
                    p.coming { (coming) }
                }
                // A plain title on My watchlist that nobody else lists has no reason line.
                @if !card.reason.is_empty() {
                    p.reason { (card.reason) }
                }
                @if let Some(detail) = &card.detail {
                    p.detail { (detail) }
                }
                @for note in &card.notes {
                    p.note { (note) }
                }
                // Who lists the title is in the reason line's words. The initials say it again at a
                // glance, and are decoration, kept from a screen reader.
                @if !card.lister_names.is_empty() {
                    p.who aria-hidden="true" {
                        @for name in &card.lister_names {
                            span.initial { (initial(name)) }
                        }
                    }
                }
                (card_buttons(card, page))
                @if let Some(notice) = on_notice {
                    (notice)
                }
            }
        }
    }
}

/// The row of filters over a page's titles, as the Library and My watchlist draw it: one link for
/// each filter, given as its address, its words and whether it is the one chosen, which is drawn
/// as chosen and marked for a screen reader. A filter is a link and never a form, so it works
/// without the script.
pub(crate) fn filter_row(filters: impl IntoIterator<Item = (String, String, bool)>) -> Markup {
    html! {
        nav.filters aria-label="Filter" {
            @for (href, words, chosen) in filters {
                @if chosen {
                    a.pill.on href=(href) aria-current="true" { (words) }
                } @else {
                    a.pill href=(href) { (words) }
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

/// The notice of a change to a list, with the title it is about, so that a page can draw it in
/// that title's card ([`place_notice`]).
pub(crate) struct TitleNotice {
    pub(crate) title: (MediaType, u64),
    pub(crate) notice: Notice,
}

/// Where a page draws the notice of a change to a list (finding 42 of the follow-up). When
/// `cards`, the cards the page draws, hold one of the notice's title, the notice goes in that card
/// (the second value), and the browser lands there by the card's id, which the change's way back
/// names. Otherwise it stands under the page's heading (the first value), and the browser stays at
/// the top, since the id names nothing on the page. Never both.
pub(crate) fn place_notice<'a>(
    notice: Option<TitleNotice>,
    cards: impl IntoIterator<Item = &'a Card>,
) -> (Option<Notice>, Option<TitleNotice>) {
    let Some(notice) = notice else {
        return (None, None);
    };
    if cards
        .into_iter()
        .any(|card| card.title_ref.as_ref() == Some(&notice.title))
    {
        (None, Some(notice))
    } else {
        (Some(notice.notice), None)
    }
}

/// One list for both views. app.js switches the container between the classes "grid" and "rows".
/// `back` is the page the list is on, where each card's buttons return to; it is kept only when it
/// is a path on this site, and each card's forms add the card's id as its fragment, so a change
/// lands on the card it was made from (finding 42 of the follow-up). `notice`, which
/// [`place_notice`] gives, is drawn in the first card of its title, under its buttons.
pub(crate) fn title_list(cards: &[Card], back: &str, notice: Option<&TitleNotice>) -> Markup {
    let back = safe_back(Some(back), "/ui/library");
    let page = back.split_once('#').map_or(back, |(page, _)| page);
    let noticed = notice.and_then(|n| {
        cards
            .iter()
            .position(|card| card.title_ref.as_ref() == Some(&n.title))
    });
    html! {
        div class="titles grid" data-back=(page) {
            @for (at, card) in cards.iter().enumerate() {
                (card_markup(card, page, notice.filter(|_| noticed == Some(at)).map(|n| &n.notice)))
            }
        }
    }
}

/// The words the pages keep to (`DESIGN.md`, Wording), checked in what a person reads of a page.
/// A page's tests call [`wording::assert_wording`] on each page they draw.
#[cfg(test)]
pub(crate) mod wording {
    use regex::Regex;

    /// What a person reads of `body`: the text between its tags, the `title`, `alt`, `aria-label`
    /// and `placeholder` of its elements, and the words `app.js` shows from a form's or a link's
    /// `data-busy`, a line's `data-checking` and `data-failed`, and a search's results region's
    /// `data-said`. The markup, and every other attribute such as an address, a class or a form
    /// value, is left out.
    pub(crate) fn readable(body: &str) -> String {
        let read_aloud = Regex::new(
            r#"\s(?:title|alt|aria-label|placeholder|data-busy|data-checking|data-failed|data-said)="([^"]*)""#,
        )
        .unwrap();
        let tags = Regex::new(r"<[^>]*>").unwrap();
        let mut parts: Vec<String> = read_aloud
            .captures_iter(body)
            .map(|c| c[1].to_string())
            .collect();
        parts.push(tags.replace_all(body, " ").into_owned());
        parts
            .join(" ")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&")
    }

    /// The names the Settings page and setup's connections screen may use, where the admin chooses
    /// the debrid service.
    pub(crate) const SETTINGS_NAMES: &[&str] = &["Real-Debrid", "TorBox"];

    /// The names the About page may use: DMM's full name, given once, and the services it credits.
    pub(crate) const ABOUT_NAMES: &[&str] =
        &["DebridMovieMapper", "Real-Debrid", "TorBox", "Torrentio"];

    /// The words in which a collection's page, a film's page and the search may speak of TMDB's
    /// collections of films. A page's test passes the names of the collections it draws beside
    /// them.
    pub(crate) const COLLECTION_WORDS: &[&str] = &[
        "Collection ·",
        "this collection",
        "1 collection",
        "2 collections",
        "3 collections",
    ];

    /// Each rule what a person reads of `body` breaks, on a page that names nothing
    /// ([`breaks_naming`]).
    pub(crate) fn breaks(body: &str) -> Vec<String> {
        breaks_naming(body, &[])
    }

    /// Each rule what a person reads of `body` breaks. "The library" is what is held, "the debrid
    /// service" is TorBox or Real-Debrid, and DMM is the program, so a page never says "the
    /// service", "we" or "our", "the UI", "provider", "torrent" or "cached", and says "debrid" only
    /// in "debrid service", with "the" before it or without, as a heading or a label has it. It
    /// names neither TorBox nor Real-Debrid, and says "film", never "movie". A title is never named
    /// by its TMDB number, and IMDB is never mentioned. DMM fetches a copy, and a page never calls
    /// that a download, in any form (finding 38 of the follow-up). `names` are the names this page may use
    /// although they are, or hold, one of those words, such as TorBox and Real-Debrid on the
    /// Settings page ([`SETTINGS_NAMES`]) or DebridMovieMapper on the About page
    /// ([`ABOUT_NAMES`]); every other page passes none. A name is matched whole, with no letter or
    /// digit at either end of it. A collection is TMDB's grouping of films,
    /// and only the pages that show one say the word, in [`COLLECTION_WORDS`] and in its own name.
    /// A torrent of several titles is "a set", and no page calls one a collection (rule 57 of the
    /// torrent-holds-files design).
    pub(crate) fn breaks_naming(body: &str, names: &[&str]) -> Vec<String> {
        let text = readable(body);
        let named = names.iter().fold(text.to_lowercase(), |text, name| {
            let name = regex::escape(&name.to_lowercase());
            let whole = Regex::new(&format!(r"\b{{start-half}}{name}\b{{end-half}}")).unwrap();
            whole.replace_all(&text, "").into_owned()
        });
        let mut broken = Vec::new();
        for word in [
            "torrent",
            "cached",
            "the service",
            "provider",
            "imdb",
            "torbox",
            "download",
        ] {
            if named.contains(word) {
                broken.push(format!("says {word:?}"));
            }
        }
        if named.replace("debrid service", "").contains("debrid") {
            broken.push("says \"debrid\" outside \"the debrid service\"".to_string());
        }
        if named.contains("movie") {
            broken.push("says \"movie\" where a page says \"film\"".to_string());
        }
        if Regex::new(r"(?i)\b(we|our)\b").unwrap().is_match(&text) {
            broken.push("says \"we\" or \"our\" where a page says DMM".to_string());
        }
        if Regex::new(r"\bcollection").unwrap().is_match(&named) {
            broken.push("says \"collection\" where a page says \"a set\"".to_string());
        }
        if Regex::new(r"\bUI\b").unwrap().is_match(&text) {
            broken.push("says \"UI\"".to_string());
        }
        if Regex::new(r"TMDB \d").unwrap().is_match(&text) {
            broken.push("names a title by its TMDB number".to_string());
        }
        broken
    }

    /// Fail when what a person reads of `body` breaks a rule of the pages' words, on a page that
    /// names nothing ([`breaks`]).
    #[track_caller]
    pub(crate) fn assert_wording(body: &str) {
        assert_wording_naming(body, &[]);
    }

    /// Fail when what a person reads of `body` breaks a rule of the pages' words, on a page that
    /// may use `names` ([`breaks_naming`]).
    #[track_caller]
    pub(crate) fn assert_wording_naming(body: &str, names: &[&str]) {
        let broken = breaks_naming(body, names);
        assert!(
            broken.is_empty(),
            "{}\nin what a person reads of the page:\n{}",
            broken.join("\n"),
            readable(body)
        );
    }

    #[test]
    fn the_wording_rules_read_the_text_and_not_the_markup() {
        // Addresses, classes and form values are not read: a filter link, the debrid service
        // form's route, its heading id and its stored values say nothing.
        let page = r#"<a class="pill" href="/ui/library?show=movies">Films</a>
            <form action="/ui/settings/debrid"><option value="realdebrid">Choose</option>
            <input type="hidden" name="provider" value="TorBox">
            </form><p>The debrid service could not be read. DMM tries again.</p>
            <h2 id="debrid-heading">Debrid service</h2>"#;
        assert_eq!(breaks(page), Vec::<String>::new());
        // What a person reads of an element's own label counts, and so do the words the script
        // shows in a button while its form waits, or in a line while it loads (finding 6 and 7).
        assert_eq!(breaks(r#"<span title="Movie">M</span>"#).len(), 1);
        assert_eq!(breaks(r#"<img alt="The service">"#).len(), 1);
        assert_eq!(
            breaks(r#"<form data-busy="Asking the provider…"></form>"#).len(),
            1
        );
        assert_eq!(
            breaks(r#"<p data-checking="Checking the torrents…"></p>"#).len(),
            1
        );
        // And the words it puts beside the link when the check fails.
        assert_eq!(
            breaks(r#"<p data-failed="The provider could not be read."></p>"#).len(),
            1
        );
        // And the sentence it moves from a search's results into the line that announces.
        assert_eq!(
            breaks(r#"<div data-said="2 torrents found."></div>"#).len(),
            1
        );
    }

    /// A name that holds one of the words passes only on a page given leave to use it.
    #[test]
    fn a_name_passes_only_on_a_page_given_leave_to_use_it() {
        for (text, names) in [
            ("<option>Real-Debrid</option>", SETTINGS_NAMES),
            ("<option>TorBox</option>", SETTINGS_NAMES),
            (
                "<p>DebridMovieMapper (DMM) finds releases through a Torrentio addon.</p>",
                ABOUT_NAMES,
            ),
            (
                "<p>DMM works with Real-Debrid or TorBox as the debrid service.</p>",
                ABOUT_NAMES,
            ),
            (
                "<p>TMDB lists no films in this collection.</p>",
                COLLECTION_WORDS,
            ),
            (
                "<p>Collection · 3 films, 2017 to 2025</p>",
                COLLECTION_WORDS,
            ),
            (
                r#"<div data-said="2 collections, 12 results."></div>"#,
                COLLECTION_WORDS,
            ),
        ] {
            assert_eq!(breaks_naming(text, names), Vec::<String>::new(), "{text}");
            assert!(!breaks(text).is_empty(), "{text}");
        }
        // Leave to use a name is leave for that name only.
        assert!(!breaks_naming("<p>A Real-Debrid torrent</p>", SETTINGS_NAMES).is_empty());
        assert!(!breaks_naming("<p>The Movies/ folder</p>", ABOUT_NAMES).is_empty());
        for other in [
            "Part of a collection of 24 films",
            "In a collection",
            // A name is matched whole, so leave for "1 collection" is none for "21 collections".
            "21 collections",
            "1 collections",
            "12 collections, 40 results.",
        ] {
            let text = format!("<p>{other}</p>");
            assert!(!breaks_naming(&text, COLLECTION_WORDS).is_empty(), "{text}");
        }
    }

    #[test]
    fn each_word_the_pages_do_not_use_is_caught() {
        for (text, rule) in [
            ("Search for a movie or show", "movie"),
            ("The service tries again.", "service"),
            ("What we know", "we"),
            ("Added in the UI, 3 Dec", "UI"),
            ("The provider could not be read.", "provider"),
            ("A debrid account", "debrid"),
            ("A cached torrent", "torrent"),
            ("TMDB 603", "TMDB"),
            ("It has no IMDB id", "IMDB"),
            // Only the Settings page, setup's connections screen and About may name the service.
            ("TorBox could not be reached.", "TorBox"),
            // Finding 38 of the follow-up: DMM fetches a copy; the pages never call it a download.
            ("Being fetched, 42% downloaded", "download"),
            ("What is available to download", "download"),
            ("Downloads", "download"),
            // Rule 57 of the torrent-holds-files design: a torrent of several titles is "a set".
            (
                "Collection: several films in one, so it stays",
                "collection",
            ),
            ("It holds two collections", "collection"),
        ] {
            let broken = breaks(&format!("<p>{text}</p>"));
            assert!(
                broken
                    .iter()
                    .any(|b| b.to_lowercase().contains(&rule.to_lowercase())),
                "{text}: {broken:?}"
            );
        }
        // A word that holds one of them is not one of them.
        assert_eq!(
            breaks("<p>Wednesday, an hour, a UI_ALLOWED_HOSTS name, a recollection</p>"),
            Vec::<String>::new()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::model::{Card, CardStatus};
    use crate::ui::test_support::{css_rule, css_rules, CssRule};
    use crate::vfs::MediaType;
    use maud::Render;
    use std::collections::{BTreeMap, BTreeSet};

    fn card(title: &str, poster: Option<&str>) -> Card {
        Card {
            title_ref: Some((MediaType::Movie, 1)),
            title: title.into(),
            year: Some("2010".into()),
            poster: poster.map(str::to_string),
            status: CardStatus::Kept,
            lister_names: vec!["Sam".into(), "Jo".into()],
            keeper_names: Vec::new(),
            set_with: None,
            reason: "On your list and Jo's, kept forever".into(),
            detail: Some("1080p BluRay".into()),
            on_my_list: true,
            kept_by_me: true,
            notes: Vec::new(),
            progress: None,
            coming: None,
            group_order: None,
            missing: Vec::new(),
            copy: None,
        }
    }

    /// Finding 39 of the follow-up: a card made for My watchlist names only the others who list
    /// the title, and draws their initials and none of the viewer's. A plain title nobody else
    /// lists has neither a reason line nor a line of initials, and its buttons follow the lines
    /// above them.
    #[test]
    fn a_card_on_my_watchlist_names_only_the_others_and_draws_no_initial_of_the_viewer() {
        let shared = card("Alpha", None).on_own_list();
        let out = title_list(&[shared], "/ui/watchlist", None).into_string();
        assert!(
            out.contains(
                r#"<p class="reason">Kept forever, also on Jo's list</p><p class="detail">1080p BluRay</p><p class="who" aria-hidden="true"><span class="initial">J</span></p>"#
            ),
            "{out}"
        );
        let mut alone = card("Bravo", None);
        alone.status = CardStatus::Listed;
        alone.kept_by_me = false;
        alone.lister_names = vec!["Sam".into()];
        alone.detail = None;
        let out = title_list(&[alone.on_own_list()], "/ui/watchlist", None).into_string();
        assert!(!out.contains(r#"class="reason""#), "{out}");
        assert!(!out.contains(r#"class="who""#), "{out}");
        assert!(!out.contains(r#"class="initial""#), "{out}");
        assert!(
            out.contains(r#"(2010)</span></a></h3><div class="buttons">"#),
            "{out}"
        );
    }

    /// Finding 41 of the follow-up: a card's name is one link that holds its year, so one box
    /// holds both and a year that wraps wraps inside the link. An unmatched item's name is no link,
    /// and holds its year all the same.
    #[test]
    fn a_cards_name_is_one_link_that_holds_its_year() {
        let out = title_list(&[card("Alpha", None)], "/ui/library", None).into_string();
        assert!(
            out.contains(
                r#"<h3 class="name"><a href="/ui/title/m/1">Alpha <span class="year">(2010)</span></a></h3>"#
            ),
            "{out}"
        );
        let mut c = card("Bravo", None);
        c.year = None;
        let out = title_list(&[c], "/ui/library", None).into_string();
        assert!(
            out.contains(r#"<h3 class="name"><a href="/ui/title/m/1">Bravo</a></h3>"#),
            "{out}"
        );
        let mut c = card("Unknown", None);
        c.title_ref = None;
        let out = title_list(&[c], "/ui/library", None).into_string();
        assert!(
            out.contains(r#"<h3 class="name">Unknown <span class="year">(2010)</span></h3>"#),
            "{out}"
        );
    }

    /// Finding 42 of the follow-up: each card of a title has an id made from the title's key, and
    /// each of its forms comes back to it, with that id as the fragment of its way back; the list's
    /// own way back holds none. An unmatched item has no title, so no id and no form.
    #[test]
    fn a_card_has_an_id_and_its_forms_come_back_to_it() {
        let back = "/ui/library?show=mine";
        let out = title_list(&[card("Alpha", None)], back, None).into_string();
        assert!(
            out.contains(r#"<article class="card mine kept" id="card-m-1">"#),
            "{out}"
        );
        let f = forms(&out);
        assert_eq!(f.len(), 2, "{out}");
        for form in &f {
            assert!(
                form.contains(
                    r#"<input type="hidden" name="back" value="/ui/library?show=mine#card-m-1">"#
                ),
                "{form}"
            );
        }
        assert!(
            out.contains(r#"data-back="/ui/library?show=mine">"#),
            "{out}"
        );
        // A fragment the page's own way back held gives way to the card's.
        let out = title_list(&[card("Alpha", None)], "/ui/watchlist#card-m-9", None).into_string();
        assert!(
            forms(&out)
                .iter()
                .all(|f| f.contains(r#"name="back" value="/ui/watchlist#card-m-1""#)),
            "{out}"
        );
        let mut show = card("Bravo", None);
        show.title_ref = Some((MediaType::Show, 1396));
        show.on_my_list = false;
        show.kept_by_me = false;
        let out = title_list(&[show], "/ui/search?q=b", None).into_string();
        assert!(
            out.contains(r#"<article class="card" id="card-s-1396">"#),
            "{out}"
        );
        assert!(
            out.contains(r#"name="back" value="/ui/search?q=b#card-s-1396""#),
            "{out}"
        );
        let mut c = card("Unknown", None);
        c.title_ref = None;
        let out = title_list(&[c], back, None).into_string();
        assert!(!out.contains(" id="), "{out}");
    }

    fn noticed(title: (MediaType, u64), text: &str) -> TitleNotice {
        TitleNotice {
            title,
            notice: Notice::worked(text),
        }
    }

    /// Finding 42 of the follow-up: the notice of a change is drawn in the card of its title,
    /// under the card's buttons, in the markup of a notice, and in no other card; the list draws
    /// it at most once.
    #[test]
    fn the_notice_of_a_change_is_drawn_once_in_its_titles_card_under_its_buttons() {
        let alpha = card("Alpha", None);
        let mut bravo = card("Bravo", None);
        bravo.title_ref = Some((MediaType::Movie, 2));
        let notice = noticed((MediaType::Movie, 2), "Bravo is kept forever.");
        let out = title_list(
            &[alpha.clone(), bravo.clone()],
            "/ui/library",
            Some(&notice),
        )
        .into_string();
        assert_eq!(out.matches(r#"role="status""#).count(), 1, "{out}");
        let bravos = crate::ui::test_support::card_of(&out, r#"id="card-m-2""#);
        assert!(
            bravos.ends_with(
                r#"<button type="submit">Remove</button></form></div><p class="notice good" id="card-m-2" role="status">Bravo is kept forever.</p></div>"#
            ),
            "{bravos}"
        );
        // A plain notice keeps its plain markup in a card too.
        let plain = TitleNotice {
            title: (MediaType::Movie, 1),
            notice: Notice::plain("Alpha was already kept forever, so nothing changed."),
        };
        let out =
            title_list(&[alpha.clone(), bravo.clone()], "/ui/library", Some(&plain)).into_string();
        assert!(
            crate::ui::test_support::card_of(&out, r#"id="card-m-1""#).contains(
                r#"<p class="notice" id="card-m-1" role="status">Alpha was already kept forever, so nothing changed.</p>"#
            ),
            "{out}"
        );
        // A notice of a title the list has no card of is drawn nowhere in the list.
        let elsewhere = noticed((MediaType::Show, 2), "Charlie is kept forever.");
        let out = title_list(&[alpha, bravo], "/ui/library", Some(&elsewhere)).into_string();
        assert!(!out.contains("notice"), "{out}");
    }

    /// Rounds 1 and 2 of task 10: a card that carries the notice of a change gives the card's id to
    /// the notice, which the browser lands on, near the bottom of the window with as much of the
    /// card above it as fits; the card and its text then have none, and the id is on the page once.
    /// A card with no notice keeps the id on the card, and a notice under a page's heading has none.
    #[test]
    fn a_card_that_carries_a_notice_gives_the_notice_its_id() {
        let alpha = card("Alpha", None);
        let mut bravo = card("Bravo", None);
        bravo.title_ref = Some((MediaType::Movie, 2));
        let notice = noticed((MediaType::Movie, 2), "Bravo is kept forever.");
        let out = title_list(&[alpha, bravo], "/ui/library", Some(&notice)).into_string();
        assert!(
            out.contains(r#"<article class="card mine kept" id="card-m-1">"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<article class="card mine kept"><div class="poster noposter">"#),
            "{out}"
        );
        assert!(
            out.contains(r#"</div><div class="info"><h3 class="name">"#),
            "{out}"
        );
        assert!(
            out.contains(
                r#"<p class="notice good" id="card-m-2" role="status">Bravo is kept forever.</p>"#
            ),
            "{out}"
        );
        assert_eq!(out.matches(r#"id="card-m-2""#).count(), 1, "{out}");
        assert_eq!(out.matches(" id=").count(), 2, "{out}");
        assert_eq!(
            Notice::worked("Bravo is kept forever.")
                .render()
                .into_string(),
            r#"<p class="notice good" role="status">Bravo is kept forever.</p>"#
        );
    }

    /// Round 1 of task 10 (C-M1): every card whose name is a link has its poster as a link to the
    /// same page, the target that opens the title, so no card's name has to be the target itself.
    #[test]
    fn every_card_whose_name_is_a_link_has_its_poster_link_to_the_same_page() {
        let mut show = card("Bravo", Some("b.jpg"));
        show.title_ref = Some((MediaType::Show, 7));
        let mut unmatched = card("Unknown", None);
        unmatched.title_ref = None;
        let out =
            title_list(&[card("Alpha", None), show, unmatched], "/ui/library", None).into_string();
        let links = |pattern: &str| -> Vec<String> {
            regex::Regex::new(pattern)
                .unwrap()
                .captures_iter(&out)
                .map(|c| c[1].to_string())
                .collect()
        };
        let names = links(r#"<h3 class="name"><a href="([^"]+)">"#);
        let posters = links(
            r#"<div class="poster[^"]*"><a href="([^"]+)" tabindex="-1" aria-hidden="true">"#,
        );
        assert_eq!(names, ["/ui/title/m/1", "/ui/title/s/7"], "{out}");
        assert_eq!(posters, names, "{out}");
    }

    /// Finding 42 of the follow-up: a page draws the notice of a change in its title's card when
    /// it draws one, and under its heading when it does not, never both.
    #[test]
    fn a_page_draws_a_notice_in_its_titles_card_or_under_its_heading_never_both() {
        let alpha = card("Alpha", None);
        let mut unmatched = card("Unknown", None);
        unmatched.title_ref = None;
        let cards = [unmatched, alpha];
        let (top, in_card) = place_notice(
            Some(noticed((MediaType::Movie, 1), "Alpha is kept forever.")),
            &cards,
        );
        assert!(top.is_none());
        assert_eq!(in_card.map(|n| n.title), Some((MediaType::Movie, 1)));
        // A title of the other kind with the same TMDB id has no card here.
        let (top, in_card) = place_notice(
            Some(noticed((MediaType::Show, 1), "Alpha is off your list.")),
            &cards,
        );
        assert!(in_card.is_none());
        assert_eq!(
            top.map(|n| n.render().into_string()),
            Some(r#"<p class="notice good" role="status">Alpha is off your list.</p>"#.to_string())
        );
        let (top, in_card) = place_notice(None, &cards);
        assert!(top.is_none() && in_card.is_none());
    }

    /// The viewer's progress is the first line under the title's name, and what is coming of a
    /// running show the next; a card without them has neither line (finding 17).
    #[test]
    fn the_progress_is_the_first_line_under_the_name_and_what_is_coming_the_next() {
        let mut c = card("Alpha", None);
        c.progress = Some(crate::ui::model::Progress {
            stage: crate::ui::model::Stage::Continuing,
            text: "4 of 10 watched".into(),
        });
        c.coming = Some("S01E05 airs on 3 Dec 2026".into());
        let out = title_list(&[c], "/ui/watchlist", None).into_string();
        assert!(
            out.contains(
                r#"(2010)</span></a></h3><p class="progress">4 of 10 watched</p><p class="coming">S01E05 airs on 3 Dec 2026</p><p class="reason">"#
            ),
            "{out}"
        );
        let out = title_list(&[card("Alpha", None)], "/ui/watchlist", None).into_string();
        assert!(!out.contains(r#"class="progress""#), "{out}");
        assert!(!out.contains(r#"class="coming""#), "{out}");
    }

    /// Finding 6: a card's "Add to my list" asks TMDB for the title first, so its form carries
    /// the words its button shows while it waits. "Keep forever", "Stop keeping" and "Remove"
    /// wait on nothing and carry none.
    #[test]
    fn only_a_cards_add_says_what_it_waits_for() {
        let words = |c: Card| {
            crate::ui::test_support::busy_words(&title_list(&[c], "/", None).into_string())
        };
        let mut add = card("Alpha", None);
        add.on_my_list = false;
        add.kept_by_me = false;
        assert_eq!(
            words(add),
            [("/ui/list/add".to_string(), Some("Adding…".to_string()))]
        );
        assert_eq!(
            words(card("Alpha", None)),
            [
                ("/ui/list/keep".to_string(), None),
                ("/ui/list/remove".to_string(), None)
            ]
        );
    }

    /// The forms in `out`, each from its opening tag to its closing one.
    fn forms(out: &str) -> Vec<&str> {
        out.match_indices("<form")
            .map(|(at, _)| &out[at..at + out[at..].find("</form>").unwrap()])
            .collect()
    }

    #[test]
    fn a_card_carries_the_buttons_that_change_the_viewers_own_list() {
        let back = "/ui/library?show=mine";
        // Each form comes back to its card, by the card's id (finding 42 of the follow-up).
        let carries_the_title = |form: &str, media: &str| {
            for part in [
                format!(r#"<input type="hidden" name="media_type" value="{media}">"#),
                r#"<input type="hidden" name="tmdb_id" value="1">"#.to_string(),
                format!(r#"<input type="hidden" name="back" value="{back}#card-{media}-1">"#),
            ] {
                assert!(form.contains(&part), "{part} in {form}");
            }
            assert!(form.contains(r#"method="post""#), "{form}");
            assert!(!form.contains("user_id"), "{form}");
        };

        // Kept forever on the viewer's list: stop keeping it, or remove it.
        let out = title_list(&[card("Alpha", None)], back, None).into_string();
        let f = forms(&out);
        assert_eq!(f.len(), 2, "{out}");
        assert!(f[0].contains(r#"action="/ui/list/keep""#), "{}", f[0]);
        assert!(f[0].contains(r#"name="keep" value="0""#), "{}", f[0]);
        assert!(f[0].contains(">Stop keeping</button>"), "{}", f[0]);
        assert!(f[1].contains(r#"action="/ui/list/remove""#), "{}", f[1]);
        assert!(f[1].contains(">Remove</button>"), "{}", f[1]);
        for form in &f {
            carries_the_title(form, "m");
        }

        // On the viewer's list and not kept: keep it forever, or remove it.
        let mut c = card("Alpha", None);
        c.kept_by_me = false;
        c.status = CardStatus::Listed;
        let out = title_list(&[c], back, None).into_string();
        let f = forms(&out);
        assert_eq!(f.len(), 2, "{out}");
        assert!(f[0].contains(r#"name="keep" value="1""#), "{}", f[0]);
        assert!(f[0].contains(">Keep forever</button>"), "{}", f[0]);
        assert!(f[1].contains(">Remove</button>"), "{}", f[1]);

        // Not on the viewer's list, a show: add it.
        let mut c = card("Bravo", None);
        c.title_ref = Some((MediaType::Show, 1));
        c.on_my_list = false;
        c.kept_by_me = false;
        let out = title_list(&[c], back, None).into_string();
        let f = forms(&out);
        assert_eq!(f.len(), 1, "{out}");
        assert!(f[0].contains(r#"action="/ui/list/add""#), "{}", f[0]);
        assert!(f[0].contains(">Add to my list</button>"), "{}", f[0]);
        carries_the_title(f[0], "s");

        // An unmatched item has no title to list.
        let mut c = card("Unknown", None);
        c.title_ref = None;
        c.on_my_list = false;
        c.kept_by_me = false;
        assert!(forms(&title_list(&[c], back, None).into_string()).is_empty());

        // A way back that is not safe is replaced in every form.
        let out = title_list(&[card("Alpha", None)], "https://evil.example", None).into_string();
        assert!(!out.contains("evil"), "{out}");
        assert!(forms(&out)
            .iter()
            .all(|f| f.contains(r#"name="back" value="/ui/library#card-m-1""#)));
    }

    /// The tests' reader of filled buttons finds one however its class is written: after other
    /// attributes, among other classes, or with markup in its label, and no plain button.
    #[test]
    fn filled_buttons_finds_a_filled_button_however_its_class_is_written() {
        let page = r#"<button type="submit" class="wide primary" name="a">Go <b>on</b></button>
            <button class="deletes">Remove Jo</button><button type="submit">Back</button>
            <button class="primaryish">Not one</button>"#;
        assert_eq!(
            crate::ui::test_support::filled_buttons(page),
            ["Go on", "Remove Jo"]
        );
    }

    /// Finding 13: a card's buttons are plain, whatever the card, so a grid of titles has no
    /// filled button; the form a page draws as its main action has one.
    #[test]
    fn a_cards_buttons_are_plain_and_a_main_action_is_filled() {
        let mut not_mine = card("Bravo", None);
        not_mine.on_my_list = false;
        not_mine.kept_by_me = false;
        let mut mine = card("Alpha", None);
        mine.kept_by_me = false;
        let out =
            title_list(&[card("Kept", None), mine, not_mine], "/ui/library", None).into_string();
        assert!(out.contains(">Add to my list</button>"), "{out}");
        assert_eq!(
            crate::ui::test_support::filled_buttons(&out),
            Vec::<String>::new(),
            "{out}"
        );
        assert!(!out.contains("class=\"secondary\""), "{out}");
        let title = (MediaType::Movie, 1);
        let main = list_form(
            "/ui/list/add",
            &title,
            &[],
            "/ui/library",
            "Add to my list",
            true,
            Some(ADDING),
        );
        assert!(main
            .into_string()
            .contains(r#"<button class="primary" type="submit">Add to my list</button>"#));
        let other = list_form(
            "/ui/list/remove",
            &title,
            &[],
            "/ui/library",
            "Remove",
            false,
            None,
        );
        assert!(other
            .into_string()
            .contains(r#"<button type="submit">Remove</button>"#));
    }

    #[test]
    fn a_card_shows_the_lines_a_page_adds_to_it() {
        let mut c = card("Alpha", None);
        c.notes = vec!["Watched".into(), "Added by <you>".into()];
        let out = title_list(&[c], "/ui/watchlist", None).into_string();
        assert!(out.contains(r#"<p class="note">Watched</p>"#), "{out}");
        assert!(out.contains("Added by &lt;you&gt;"), "{out}");
        assert!(!out.contains("<you>"), "{out}");
    }

    #[test]
    fn the_list_returns_to_a_safe_path_only() {
        let cards = [card("Alpha", None)];
        let html = |back| title_list(&cards, back, None).into_string();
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

    /// Finding 4: who lists a title is in the card's text, the reason line, which the grid shows
    /// as the rows do. The initials are decoration: hidden from a screen reader, and with no
    /// `title`, which only a resting pointer would show.
    #[test]
    fn a_card_names_who_lists_it_in_its_text_and_its_initials_are_decoration() {
        let out = title_list(&[card("Alpha", None)], "/ui/library", None).into_string();
        assert!(
            out.contains(r#"<p class="reason">On your list and Jo's, kept forever</p>"#),
            "{out}"
        );
        assert!(
            out.contains(
                r#"<p class="who" aria-hidden="true"><span class="initial">S</span><span class="initial">J</span></p>"#
            ),
            "{out}"
        );
        assert!(!out.contains(" title="), "{out}");
        // The grid hides a copy's quality, and shows the reason line.
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(&rules, ".titles.grid .detail").declarations(),
            [("display", "none")]
        );
        for rule in outside_tokens() {
            if rule.selectors.contains(".reason") {
                assert!(!rule.body.contains("display"), "{}", rule.selectors);
            }
        }
    }

    #[test]
    fn a_title_and_a_name_are_escaped() {
        let mut c = card("<b>x</b>", Some("a.jpg"));
        c.lister_names = vec!["<i>Sam</i>".into()];
        let out = title_list(&[c], "/ui/library", None).into_string();
        assert!(!out.contains("<b>x"), "{out}");
        assert!(!out.contains("<i>Sam"), "{out}");
        assert!(out.contains("&lt;b&gt;x&lt;/b&gt;"), "{out}");
    }

    /// The poster is a second way to the title's page, for a mouse or a finger. The name stays the
    /// one link a keyboard or a screen reader meets, so the poster's is out of the tab order and
    /// hidden from the accessibility tree.
    #[test]
    fn a_card_links_its_poster_to_the_titles_page() {
        const LINK: &str = r#"<a href="/ui/title/m/1" tabindex="-1" aria-hidden="true">"#;
        let out = title_list(&[card("Alpha", Some("a.jpg"))], "/ui/library", None).into_string();
        assert!(
            out.contains(&format!(r#"<div class="poster">{LINK}<img "#)),
            "{out}"
        );
        // The plain block of a title with no poster links too, and so does the ribbon over it.
        let out = title_list(&[card("Alpha", None)], "/ui/library", None).into_string();
        assert!(
            out.contains(&format!(
                r#"<div class="poster noposter">{LINK}<span class="fallback">Alpha</span><span class="ribbon"#
            )),
            "{out}"
        );
        // An unmatched item has no page, so its poster is no link.
        let mut c = card("Unknown", Some("a.jpg"));
        c.title_ref = None;
        let out = title_list(&[c], "/ui/library", None).into_string();
        assert!(out.contains(r#"<div class="poster"><img "#), "{out}");
        assert!(!out.contains("<a "), "{out}");
    }

    /// Each rule of the stylesheet, as its selectors and its declarations.
    fn rules(css: &str) -> Vec<(String, String)> {
        css_rules(css)
            .into_iter()
            .map(|r| (r.selectors, r.body))
            .collect()
    }

    /// The reader of the stylesheet sees a rule inside an `@media` block as it sees any other, with
    /// the at-rule it sits in, and leaves the comments out (finding P-M5 of round 1).
    #[test]
    fn the_stylesheet_reader_sees_the_rules_inside_a_media_block() {
        let read: Vec<(String, String, String)> = css_rules(
            "/* a { b } */ .a { color: red; } @media (max-width: 36rem) { .b, .c { display: none; } \
             } .d { margin: 0; }",
        )
        .into_iter()
        .map(|r| (r.at, r.selectors, r.body.trim().to_string()))
        .collect();
        let want = |a: &str, s: &str, b: &str| (a.to_string(), s.to_string(), b.to_string());
        assert_eq!(
            read,
            [
                want("", ".a", "color: red;"),
                want("@media (max-width: 36rem)", ".b, .c", "display: none;"),
                want("", ".d", "margin: 0;"),
            ]
        );
    }

    /// The rules of the stylesheet outside the tokens' definitions, which are `:root`'s.
    fn outside_tokens() -> Vec<CssRule> {
        css_rules(crate::ui::APP_CSS)
            .into_iter()
            .filter(|r| r.selectors != ":root")
            .collect()
    }

    /// The custom properties `:root` defines for the light theme, or for the dark one, by name.
    fn tokens(dark: bool) -> BTreeMap<String, String> {
        css_rules(crate::ui::APP_CSS)
            .iter()
            .filter(|r| r.selectors == ":root")
            .filter(|r| r.at.contains("prefers-color-scheme: dark") == dark)
            .flat_map(|r| {
                r.declarations()
                    .into_iter()
                    .filter(|(p, _)| p.starts_with("--"))
                    .map(|(p, v)| (p.to_string(), v.to_string()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The selector lists of the rules outside `:root` that use the token `name`.
    fn using(name: &str) -> BTreeSet<String> {
        let var = format!("var({name})");
        outside_tokens()
            .iter()
            .filter(|r| r.body.contains(&var))
            .map(CssRule::selector_list)
            .collect()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// The colours CSS names, its system colours and `currentcolor`: none of them may stand in a
    /// rule outside the tokens, whatever the property.
    const NAMED_COLOURS: &str = "aliceblue antiquewhite aqua aquamarine azure beige bisque black \
        blanchedalmond blue blueviolet brown burlywood cadetblue chartreuse chocolate coral \
        cornflowerblue cornsilk crimson cyan darkblue darkcyan darkgoldenrod darkgray darkgreen \
        darkgrey darkkhaki darkmagenta darkolivegreen darkorange darkorchid darkred darksalmon \
        darkseagreen darkslateblue darkslategray darkslategrey darkturquoise darkviolet deeppink \
        deepskyblue dimgray dimgrey dodgerblue firebrick floralwhite forestgreen fuchsia gainsboro \
        ghostwhite gold goldenrod gray green greenyellow grey honeydew hotpink indianred indigo \
        ivory khaki lavender lavenderblush lawngreen lemonchiffon lightblue lightcoral lightcyan \
        lightgoldenrodyellow lightgray lightgreen lightgrey lightpink lightsalmon lightseagreen \
        lightskyblue lightslategray lightslategrey lightsteelblue lightyellow lime limegreen linen \
        magenta maroon mediumaquamarine mediumblue mediumorchid mediumpurple mediumseagreen \
        mediumslateblue mediumspringgreen mediumturquoise mediumvioletred midnightblue mintcream \
        mistyrose moccasin navajowhite navy oldlace olive olivedrab orange orangered orchid \
        palegoldenrod palegreen paleturquoise palevioletred papayawhip peachpuff peru pink plum \
        powderblue purple rebeccapurple red rosybrown royalblue saddlebrown salmon sandybrown \
        seagreen seashell sienna silver skyblue slateblue slategray slategrey snow springgreen \
        steelblue tan teal thistle tomato turquoise violet wheat white whitesmoke yellow \
        yellowgreen canvas canvastext linktext visitedtext activetext buttonface buttontext \
        buttonborder field fieldtext highlight highlighttext selecteditem selecteditemtext mark \
        marktext graytext accentcolor accentcolortext currentcolor";

    /// The colours `value` names: a hex value, a colour function, or a word of
    /// [`NAMED_COLOURS`]. A token's name inside `var()` and a quoted string are not read; the
    /// fallback after a token's name is, since it is a colour the rule may use.
    fn colours_named(value: &str) -> Vec<String> {
        let function = regex::Regex::new(
            r"(?i)#[0-9a-f]{3,8}\b|\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color|color-mix)\(",
        )
        .unwrap();
        let unread = regex::Regex::new(r#"var\(\s*--[A-Za-z0-9_-]+|"[^"]*""#).unwrap();
        let value = unread.replace_all(value, " ").to_lowercase();
        let named: BTreeSet<&str> = NAMED_COLOURS.split_whitespace().collect();
        function
            .find_iter(&value)
            .map(|m| m.as_str().to_string())
            .chain(
                value
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .filter(|word| named.contains(word))
                    .map(str::to_string),
            )
            .collect()
    }

    /// The reader of colours finds a colour in any property, by hex, function or name, and
    /// `currentcolor` too, also as the fallback of a token, and reads neither a token's name nor a
    /// quoted face.
    #[test]
    fn the_reader_of_colours_finds_one_in_any_property() {
        for value in [
            "0 1px red",
            "linear-gradient(white, var(--bg))",
            "1px solid currentColor",
            "#abc",
            "rgb(1 2 3)",
            "Canvas",
            "var(--x, red)",
            "var(--text-dim, #123456)",
            "1px solid var(--border, rgb(1 2 3))",
        ] {
            assert!(!colours_named(value).is_empty(), "{value}");
        }
        for value in [
            "var(--text-dim)",
            r#"system-ui, -apple-system, "Segoe UI", Roboto, sans-serif"#,
            "1px solid var(--border-control)",
            "transparent",
            "inline-flex",
        ] {
            assert_eq!(colours_named(value), Vec::<String>::new(), "{value}");
        }
    }

    /// Findings 15 and 19: every colour of the pages is a token, defined once for the light theme
    /// and once for the dark one as a `#rrggbb` value of the pages' own. No rule outside the tokens
    /// names a colour in any property, by hex, function or name, so a later rule cannot bring in a
    /// stray one; every other token is a radius, a space or a size; every token is used; and no
    /// value is one of the palette the pages had before, which was GitHub's.
    #[test]
    fn every_colour_is_a_token_of_the_pages_own() {
        let var = regex::Regex::new(r"var\((--[a-z0-9-]+)\)").unwrap();
        for rule in outside_tokens() {
            for (property, value) in rule.declarations() {
                assert_eq!(
                    colours_named(value),
                    Vec::<String>::new(),
                    "{} sets {property} to {value}",
                    rule.selectors
                );
            }
        }

        let (light, dark) = (tokens(false), tokens(true));
        let hex = regex::Regex::new(r"^#[0-9a-f]{6}$").unwrap();
        let colours: BTreeSet<&String> = light
            .iter()
            .filter(|(_, v)| !colours_named(v).is_empty())
            .map(|(k, _)| k)
            .collect();
        for name in light.keys().filter(|k| !colours.contains(k)) {
            assert!(
                ["--radius-", "--space-", "--size-", "--target-"]
                    .iter()
                    .any(|family| name.starts_with(family)),
                "{name} is neither a colour, a step of a scale nor a target's height"
            );
        }
        assert!(!colours.is_empty());
        assert_eq!(
            colours,
            dark.keys().collect(),
            "the dark theme redefines every colour token, and only those"
        );
        for (name, value) in light
            .iter()
            .filter(|(k, _)| colours.contains(k))
            .chain(&dark)
        {
            assert!(hex.is_match(value), "{name}: {value}");
        }
        let used: BTreeSet<&str> = var
            .captures_iter(crate::ui::APP_CSS)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        for name in light.keys().chain(dark.keys()) {
            assert!(used.contains(name.as_str()), "{name} is used nowhere");
        }
        let css = crate::ui::APP_CSS.to_lowercase();
        for old in [
            "#ffffff", "#f3f4f6", "#1f2328", "#59636e", "#d1d9e0", "#0969da", "#cf222e", "#9a6700",
            "#fff8c5", "#1a7f37", "#dafbe1", "#57606a", "#0d1117", "#161b22", "#e6edf3", "#9198a1",
            "#3d444d", "#4493f8", "#f85149", "#d29922", "#3b2e00", "#3fb950", "#0f2d1a", "#6e7681",
            "#30363d",
        ] {
            assert!(!css.contains(old), "{old} is GitHub's");
        }
    }

    /// The rule of the focus ring: every control that can have the keyboard's focus, the bar's
    /// "Menu" among them.
    const FOCUS: &str = "input:focus-visible, select:focus-visible, button:focus-visible, \
        summary:focus-visible, a:focus-visible";

    /// Finding 13: the accent marks a link, the current page and the current filter, the focus
    /// ring (a select's too, which had the browser's own), the outline of the viewer's own titles
    /// outside My watchlist, a screen's one main action, and "Fetching", and nothing else.
    #[test]
    fn the_accent_marks_only_its_own_things() {
        assert_eq!(
            using("--accent"),
            set(&[
                "a",
                ".bar nav a.current",
                FOCUS,
                "button.primary",
                ".pill.on",
                ".ribbon-fetch",
                ".titles .card.mine .poster:not(.watchlist *)",
            ])
        );
    }

    /// Round 1, C-I1: the outline of the viewer's own titles stands two pixels off the poster, so
    /// a band of the page lies between them and the line is read against the page. It is one pixel
    /// wide, so that it is not taken for the focus ring, which is two. My watchlist, where every
    /// card is the viewer's, draws none, and no other rule outlines a card's poster.
    #[test]
    fn the_viewers_own_titles_are_outlined_off_the_poster_and_not_on_their_own_list() {
        let rules = css_rules(crate::ui::APP_CSS);
        let mine = css_rule(&rules, ".titles .card.mine .poster:not(.watchlist *)");
        assert_eq!(
            mine.declarations(),
            [
                ("outline", "1px solid var(--accent)"),
                ("outline-offset", "2px")
            ]
        );
        assert!(css_rule(&rules, FOCUS)
            .body
            .contains("outline: 2px solid var(--accent)"));
        for rule in outside_tokens() {
            if rule.selectors.contains(".poster") && rule.body.contains("outline") {
                assert_eq!(rule.selectors, mine.selectors);
            }
        }
    }

    /// Round 1, C-I3: a ticked box is in ink, `--text`, and not the browser's own blue nor the
    /// accent, which a table of ticked boxes would put on a screen dozens of times. Finding 35 of
    /// the follow-up: the stylesheet draws the box, since WebKit edges its own unticked box at under
    /// 2 to 1: unticked, a control's edge on the page's colour, and ticked, ink with the tick in the
    /// page's colour, as large as the browsers' own box. A disabled box looks it, and under forced
    /// colours the browser's own box comes back. No rule sets `accent-color`, which the stylesheet's
    /// own box does not use.
    #[test]
    fn a_ticked_box_is_ink() {
        let rules = css_rules(crate::ui::APP_CSS);
        let box_rule = css_rule(&rules, r#"input[type="checkbox"]"#);
        for part in [
            ("appearance", "none"),
            ("width", "0.8125rem"),
            ("height", "0.8125rem"),
            ("border", "1px solid var(--border-control)"),
            ("border-radius", "var(--radius-mark)"),
            ("background", "var(--bg)"),
            ("flex-shrink", "0"),
        ] {
            assert!(
                box_rule.declarations().contains(&part),
                "{part:?}: {}",
                box_rule.body
            );
        }
        assert_eq!(
            css_rule(&rules, r#"input[type="checkbox"]:checked"#).declarations(),
            [
                ("border-color", "var(--text)"),
                ("background", "var(--text)")
            ]
        );
        let tick = css_rule(&rules, r#"input[type="checkbox"]:checked::before"#);
        for part in [
            ("content", r#""""#),
            ("border", "solid var(--bg)"),
            ("border-width", "0 2px 2px 0"),
        ] {
            assert!(
                tick.declarations().contains(&part),
                "{part:?}: {}",
                tick.body
            );
        }
        let disabled = css_rule(&rules, r#"input[type="checkbox"]:disabled"#);
        assert!(
            disabled
                .declarations()
                .contains(&("border-color", "var(--border)")),
            "{}",
            disabled.body
        );
        let forced: Vec<&CssRule> = rules
            .iter()
            .filter(|r| {
                r.at == "@media (forced-colors: active)"
                    && r.selector_list() == r#"input[type="checkbox"]"#
            })
            .collect();
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].declarations(), [("appearance", "auto")]);
        assert!(using("--text").contains(r#"input[type="checkbox"]:checked"#));
        assert!(!crate::ui::APP_CSS.contains("accent-color"));
    }

    /// A radio button, which the form of a mark as bad draws for each reason, is drawn by the
    /// stylesheet as a tick's box is: unchosen, a control's edge on the page's colour; chosen, an
    /// edge of ink round a dot of ink; a circle as large as a tick's box; and under forced colours
    /// the browser's own comes back.
    #[test]
    fn a_chosen_radio_button_is_ink() {
        let rules = css_rules(crate::ui::APP_CSS);
        let radio = css_rule(&rules, r#"input[type="radio"]"#);
        for part in [
            ("appearance", "none"),
            ("width", "0.8125rem"),
            ("height", "0.8125rem"),
            ("border", "1px solid var(--border-control)"),
            ("border-radius", "50%"),
            ("background", "var(--bg)"),
            ("flex-shrink", "0"),
        ] {
            assert!(
                radio.declarations().contains(&part),
                "{part:?}: {}",
                radio.body
            );
        }
        assert_eq!(
            css_rule(&rules, r#"input[type="radio"]:checked"#).declarations(),
            [("border-color", "var(--text)")]
        );
        let dot = css_rule(&rules, r#"input[type="radio"]:checked::before"#);
        for part in [
            ("content", r#""""#),
            ("border-radius", "50%"),
            ("background", "var(--text)"),
        ] {
            assert!(dot.declarations().contains(&part), "{part:?}: {}", dot.body);
        }
        let forced: Vec<&CssRule> = rules
            .iter()
            .filter(|r| {
                r.at == "@media (forced-colors: active)"
                    && r.selector_list() == r#"input[type="radio"]"#
            })
            .collect();
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].declarations(), [("appearance", "auto")]);
    }

    /// Finding 41 of the follow-up: on the Settings page after a move has finished, the form of
    /// "Dismiss" keeps from the box below it the space a section keeps from what follows it.
    #[test]
    fn the_dismiss_of_a_finished_move_keeps_a_sections_space_from_what_follows() {
        let rules = css_rules(crate::ui::APP_CSS);
        let section = css_rule(&rules, ".settings section");
        assert!(
            section
                .declarations()
                .contains(&("margin", "0 0 var(--space-5)")),
            "{}",
            section.body
        );
        assert_eq!(
            css_rule(&rules, ".settings form.dismiss").declarations(),
            [("margin", "0 0 var(--space-5)")]
        );
    }

    /// Round 1, C-I2: the controls of a row, the search box and its button, or a users row's
    /// select or password box and its button, stretch to the height of the line they share, so
    /// they line up.
    #[test]
    fn a_rows_controls_stretch_to_one_height() {
        let rules = css_rules(crate::ui::APP_CSS);
        for row in ["form.search", "form.row"] {
            let rule = css_rule(&rules, row);
            assert!(
                rule.declarations().contains(&("align-items", "stretch")),
                "{row}: {}",
                rule.body
            );
        }
    }

    /// Finding 19: each state has one colour everywhere, and each state's colour marks nothing
    /// else. The problem colour is "Not found yet" and "Cannot be fetched", a refusal, a refused
    /// field and a button that deletes; the caution colour "Leaving", setup's "No list: leaves"
    /// and a caution note; the good colour "Kept" and a notice that something worked. A ribbon
    /// that states a plain fact, "Waiting" among them, is neutral, and each ribbon's words are in
    /// the page's colour on its fill.
    #[test]
    fn each_state_has_one_colour_and_each_colour_one_meaning() {
        assert_eq!(
            using("--problem"),
            set(&[
                ".problem",
                ".ribbon-miss",
                "button.deletes",
                r#".setting-fields [aria-invalid="true"]"#,
                r#".setting-fields [aria-invalid="true"]:not(:focus-visible)"#,
                r#".setting-fields label.check:has(> [aria-invalid="true"])"#,
            ])
        );
        assert_eq!(
            using("--caution"),
            set(&[".leaves", ".ribbon-leave", ".caution"])
        );
        assert_eq!(using("--good"), set(&[".ribbon-keep", ".notice.good"]));
        let rules = css_rules(crate::ui::APP_CSS);
        let ribbon = css_rule(&rules, ".ribbon");
        assert!(
            ribbon.body.contains("background: var(--text-dim)"),
            "{}",
            ribbon.body
        );
        assert!(ribbon.body.contains("color: var(--bg)"), "{}", ribbon.body);
        for (class, token) in [
            (".ribbon-keep", "--good"),
            (".ribbon-leave", "--caution"),
            (".ribbon-miss", "--problem"),
            (".ribbon-fetch", "--accent"),
        ] {
            let rule = css_rule(&rules, class);
            assert_eq!(
                rule.declarations(),
                [("background", format!("var({token})").as_str())],
                "{class}"
            );
        }
        assert_eq!(
            css_rule(&rules, ".leaves").declarations()[0],
            ("color", "var(--caution)")
        );

        // Each status's ribbon takes its state's colour. Findings 34 and 37 of the follow-up:
        // "Cannot be fetched" shares the problem colour with "Not found yet", since both say that
        // a listed title has no copy and DMM is not getting one, and "Waiting" is a plain fact,
        // neutral, as "In a set" is.
        let on = 1_765_000_000;
        let in_a_set = CardStatus::InASet(crate::keeping::StaysWith {
            named: None,
            titles_in_set: 3,
            all_films: true,
        });
        let mut coloured = 0;
        for (status, token) in [
            (CardStatus::Kept, "--good"),
            (CardStatus::Leaving { on }, "--caution"),
            (CardStatus::Fetching, "--accent"),
            (CardStatus::NotFoundYet { again: None }, "--problem"),
            (CardStatus::NotFoundYet { again: Some(on) }, "--problem"),
            (CardStatus::CannotBeFetched, "--problem"),
            (CardStatus::Waiting, "--text-dim"),
            (in_a_set, "--text-dim"),
            (CardStatus::InAnUnsplitSet, "--text-dim"),
            (CardStatus::Unmatched, "--text-dim"),
            (CardStatus::SetAside, "--text-dim"),
            (CardStatus::NotInLibrary, "--text-dim"),
        ] {
            let (_, class) =
                super::ribbon(&status).unwrap_or_else(|| panic!("{status:?}: no ribbon"));
            let own = rules
                .iter()
                .find(|r| r.at.is_empty() && r.selector_list() == format!(".ribbon-{class}"));
            let fill = match own {
                Some(rule) => rule.declarations(),
                None => ribbon
                    .declarations()
                    .into_iter()
                    .filter(|(p, _)| *p == "background")
                    .collect(),
            };
            assert_eq!(
                fill,
                [("background", format!("var({token})").as_str())],
                "{status:?}"
            );
            coloured += 1;
        }
        assert_eq!(coloured, 12);
        assert_eq!(super::ribbon(&CardStatus::Listed), None);
    }

    /// Rule 34 of the re-match design: an item with no title leads, by its name and its poster, to
    /// its copy's page when its card carries that address, and to nothing when it does not.
    #[test]
    fn an_item_with_no_title_leads_to_its_copys_page_when_the_card_says_where() {
        let mut c = card("Home Video", None);
        c.title_ref = None;
        c.status = CardStatus::Unmatched;
        let plain = title_list(std::slice::from_ref(&c), "/ui/library", None).into_string();
        assert!(!plain.contains("<a href"), "{plain}");
        c.copy = Some("/ui/copy/abcdef0123456789".into());
        let linked = title_list(&[c], "/ui/library", None).into_string();
        assert!(
            linked.contains(r#"<h3 class="name"><a href="/ui/copy/abcdef0123456789">Home Video"#),
            "{linked}"
        );
        assert!(
            linked.contains(
                r#"<a href="/ui/copy/abcdef0123456789" tabindex="-1" aria-hidden="true">"#
            ),
            "{linked}"
        );
    }

    /// Findings 34 and 37 of the follow-up: the words of each status's ribbon, the same on a card
    /// and on the title's page. A plain listed title has none.
    #[test]
    fn each_status_has_the_words_of_its_ribbon() {
        let on = 1_765_000_000;
        for (status, words) in [
            (CardStatus::Kept, "Kept".to_string()),
            (
                CardStatus::Leaving { on },
                format!("Leaving {}", short_date(on)),
            ),
            (CardStatus::Waiting, "Waiting".to_string()),
            (CardStatus::Fetching, "Fetching".to_string()),
            (
                CardStatus::NotFoundYet { again: Some(on) },
                "Not found yet".to_string(),
            ),
            (CardStatus::CannotBeFetched, "Cannot be fetched".to_string()),
            (
                CardStatus::InASet(crate::keeping::StaysWith {
                    named: None,
                    titles_in_set: 3,
                    all_films: true,
                }),
                "In a set".to_string(),
            ),
            (CardStatus::InAnUnsplitSet, "In a set".to_string()),
            (CardStatus::Unmatched, "Unmatched".to_string()),
            (CardStatus::SetAside, "Set aside".to_string()),
            (CardStatus::NotInLibrary, "Not in the library".to_string()),
        ] {
            assert_eq!(
                ribbon(&status).map(|(text, _)| text),
                Some(words.clone()),
                "{status:?}"
            );
            let mut c = card("Alpha", None);
            c.status = status;
            let out = title_list(&[c], "/ui/library", None).into_string();
            assert!(out.contains(&format!(">{words}</span>")), "{out}");
            wording::assert_wording(&out);
        }
    }

    /// Finding 2: the edge of a control, a text box, a select, a plain button, the view switch or
    /// a filter, has a token of its own, which reaches 3 to 1 where the faint border of a table
    /// rule or a box does not.
    #[test]
    fn a_controls_edge_has_a_token_of_its_own() {
        // Finding 35 and 36 of the follow-up: a tick's box, which the stylesheet draws, and the
        // bar's "Menu" take a control's edge too, and so do the box of a number, the season and
        // episode of a show's releases, the "How it scored" that opens under a release, and the
        // radio buttons of a mark as bad.
        assert_eq!(
            using("--border-control"),
            set(&[
                r#"input[type="text"], input[type="password"], input[type="search"], input[type="number"], select"#,
                r#"input[type="checkbox"]"#,
                r#"input[type="radio"]"#,
                "button",
                ".bar summary",
                ".releases summary",
                ".view-switch button",
                ".pill",
            ])
        );
        for faint in ["table.list th", "table.list td", ".box", ".notice", ".left"] {
            let rules = css_rules(crate::ui::APP_CSS);
            assert!(
                css_rule(&rules, faint).body.contains("var(--border)"),
                "{faint}"
            );
        }
    }

    /// Finding 13: a button is plain unless it is a screen's main action (`primary`, in the
    /// accent) or confirms something that deletes (`deletes`, in the problem colour), and a
    /// filled button's words are in the page's colour.
    #[test]
    fn a_button_is_plain_unless_it_is_the_main_action() {
        let rules = css_rules(crate::ui::APP_CSS);
        let plain = css_rule(&rules, "button");
        for part in [
            "background: var(--bg)",
            "color: var(--text)",
            "border: 1px solid var(--border-control)",
        ] {
            assert!(plain.body.contains(part), "{part}: {}", plain.body);
        }
        for (class, token) in [
            ("button.primary", "--accent"),
            ("button.deletes", "--problem"),
        ] {
            let rule = css_rule(&rules, class);
            assert_eq!(
                rule.declarations(),
                [
                    ("background", format!("var({token})").as_str()),
                    ("border-color", format!("var({token})").as_str()),
                    ("color", "var(--bg)"),
                ],
                "{class}"
            );
        }
        // No other rule fills a button.
        for rule in outside_tokens() {
            if rule.selectors.contains("button")
                && !["button.primary", "button.deletes"].contains(&rule.selectors.as_str())
            {
                for (property, value) in rule.declarations() {
                    if property == "background" || property.starts_with("background-") {
                        assert!(
                            ["var(--bg)", "transparent", "var(--bg-bar)"].contains(&value),
                            "{}: {value}",
                            rule.selectors
                        );
                    }
                }
            }
        }
    }

    /// Finding 20: three corner radii, 4 pixels for a mark, 6 for a control and 8 for a box, a
    /// card and a poster; a full pill only for a filter, and a circle only for a person's initial
    /// and for a radio button and its dot, which every device draws round.
    #[test]
    fn the_stylesheet_has_three_radii_a_pill_and_a_circle() {
        let light = tokens(false);
        for (name, value) in [
            ("--radius-mark", "4px"),
            ("--radius-control", "6px"),
            ("--radius-box", "8px"),
            ("--radius-pill", "999px"),
        ] {
            assert_eq!(light.get(name).map(String::as_str), Some(value), "{name}");
        }
        let radii: Vec<&String> = light.keys().filter(|k| k.starts_with("--radius")).collect();
        assert_eq!(radii.len(), 4, "{radii:?}");
        let allowed = [
            "0",
            "50%",
            "var(--radius-mark)",
            "var(--radius-control)",
            "var(--radius-box)",
            "var(--radius-pill)",
        ];
        for rule in outside_tokens() {
            for (property, value) in rule.declarations() {
                if !property.contains("radius") {
                    continue;
                }
                for word in value.split_whitespace() {
                    assert!(allowed.contains(&word), "{}: {value}", rule.selectors);
                }
                if value.contains("--radius-pill") {
                    assert_eq!(rule.selectors, ".pill");
                }
                if value.contains("50%") {
                    assert!(
                        [
                            ".initial",
                            r#"input[type="radio"]"#,
                            r#"input[type="radio"]:checked::before"#,
                        ]
                        .contains(&rule.selectors.as_str()),
                        "{}",
                        rule.selectors
                    );
                }
            }
        }
        let rules = css_rules(crate::ui::APP_CSS);
        assert!(
            css_rule(&rules, ".signin")
                .body
                .contains("border-radius: var(--radius-box)"),
            "the sign-in card is a box"
        );
    }

    /// Finding 20: one spacing scale, in rem, as custom properties. Every margin, padding, gap and
    /// inset outside the tokens is a step of it, `0` or `auto`.
    #[test]
    fn the_stylesheet_spaces_by_one_scale() {
        let light = tokens(false);
        let steps = [
            "0.25rem", "0.5rem", "0.75rem", "1rem", "1.5rem", "2rem", "3rem",
        ];
        let mut names = Vec::new();
        for (i, step) in steps.iter().enumerate() {
            let name = format!("--space-{}", i + 1);
            assert_eq!(light.get(&name).map(String::as_str), Some(*step), "{name}");
            names.push(format!("var({name})"));
        }
        assert_eq!(
            light.keys().filter(|k| k.starts_with("--space")).count(),
            steps.len()
        );
        let spacing = |p: &str| {
            p.starts_with("margin")
                || p.starts_with("scroll-margin")
                || p.starts_with("padding")
                || p.ends_with("gap")
                || ["top", "right", "bottom", "left", "inset"].contains(&p)
        };
        for rule in outside_tokens() {
            for (property, value) in rule.declarations() {
                if !spacing(property) {
                    continue;
                }
                // The one scroll margin off the scale, pinned exactly: a notice in a card stands
                // the room it needs above the window's bottom (round 2 of task 10).
                if rule.selectors == ".titles .notice" && property == "scroll-margin-top" {
                    let room = if rule.at == LOW_WINDOW {
                        NOTICE_LOW_ROOM
                    } else {
                        NOTICE_ROOM
                    };
                    assert!(
                        rule.at.is_empty() || rule.at == LOW_WINDOW,
                        "{} sets {property} in {}",
                        rule.selectors,
                        rule.at
                    );
                    assert!(
                        [room.0, room.1].contains(&value),
                        "{} sets {property} to {value}",
                        rule.selectors
                    );
                    continue;
                }
                for word in value.split_whitespace() {
                    assert!(
                        word == "0" || word == "auto" || names.iter().any(|n| n == word),
                        "{} sets {property} to {value}",
                        rule.selectors
                    );
                }
            }
        }
    }

    /// Finding 20: one type scale, as custom properties, none under 12 pixels (0.75rem), and two
    /// weights, 400 and 600. Every font size outside the tokens is a step of the scale.
    #[test]
    fn the_stylesheet_sizes_text_by_one_scale() {
        let light = tokens(false);
        let sizes: Vec<(&String, &String)> = light
            .iter()
            .filter(|(k, _)| k.starts_with("--size"))
            .collect();
        assert!(!sizes.is_empty());
        for (name, value) in &sizes {
            let rem: f64 = value
                .strip_suffix("rem")
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{name}: {value}"));
            assert!(rem >= 0.75, "{name} is under 12 pixels: {value}");
        }
        for rule in outside_tokens() {
            for (property, value) in rule.declarations() {
                // A form control takes the face and the size of the text around it.
                if property == "font" {
                    assert_eq!(
                        value, "inherit",
                        "{}: the shorthand hides a size",
                        rule.selectors
                    );
                }
                if property == "font-size" {
                    assert!(
                        sizes
                            .iter()
                            .any(|(name, _)| value == format!("var({name})")),
                        "{}: {value}",
                        rule.selectors
                    );
                }
                if property == "font-weight" {
                    assert!(
                        ["400", "600"].contains(&value),
                        "{}: {value}",
                        rule.selectors
                    );
                }
            }
        }
    }

    /// What can be pressed, as the stylesheet lists it for its least height: a button, a text box,
    /// a select, a navigation link, a filter, the label of a tick in a table or among a setting's
    /// fields, the label of a radio button, each link that stands alone, outside a sentence, and
    /// the "How it scored" that opens under a release.
    /// A card's name is not among them: its poster, a link to the same page and far larger, is the
    /// target that opens the title (round 1 of task 10, C-M1).
    const PRESSED: &str = "button, input[type=\"text\"], input[type=\"password\"], \
        input[type=\"search\"], input[type=\"number\"], select, .bar nav a, .bar summary, .pill, \
        label.cell, label.choice, .setting-fields label.check, footer a, table.list td > a, \
        .actions > a, \
        p.alone > a, .picks li > a, .holds li > a, .availability > a, .trailer > a, \
        .collections h3 > a, .about-page section > a, .releases summary";

    /// The screens that take the larger targets: a narrow one, or one pressed with a finger.
    const THUMB: &str = "@media (pointer: coarse), (max-width: 40rem)";

    /// Finding 3: everything that can be pressed is at least 32 pixels high with a mouse on a wide
    /// screen, and 44 on a narrow screen or under a finger, two tokens of their own. The size comes
    /// from a least height, which only those two tokens give, and from padding, never from larger
    /// text. Two buttons on one card or in one line of a box are 8 pixels apart, and so are the rows
    /// of the bar, should a long name make it wrap.
    #[test]
    fn everything_that_can_be_pressed_is_32_pixels_high_and_44_for_a_thumb() {
        let light = tokens(false);
        assert_eq!(
            light.get("--target-mouse").map(String::as_str),
            Some("2rem")
        );
        assert_eq!(
            light.get("--target-thumb").map(String::as_str),
            Some("2.75rem")
        );
        let rules = css_rules(crate::ui::APP_CSS);
        let one = |at: &str| -> Vec<&CssRule> {
            rules
                .iter()
                .filter(|r| r.at == at && r.selector_list() == PRESSED)
                .collect()
        };
        let mouse = one("");
        assert_eq!(mouse.len(), 1, "{PRESSED}");
        assert_eq!(
            mouse[0].declarations(),
            [("min-height", "var(--target-mouse)")]
        );
        let thumb = one(THUMB);
        assert_eq!(thumb.len(), 1, "{PRESSED} in {THUMB}");
        assert_eq!(
            thumb[0].declarations(),
            [("min-height", "var(--target-thumb)")]
        );
        // Every other least height is the page's own, the window's.
        for rule in outside_tokens() {
            for (property, value) in rule.declarations() {
                if property == "min-height" && rule.selectors != "body" {
                    assert!(
                        ["var(--target-mouse)", "var(--target-thumb)"].contains(&value),
                        "{} sets {property} to {value}",
                        rule.selectors
                    );
                }
            }
        }
        // A link is drawn inline, which a least height does not reach, so each link that stands
        // alone is a box of its own, its words in the middle.
        for link in PRESSED
            .split(", ")
            .filter(|s| s.ends_with(" a") || s == &".pill")
        {
            let rule = rules
                .iter()
                .find(|r| r.at.is_empty() && r.selects(link) && r.body.contains("display"))
                .unwrap_or_else(|| panic!("{link} has no display of its own"));
            assert!(
                rule.declarations().contains(&("display", "inline-flex"))
                    && rule.declarations().contains(&("align-items", "center")),
                "{link}: {}",
                rule.body
            );
        }
        for (apart, gap) in [
            (".titles .buttons", "var(--space-2)"),
            (".box li", "var(--space-2)"),
            (".box .add-for", "var(--space-2)"),
            (".bar nav", "var(--space-2) var(--space-4)"),
        ] {
            assert!(
                css_rule(&rules, apart)
                    .declarations()
                    .contains(&("gap", gap)),
                "{apart}"
            );
        }
        // "Menu" is a box of its own, its words in the middle, which a least height reaches.
        let menu = css_rule(&rules, ".bar summary");
        assert!(
            menu.declarations().contains(&("display", "flex"))
                && menu.declarations().contains(&("align-items", "center")),
            "{}",
            menu.body
        );
    }

    /// Findings 36 and 43 of the follow-up. Above 48 rem the bar is one row: DMM's name, the pages,
    /// the person's name and Sign out, and no "Menu", the group's controls standing in the row.
    /// Up to 48 rem, the tables' breakpoint, since an admin's full row wrapped on a desktop window
    /// just over 40 rem, DMM's name goes to the footer, the pages stand 12 pixels apart, and the
    /// group is a column of lines 8 pixels apart that shows only while "Menu" is open, by the `~`
    /// combinator after the `details`, with no script, `:has()` or `::details-content`. The size of
    /// a target keeps its own breakpoint.
    #[test]
    fn the_bar_is_one_row_and_holds_the_rest_behind_menu_up_to_48_rem() {
        let rules = css_rules(crate::ui::APP_CSS);
        let narrow = "@media (max-width: 48rem)";
        let at = |at: &str, selector: &str| -> Vec<(String, String)> {
            rules
                .iter()
                .filter(|r| r.at == at && r.selector_list() == selector)
                .flat_map(|r| {
                    r.declarations()
                        .into_iter()
                        .map(|(p, v)| (p.to_string(), v.to_string()))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let pair = |p: &str, v: &str| (p.to_string(), v.to_string());
        assert_eq!(at("", ".bar .menu"), [pair("display", "none")]);
        assert_eq!(at("", ".bar .rest"), [pair("display", "contents")]);
        assert_eq!(at("", "footer .dmm"), [pair("display", "none")]);
        assert_eq!(at(narrow, ".bar .dmm"), [pair("display", "none")]);
        assert_eq!(at(narrow, "footer .dmm"), [pair("display", "block")]);
        assert_eq!(
            at(narrow, ".bar nav"),
            [pair("gap", "var(--space-2) var(--space-3)")]
        );
        assert!(at(narrow, ".bar .menu").contains(&pair("display", "block")));
        // Fix round 1 of task 11: DMM's name stands 2 rem from the first link, where the links
        // stand 1 rem apart (F-M8); and in the open group a name of one long word breaks rather
        // than push the page sideways (F-M3).
        assert!(at("", ".bar").contains(&pair("gap", "var(--space-2) var(--space-6)")));
        assert_eq!(
            at("", ".bar .who span"),
            [pair("min-width", "0"), pair("overflow-wrap", "anywhere")]
        );
        assert!(at(narrow, ".bar .who").contains(&pair("max-width", "100%")));
        let rest = at(narrow, ".bar .rest");
        for part in [
            pair("display", "none"),
            pair("flex-direction", "column"),
            pair("gap", "var(--space-2)"),
        ] {
            assert!(rest.contains(&part), "{part:?}: {rest:?}");
        }
        assert_eq!(
            at(narrow, ".bar .menu[open] ~ .rest"),
            [pair("display", "flex")]
        );
        for rule in rules.iter().filter(|r| r.selectors.contains(".bar")) {
            assert!(
                !rule.selectors.contains(":has(") && !rule.selectors.contains("::details-content"),
                "{}",
                rule.selectors
            );
        }
        // The name is plain text in the strong weight.
        assert!(css_rule(&rules, ".dmm")
            .declarations()
            .contains(&("font-weight", "600")));
    }

    /// Finding 41 of the follow-up, round 1 (C-M1): the poster is the target that opens a title,
    /// so a card's name is a link of its own words' height and width, the year inside it, with no
    /// least height under a finger or with a mouse; an unmatched item's name is set the same way,
    /// so the names of one row start on one line. The space under a name is a step of the scale,
    /// the name's own, so it is the same whether the name wraps or not. In the rows, the small
    /// poster starts at the top of the row's text (task 9's last review).
    #[test]
    fn a_cards_name_is_a_link_as_high_as_its_words_and_its_poster_is_the_target() {
        let rules = css_rules(crate::ui::APP_CSS);
        for rule in &rules {
            if rule.selects(".titles .name a") || rule.selects(".titles .name") {
                for (property, value) in rule.declarations() {
                    assert!(
                        !["min-height", "height", "align-items"].contains(&property)
                            && value != "inline-flex",
                        "{} sets {property} to {value}",
                        rule.selectors
                    );
                }
            }
        }
        assert_eq!(
            css_rule(&rules, ".titles .name a").declarations(),
            [
                ("display", "inline"),
                ("color", "inherit"),
                ("text-decoration", "none")
            ]
        );
        let name = css_rule(&rules, ".titles .name");
        assert!(
            name.declarations()
                .contains(&("margin", "0 0 var(--space-1)")),
            "{}",
            name.body
        );
        // The step under the name is the name's, so the progress line adds none of its own.
        assert_eq!(
            css_rule(&rules, ".titles .progress").declarations(),
            [("margin", "0"), ("font-size", "var(--size-small)")]
        );
        let rows = css_rule(&rules, ".titles.rows .card");
        assert!(
            rows.declarations().contains(&("align-items", "start")),
            "{}",
            rows.body
        );
    }

    /// Finding 42 of the follow-up: a card the browser lands on stands a step of the spacing scale
    /// below the window's edge. The notice drawn in a card is a notice, in the card's small text,
    /// with spaces of the scale and no colour of its own; when the browser lands on it (round 2 of
    /// task 10), it stands the room the tallest notice needs above the window's bottom, so that as
    /// much of its card as fits is above it: `100svh` less that room, after `100vh` less it for a
    /// browser that does not know `svh`.
    #[test]
    fn a_card_lands_a_step_below_the_window_and_its_notice_near_the_bottom() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(&rules, ".titles .card").declarations(),
            [
                ("position", "relative"),
                ("scroll-margin-top", "var(--space-4)")
            ]
        );
        assert!(!rules
            .iter()
            .any(|r| r.selects(".titles .info") && r.body.contains("scroll-margin")));
        assert_eq!(
            css_rule(&rules, ".titles .notice").declarations(),
            [
                ("margin", "var(--space-2) 0 0"),
                ("padding", "var(--space-1) var(--space-2)"),
                ("font-size", "var(--size-small)"),
                ("scroll-margin-top", NOTICE_ROOM.0),
                ("scroll-margin-top", NOTICE_ROOM.1),
            ]
        );
        // On a low window, such as a phone held sideways, the notice takes a smaller room, in the
        // same two declarations, so that the card's name, its buttons and the notice are in view.
        let low: Vec<&CssRule> = rules
            .iter()
            .filter(|r| r.at == LOW_WINDOW && r.selector_list() == ".titles .notice")
            .collect();
        assert_eq!(low.len(), 1, "{LOW_WINDOW}");
        assert_eq!(
            low[0].declarations(),
            [
                ("scroll-margin-top", NOTICE_LOW_ROOM.0),
                ("scroll-margin-top", NOTICE_LOW_ROOM.1),
            ]
        );
    }

    /// Round 2 of task 10: the scroll margin of a notice in a card, the one margin off the spacing
    /// scale: the window's height less the room the tallest notice a card can carry needs in the
    /// narrowest card, which the browser suite measures (`cards.spec.js`).
    const NOTICE_ROOM: (&str, &str) = ("calc(100vh - 14rem)", "calc(100svh - 14rem)");

    /// The same margin on a low window ([`LOW_WINDOW`]), where 14 rem would leave the card's name
    /// above the window: the window's height less a smaller room (the carry-over of task 10's last
    /// review).
    const NOTICE_LOW_ROOM: (&str, &str) = ("calc(100vh - 6rem)", "calc(100svh - 6rem)");

    /// A window no higher than 30 rem, such as a phone held sideways.
    const LOW_WINDOW: &str = "@media (max-height: 30rem)";

    /// Finding 9: a refused field shows its mark, an edge and a one-pixel outline in the problem
    /// colour, but the outline gives way to the focus ring when the field has the keyboard's
    /// focus, so the ring is the one every control shows. No other rule draws an outline.
    #[test]
    fn a_refused_field_with_the_keyboards_focus_shows_the_focus_ring() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(&rules, r#".setting-fields [aria-invalid="true"]"#).declarations(),
            [("border-color", "var(--problem)")]
        );
        assert_eq!(
            css_rule(
                &rules,
                r#".setting-fields [aria-invalid="true"]:not(:focus-visible)"#
            )
            .declarations(),
            [("outline", "1px solid var(--problem)")]
        );
        for rule in outside_tokens() {
            if rule.body.contains("outline") {
                assert!(
                    [
                        FOCUS,
                        ".titles .card.mine .poster:not(.watchlist *)",
                        r#".setting-fields [aria-invalid="true"]:not(:focus-visible)"#,
                    ]
                    .contains(&rule.selector_list().as_str()),
                    "{}",
                    rule.selectors
                );
            }
        }
    }

    /// Finding 22: the rules of a settings field (its width, its "Set" badge, its caution note and
    /// its mark when refused) hang off `setting-fields`, the class that wraps the fields of a group
    /// on the Settings page and on setup's connections and settings screens alike, and off no class
    /// of the Settings page alone. A note of caution has its colour wherever it stands.
    #[test]
    fn a_settings_field_has_its_rules_wherever_it_is_drawn() {
        let field =
            regex::Regex::new(r#"\.(field|state|tick)\b|label\.check|aria-invalid"#).unwrap();
        for rule in outside_tokens() {
            for selector in rule.selectors.split(',').map(str::trim) {
                if field.is_match(selector) {
                    assert!(selector.starts_with(".setting-fields"), "{selector}");
                }
            }
        }
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(
                &rules,
                r#".setting-fields .field input[type="text"], .setting-fields .field input[type="password"], .setting-fields .field select"#
            )
            .declarations(),
            [("max-width", "20rem")]
        );
        assert!(css_rule(&rules, ".setting-fields .state")
            .declarations()
            .contains(&("border", "1px solid var(--border)")));
        assert!(css_rule(&rules, ".caution")
            .declarations()
            .contains(&("color", "var(--caution)")));
    }

    /// Round 1, K-M6: the label of a refused switch or tick is in the problem colour, with the
    /// keyboard's focus or without it. Since the stylesheet draws the box (finding 35 of the
    /// follow-up), the box is edged in the problem colour too, as a refused text box is (fix round
    /// 1 of task 11): no rule takes the refused field's edge away from a box.
    #[test]
    fn a_refused_ticks_label_is_in_the_problem_colour() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(
                &rules,
                r#".setting-fields label.check:has(> [aria-invalid="true"])"#
            )
            .declarations(),
            [("color", "var(--problem)")]
        );
        for rule in &rules {
            for selector in rule.selectors.split(',').map(str::trim) {
                assert!(
                    !(selector.contains("checkbox") && selector.contains("aria-invalid")),
                    "{selector}"
                );
            }
        }
    }

    /// Round 1, K-M9: a switch's box stands level with the first line of its label, also when the
    /// label wraps; under a thumb a one-line label sits in the middle of its 44 pixels, and with a
    /// mouse near it. On setup's screens, which draw no box round a group, the fields are as wide
    /// as a section of the Settings page, so a hint's lines are about as long as there: 704 pixels
    /// against the section's 670 inside its padding.
    #[test]
    fn a_switchs_box_is_level_with_its_first_line_and_setups_fields_keep_the_settings_width() {
        let rules = css_rules(crate::ui::APP_CSS);
        let check = css_rule(&rules, ".setting-fields label.check");
        assert!(
            check
                .declarations()
                .contains(&("align-items", "flex-start")),
            "{}",
            check.body
        );
        assert!(
            check
                .declarations()
                .contains(&("padding", "var(--space-1) 0")),
            "{}",
            check.body
        );
        assert_eq!(
            css_rule(&rules, ".setting-fields label.check input").declarations(),
            [("margin-top", "var(--space-1)")]
        );
        let thumb: Vec<&CssRule> = rules
            .iter()
            .filter(|r| r.at == THUMB && r.selector_list() == ".setting-fields label.check")
            .collect();
        assert_eq!(thumb.len(), 1);
        assert_eq!(thumb[0].declarations(), [("padding", "var(--space-3) 0")]);
        let settings = css_rule(&rules, ".settings section");
        assert!(settings.declarations().contains(&("max-width", "44rem")));
        assert!(css_rule(&rules, ".setup .setting-fields")
            .declarations()
            .contains(&("max-width", "44rem")));
    }

    /// Round 1, K-M7: under a thumb a filter's side padding is a step larger, so that the
    /// shortest, "All", is at least as wide as it is high and stays a pill, not a circle, which
    /// the pages keep for an initial.
    #[test]
    fn under_a_thumb_a_filter_is_wider_than_it_is_high() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert!(css_rule(&rules, ".pill")
            .declarations()
            .contains(&("padding", "var(--space-1) var(--space-3)")));
        let thumb: Vec<&CssRule> = rules
            .iter()
            .filter(|r| r.at == THUMB && r.selector_list() == ".pill")
            .collect();
        assert_eq!(thumb.len(), 1);
        assert_eq!(
            thumb[0].declarations(),
            [("padding", "var(--space-1) var(--space-4)")]
        );
    }

    /// Round 2: `DESIGN.md` says nothing has a shadow, a gradient or a glow, and the stylesheet
    /// holds none: no rule sets a shadow, a drop shadow or a blur, and no value draws a gradient of
    /// any kind, not even one of a single colour, which axe cannot read text over.
    #[test]
    fn the_stylesheet_has_no_gradient_and_no_shadow() {
        let gradient = regex::Regex::new(r"(?i)gradient\(").unwrap();
        for rule in outside_tokens() {
            for (property, value) in rule.declarations() {
                assert!(
                    !property.ends_with("shadow"),
                    "{} sets {property}",
                    rule.selectors
                );
                assert!(
                    !(property.contains("filter")
                        && (value.contains("shadow") || value.contains("blur"))),
                    "{} sets {property} to {value}",
                    rule.selectors
                );
                assert!(
                    !gradient.is_match(value),
                    "{} sets {property} to {value}",
                    rule.selectors
                );
            }
        }
        assert!(!gradient.is_match(crate::ui::APP_CSS));
    }

    /// Setup's settings screen names variables in `code`, and the users page gives the webhook's
    /// address in it; it takes a step of the type scale like any other text, not the browser's own
    /// size.
    #[test]
    fn code_is_on_the_type_scale() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(&rules, "code").declarations(),
            [("font-size", "var(--size-small)")]
        );
    }

    /// Round 2, finding 11: `.scroll` is a plain wrapper, a net for a table wider than anyone
    /// foresaw, with nothing drawn on it. No table needs it at the widths the suite measures: a
    /// table of users or of titles (`stack`) is drawn as blocks under 48 rem, above the widest of
    /// them, the users table with its Jellyfin column, and the blocks' rules sit in that one query.
    #[test]
    fn a_table_that_could_scroll_is_drawn_as_blocks_up_to_the_width_at_which_it_fits() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert_eq!(
            css_rule(&rules, ".scroll").declarations(),
            [("overflow-x", "auto")]
        );
        let blocks: Vec<&CssRule> = rules
            .iter()
            .filter(|r| r.selectors.contains("table.stack"))
            .collect();
        assert!(!blocks.is_empty());
        for rule in blocks {
            assert_eq!(rule.at, "@media (max-width: 48rem)", "{}", rule.selectors);
        }
    }

    /// The viewer's progress is the card's main fact: in the text colour, where the lines of
    /// bookkeeping are dimmed, and shown in the grid as in the rows (finding 17).
    #[test]
    fn the_progress_line_is_in_the_text_colour_and_shows_in_both_views() {
        let css = crate::ui::APP_CSS;
        let rules = rules(css);
        let rule = |selector: &str| {
            rules
                .iter()
                .find(|(s, _)| s.split(',').any(|s| s.trim() == selector))
                .map(|(_, body)| body.as_str())
                .unwrap_or_else(|| panic!("no rule for {selector}"))
        };
        assert!(!rule(".titles .progress").contains("color"));
        for bookkeeping in [".titles .reason", ".titles .coming", ".titles .note"] {
            assert!(
                rule(bookkeeping).contains("color: var(--text-dim)"),
                "{bookkeeping}"
            );
        }
        for (selectors, body) in &rules {
            if body.contains("display: none") || body.contains("color: var(--text-dim)") {
                assert!(!selectors.contains(".progress"), "{selectors}");
            }
        }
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
            let out = title_list(&[card("Alpha", Some(bad))], "/ui/library", None).into_string();
            assert!(!out.contains("<img"), "{bad}: {out}");
            assert!(out.contains("poster noposter"), "{bad}: {out}");
        }
    }
}
