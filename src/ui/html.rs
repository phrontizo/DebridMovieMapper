//! The frame every UI page shares: the head, the navigation bar and the footer, which links to
//! the About page.

use crate::ui::http::{media_code, safe_back};
use crate::ui::model::{is_poster_file, short_date, Card, CardStatus};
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

/// A whole page around `body`. With a signed-in `user`, the page opens with the navigation, the
/// user's own watchlist first and then the library (Users, Finished titles and Settings for an
/// admin only), the user's name and a sign-out button. Every value is escaped by `maud`. The page
/// links the stylesheet and the script of its own build, by the fingerprint of their content
/// (`ui::app_css_href`).
pub(crate) fn layout(title: &str, user: Option<&UserRecord>, active: Nav, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) }
                link rel="stylesheet" href=(crate::ui::app_css_href());
                script src=(crate::ui::app_js_href()) defer {}
            }
            body {
                @if let Some(user) = user {
                    header.bar {
                        nav aria-label="Main" {
                            (nav_link("/ui/watchlist", "My watchlist", active == Nav::Watchlist))
                            (nav_link("/ui/library", "Library", active == Nav::Library))
                            (nav_link("/ui/search", "Search", active == Nav::Search))
                            @if user.role == Role::Admin {
                                (nav_link("/ui/users", "Users", active == Nav::Users))
                                (nav_link("/ui/finished", "Finished titles", active == Nav::Finished))
                                (nav_link("/ui/settings", "Settings", active == Nav::Settings))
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
                // The credits TMDB's terms ask for are on the About page.
                footer { p { a href="/ui/about" { "About" } } }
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

/// The path of a title's page.
pub(crate) fn title_path(title: &(MediaType, u64)) -> String {
    format!("/ui/title/{}/{}", media_code(&title.0), title.1)
}

/// A form that posts one change of a list for `title` to `action` (one of the `/ui/list/`
/// routes), carrying the title, the `extra` fields (a `keep`, or the `user_id` of the list an admin
/// changes), and `back` as the way back. `back` must already have passed `safe_back`.
pub(crate) fn list_form(
    action: &str,
    title: &(MediaType, u64),
    extra: &[(&str, &str)],
    back: &str,
    label: &str,
    primary: bool,
) -> Markup {
    html! {
        form.inline method="post" action=(action) {
            input type="hidden" name="media_type" value=(media_code(&title.0));
            input type="hidden" name="tmdb_id" value=(title.1);
            @for (name, value) in extra {
                input type="hidden" name=(name) value=(value);
            }
            input type="hidden" name="back" value=(back);
            @if primary {
                button type="submit" { (label) }
            } @else {
                button.secondary type="submit" { (label) }
            }
        }
    }
}

/// The buttons that change the viewer's own list for a card's title: "Add to my list" for a title
/// they do not list, else "Keep forever" or "Stop keeping", and "Remove". An unmatched item has
/// none.
fn card_buttons(card: &Card, back: &str) -> Markup {
    let Some(title) = &card.title_ref else {
        return html! {};
    };
    html! {
        div.buttons {
            @if !card.on_my_list {
                (list_form("/ui/list/add", title, &[], back, "Add to my list", true))
            } @else {
                @if card.kept_by_me {
                    (list_form("/ui/list/keep", title, &[("keep", "0")], back, "Stop keeping", false))
                } @else {
                    (list_form("/ui/list/keep", title, &[("keep", "1")], back, "Keep forever", false))
                }
                (list_form("/ui/list/remove", title, &[], back, "Remove", false))
            }
        }
    }
}

fn card_markup(card: &Card, back: &str) -> Markup {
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
        @if let Some((text, class)) = ribbon(&card.status) {
            span class=(format!("ribbon ribbon-{class}")) { (text) }
        }
    };
    html! {
        article class=(class) {
            div class=(poster_class) {
                // The poster leads to the title's page as the name does. The name is the link a
                // keyboard and a screen reader get, so this one is kept out of their way.
                @if let Some(title) = &card.title_ref {
                    a href=(title_path(title)) tabindex="-1" aria-hidden="true" { (picture) }
                } @else {
                    (picture)
                }
            }
            div.info {
                h3.name {
                    @if let Some(title) = &card.title_ref {
                        a href=(title_path(title)) { (card.title) }
                    } @else {
                        (card.title)
                    }
                    @if let Some(year) = &card.year {
                        " " span.year { "(" (year) ")" }
                    }
                }
                // The viewer's progress is the card's main fact, so it comes first; then what is
                // coming of a running show.
                @if let Some(progress) = &card.progress {
                    p.progress { (progress.text) }
                }
                @if let Some(coming) = &card.coming {
                    p.coming { (coming) }
                }
                p.reason { (card.reason) }
                @if let Some(detail) = &card.detail {
                    p.detail { (detail) }
                }
                @for note in &card.notes {
                    p.note { (note) }
                }
                @if !card.lister_names.is_empty() {
                    p.who {
                        @for name in &card.lister_names {
                            span.initial title=(name) { (initial(name)) }
                        }
                    }
                }
                (card_buttons(card, back))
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
/// `back` is where each card's buttons return to; it is kept only when it is a path on this site.
pub(crate) fn title_list(cards: &[Card], back: &str) -> Markup {
    let back = safe_back(Some(back), "/ui/library");
    html! {
        div class="titles grid" data-back=(back) {
            @for card in cards {
                (card_markup(card, back))
            }
        }
    }
}

/// The words the pages keep to (`DESIGN.md`, Wording), checked in what a person reads of a page.
/// A page's tests call [`wording::assert_wording`] on each page they draw.
#[cfg(test)]
pub(crate) mod wording {
    use regex::Regex;

    /// What a person reads of `body`: the text between its tags, and the `title`, `alt`,
    /// `aria-label` and `placeholder` of its elements. The markup, and every other attribute such
    /// as an address, a class or a form value, is left out.
    pub(crate) fn readable(body: &str) -> String {
        let read_aloud = Regex::new(r#"\s(?:title|alt|aria-label|placeholder)="([^"]*)""#).unwrap();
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
    /// by its TMDB number, and IMDB is never mentioned. `names` are the names this page may use
    /// although they are, or hold, one of those words, such as TorBox and Real-Debrid on the
    /// Settings page ([`SETTINGS_NAMES`]) or DebridMovieMapper on the About page
    /// ([`ABOUT_NAMES`]); every other page passes none.
    pub(crate) fn breaks_naming(body: &str, names: &[&str]) -> Vec<String> {
        let text = readable(body);
        let named = names.iter().fold(text.to_lowercase(), |text, name| {
            text.replace(&name.to_lowercase(), "")
        });
        let mut broken = Vec::new();
        for word in [
            "torrent",
            "cached",
            "the service",
            "provider",
            "imdb",
            "torbox",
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
        // What a person reads of an element's own label counts.
        assert_eq!(breaks(r#"<span title="Movie">M</span>"#).len(), 1);
        assert_eq!(breaks(r#"<img alt="The service">"#).len(), 1);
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
        ] {
            assert_eq!(breaks_naming(text, names), Vec::<String>::new(), "{text}");
            assert!(!breaks(text).is_empty(), "{text}");
        }
        // Leave to use a name is leave for that name only.
        assert!(!breaks_naming("<p>A Real-Debrid torrent</p>", SETTINGS_NAMES).is_empty());
        assert!(!breaks_naming("<p>The Movies/ folder</p>", ABOUT_NAMES).is_empty());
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
            breaks("<p>Wednesday, an hour, a UI_ALLOWED_HOSTS name</p>"),
            Vec::<String>::new()
        );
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
            notes: Vec::new(),
            progress: None,
            coming: None,
        }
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
        let out = title_list(&[c], "/ui/watchlist").into_string();
        assert!(
            out.contains(
                r#"(2010)</span></h3><p class="progress">4 of 10 watched</p><p class="coming">S01E05 airs on 3 Dec 2026</p><p class="reason">"#
            ),
            "{out}"
        );
        let out = title_list(&[card("Alpha", None)], "/ui/watchlist").into_string();
        assert!(!out.contains(r#"class="progress""#), "{out}");
        assert!(!out.contains(r#"class="coming""#), "{out}");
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
        let carries_the_title = |form: &str, media: &str| {
            for part in [
                format!(r#"<input type="hidden" name="media_type" value="{media}">"#),
                r#"<input type="hidden" name="tmdb_id" value="1">"#.to_string(),
                format!(r#"<input type="hidden" name="back" value="{back}">"#),
            ] {
                assert!(form.contains(&part), "{part} in {form}");
            }
            assert!(form.contains(r#"method="post""#), "{form}");
            assert!(!form.contains("user_id"), "{form}");
        };

        // Kept forever on the viewer's list: stop keeping it, or remove it.
        let out = title_list(&[card("Alpha", None)], back).into_string();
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
        let out = title_list(&[c], back).into_string();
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
        let out = title_list(&[c], back).into_string();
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
        assert!(forms(&title_list(&[c], back).into_string()).is_empty());

        // A way back that is not safe is replaced in every form.
        let out = title_list(&[card("Alpha", None)], "https://evil.example").into_string();
        assert!(!out.contains("evil"), "{out}");
        assert!(forms(&out)
            .iter()
            .all(|f| f.contains(r#"name="back" value="/ui/library""#)));
    }

    #[test]
    fn a_card_shows_the_lines_a_page_adds_to_it() {
        let mut c = card("Alpha", None);
        c.notes = vec!["Watched".into(), "Added by <you>".into()];
        let out = title_list(&[c], "/ui/watchlist").into_string();
        assert!(out.contains(r#"<p class="note">Watched</p>"#), "{out}");
        assert!(out.contains("Added by &lt;you&gt;"), "{out}");
        assert!(!out.contains("<you>"), "{out}");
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
    fn a_card_links_its_name_to_the_titles_page() {
        let out = title_list(&[card("Alpha", None)], "/ui/library").into_string();
        assert!(
            out.contains(r#"<a href="/ui/title/m/1">Alpha</a>"#),
            "{out}"
        );
        let mut c = card("Bravo", None);
        c.title_ref = Some((MediaType::Show, 7));
        let out = title_list(&[c], "/ui/library").into_string();
        assert!(
            out.contains(r#"<a href="/ui/title/s/7">Bravo</a>"#),
            "{out}"
        );
        // An unmatched item has no page.
        let mut c = card("Unknown", None);
        c.title_ref = None;
        let out = title_list(&[c], "/ui/library").into_string();
        assert!(!out.contains("/ui/title/"), "{out}");
    }

    /// The poster is a second way to the title's page, for a mouse or a finger. The name stays the
    /// one link a keyboard or a screen reader meets, so the poster's is out of the tab order and
    /// hidden from the accessibility tree.
    #[test]
    fn a_card_links_its_poster_to_the_titles_page() {
        const LINK: &str = r#"<a href="/ui/title/m/1" tabindex="-1" aria-hidden="true">"#;
        let out = title_list(&[card("Alpha", Some("a.jpg"))], "/ui/library").into_string();
        assert!(
            out.contains(&format!(r#"<div class="poster">{LINK}<img "#)),
            "{out}"
        );
        // The plain block of a title with no poster links too, and so does the ribbon over it.
        let out = title_list(&[card("Alpha", None)], "/ui/library").into_string();
        assert!(
            out.contains(&format!(
                r#"<div class="poster noposter">{LINK}<span class="fallback">Alpha</span><span class="ribbon"#
            )),
            "{out}"
        );
        // An unmatched item has no page, so its poster is no link.
        let mut c = card("Unknown", Some("a.jpg"));
        c.title_ref = None;
        let out = title_list(&[c], "/ui/library").into_string();
        assert!(out.contains(r#"<div class="poster"><img "#), "{out}");
        assert!(!out.contains("<a "), "{out}");
    }

    /// Each rule of the stylesheet, its comments left out: its selectors, and its declarations. A
    /// rule inside an at-rule's block, such as `@media`, is read as any other, so the dark theme's
    /// rules and the narrow screens' are among them.
    fn rules(css: &str) -> Vec<(String, String)> {
        let css = regex::Regex::new(r"(?s)/\*.*?\*/")
            .unwrap()
            .replace_all(css, "");
        let (mut out, mut prelude, mut body, mut in_rule) =
            (Vec::new(), String::new(), String::new(), false);
        for c in css.chars() {
            match c {
                // An at-rule's block holds rules, which are read as they come.
                '{' if !in_rule && prelude.trim_start().starts_with('@') => prelude.clear(),
                '{' if !in_rule => in_rule = true,
                '}' if in_rule => {
                    out.push((prelude.trim().to_string(), std::mem::take(&mut body)));
                    prelude.clear();
                    in_rule = false;
                }
                // The end of an at-rule's block.
                '}' => prelude.clear(),
                _ if in_rule => body.push(c),
                _ => prelude.push(c),
            }
        }
        out
    }

    /// The reader of the stylesheet sees a rule inside an `@media` block as it sees any other, and
    /// leaves the comments out (finding P-M5 of round 1).
    #[test]
    fn the_stylesheet_reader_sees_the_rules_inside_a_media_block() {
        let read: Vec<(String, String)> = rules(
            "/* a { b } */ .a { color: red; } @media (max-width: 36rem) { .b, .c { display: none; } \
             } .d { margin: 0; }",
        )
        .into_iter()
        .map(|(selectors, body)| (selectors, body.trim().to_string()))
        .collect();
        let want = |s: &str, b: &str| (s.to_string(), b.to_string());
        assert_eq!(
            read,
            [
                want(".a", "color: red;"),
                want(".b, .c", "display: none;"),
                want(".d", "margin: 0;"),
            ]
        );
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
            let out = title_list(&[card("Alpha", Some(bad))], "/ui/library").into_string();
            assert!(!out.contains("<img"), "{bad}: {out}");
            assert!(out.contains("poster noposter"), "{bad}: {out}");
        }
    }
}
