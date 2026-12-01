//! The admin's "Finished titles" page: the titles that are on the lists only of users who have
//! finished them, offered to take off the lists in one go (`watchlist::offered_as_finished`).
//! First-start setup shows the same table as one of its screens (`pages::setup`).
//!
//! Both routes need a session whose user is an admin, judged from the user record read for the
//! request, and answer 403 to anyone else, as the users page does. The POST applies the rule again
//! to what the store holds then, so a title that changed since the page was drawn is left alone.

use super::{form_error, home_link, message, not_found};
use crate::error::AppError;
use crate::setup::table_order;
use crate::store::ListSnapshot;
use crate::titles::TitleRecord;
use crate::ui::html::{layout, title_path, Nav, Notice};
use crate::ui::http::{page, read_form, redirect, title_value, Form, MAX_SETUP_FORM_BYTES};
use crate::ui::model::{load_library_without_progress, short_date, UNKNOWN_TITLE};
use crate::ui::Ctx;
use crate::users::{Role, UserRecord};
use crate::vfs::MediaType;
use crate::watch_state::TitleWatch;
use crate::watchlist::{offered_as_finished, ListChange, ListEntry};
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tracing::{info, warn};

/// The page.
const FINISHED: &str = "/ui/finished";

/// The words of the link back to the page.
const BACK_TO_FINISHED: &str = "Back to the finished titles.";

/// What the list is, above the table here and on setup's screen.
pub(crate) const INTRO: &str =
    "Each title here is on the list of someone who has finished it, and \
     nobody else is partway through it. A title someone keeps forever, or a show that is still \
     running, is never listed.";

/// What the page says when the rule offers no title.
const NOTHING: &str = "There are no finished titles to take off the lists.";

/// Whether a path is this page.
pub(crate) fn is_finished_path(path: &str) -> bool {
    path == FINISHED
}

/// One title of the table.
pub(crate) struct Row {
    pub title: (MediaType, u64),
    pub name: String,
    pub year: Option<String>,
    /// The names of the users who list it.
    pub listers: Vec<String>,
}

/// The titles a form ticked, from its `title` fields. A value that names no title is dropped.
pub(crate) fn ticked(form: &Form) -> BTreeSet<(MediaType, u64)> {
    form.all("title")
        .into_iter()
        .filter_map(|value| {
            let (code, id) = value.split_once('.')?;
            let media_type = match code {
                "m" => MediaType::Movie,
                "s" => MediaType::Show,
                _ => return None,
            };
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((media_type, id.parse().ok()?))
        })
        .collect()
}

/// The table both screens show, every row ticked: the tick box, the title with its year (linked to
/// its page when `link`), "Film" or "Show", and the names of the users who list it.
pub(crate) fn table(rows: &[Row], link: bool) -> Markup {
    html! {
        div.scroll {
            table.list {
                thead {
                    tr { th { "Take off" } th { "Title" } th { "Type" } th { "Listed by" } }
                }
                tbody {
                    @for row in rows {
                        tr {
                            // The tick sits in a label that fills its cell, so a finger has room.
                            td {
                                label.cell {
                                    input type="checkbox" name="title"
                                        value=(title_value(&row.title.0, row.title.1))
                                        checked aria-label=(format!("Take {} off the lists", row.name));
                                }
                            }
                            td {
                                @if link {
                                    a href=(title_path(&row.title)) { (row.name) }
                                } @else {
                                    (row.name)
                                }
                                @if let Some(year) = &row.year { " (" (year) ")" }
                            }
                            td {
                                @match row.title.0 {
                                    MediaType::Movie => "Film",
                                    MediaType::Show => "Show",
                                }
                            }
                            td { (row.listers.join(", ")) }
                        }
                    }
                }
            }
        }
    }
}

/// Answer `GET /ui/finished` or `POST /ui/finished`.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if ctx.user.role != Role::Admin {
        return message(
            StatusCode::FORBIDDEN,
            Some(&ctx.user),
            "Admins only",
            html! {
                "Only an admin can take finished titles off the lists. "
                (home_link())
            },
        );
    }
    match req.method().clone() {
        Method::GET => {
            let notice = notice(&ctx, req.uri().query());
            show(&ctx, notice).await
        }
        // One field for every title the page offers, so it may be as large as setup's table.
        Method::POST => match read_form(req.into_body(), MAX_SETUP_FORM_BYTES).await {
            Ok(form) => take_off(&ctx, &form).await,
            Err(e) => form_error(e, Some(&ctx.user), FINISHED, BACK_TO_FINISHED),
        },
        _ => not_found(Some(&ctx.user)),
    }
}

/// What the rule reads: the lists, every user's watch state, the users and the title records.
struct Reading<'a> {
    /// Each listed title's entries.
    entries: BTreeMap<(MediaType, u64), Vec<&'a ListEntry>>,
    /// Each title's watch state, by user id.
    watch: HashMap<(MediaType, u64), HashMap<String, TitleWatch>>,
    users: Vec<UserRecord>,
    records: HashMap<(MediaType, u64), TitleRecord>,
}

/// Read what the rule reads, over `lists`. Fails when the watch state cannot be read
/// ([`crate::store::Store::try_all_watch`]), since a state taken for none would make a finished
/// title look unwatched, and when the users read without the signed-in one, which a read that
/// failed as a whole does: it reads as no users.
async fn read<'a>(ctx: &Ctx, lists: &'a ListSnapshot) -> Result<Reading<'a>, AppError> {
    let store = &ctx.app.store;
    let mut watch: HashMap<(MediaType, u64), HashMap<String, TitleWatch>> = HashMap::new();
    for (user, media_type, id, state) in store.try_all_watch().await? {
        watch
            .entry((media_type, id))
            .or_default()
            .insert(user, state);
    }
    let users = store.all_users().await;
    if !users.iter().any(|u| u.id == ctx.user.id) {
        return Err(AppError::Task("the users could not be read".into()));
    }
    let mut entries: BTreeMap<(MediaType, u64), Vec<&ListEntry>> = BTreeMap::new();
    for e in &lists.entries {
        entries
            .entry((e.media_type.clone(), e.tmdb_id))
            .or_default()
            .push(e);
    }
    let records = store
        .all_titles()
        .await
        .into_iter()
        .map(|(media_type, id, rec)| ((media_type, id), rec))
        .collect();
    Ok(Reading {
        entries,
        watch,
        users,
        records,
    })
}

impl Reading<'_> {
    /// The titles among `among` that the rule offers, in title order. The users the rule checks
    /// for one partway through a title are those the read returned and every user id that has
    /// watch state for the title, since the read of the users skips a row it cannot decode and
    /// that user's progress must still keep the title off.
    fn offered(&self, among: impl Fn(&(MediaType, u64)) -> bool) -> Vec<(MediaType, u64)> {
        self.entries
            .iter()
            .filter(|(title, _)| among(title))
            .filter(|(title, entries)| {
                let watch = self.watch.get(*title);
                let users: BTreeSet<&str> = self
                    .users
                    .iter()
                    .map(|u| u.id.as_str())
                    .chain(watch.into_iter().flat_map(|w| w.keys().map(String::as_str)))
                    .collect();
                let users: Vec<&str> = users.into_iter().collect();
                offered_as_finished(
                    title,
                    entries,
                    |user| watch.and_then(|w| w.get(user)),
                    self.records.get(*title),
                    &users,
                )
            })
            .map(|(title, _)| title.clone())
            .collect()
    }

    /// The names of the users who list `title`, sorted.
    fn lister_names(&self, title: &(MediaType, u64)) -> Vec<String> {
        let mut names: Vec<String> = self
            .entries
            .get(title)
            .into_iter()
            .flatten()
            .filter_map(|e| self.users.iter().find(|u| u.id == e.user_id))
            .map(|u| u.name.clone())
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        names
    }
}

/// The answer when the lists or the watch state cannot be read. Nothing has been written.
fn unreadable(ctx: &Ctx, e: &AppError) -> Response<Body> {
    warn!("The finished titles page could not read the library: {e}");
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(&ctx.user),
        "Finished titles unavailable",
        html! { "The library could not be read. Try again. " a href=(FINISHED) { (BACK_TO_FINISHED) } },
    )
}

/// `GET /ui/finished`: every title the rule offers, ticked, with the button that takes them off the
/// lists. `notice` says what the last POST did.
async fn show(ctx: &Ctx, notice: Option<Notice>) -> Response<Body> {
    // The page names the titles and draws no card, so it reads no watch state of the viewer's.
    let library =
        match load_library_without_progress(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
            Ok(library) => library,
            Err(e) => return unreadable(ctx, &e),
        };
    let reading = match read(ctx, library.lists()).await {
        Ok(reading) => reading,
        Err(e) => return unreadable(ctx, &e),
    };
    let mut rows: Vec<Row> = reading
        .offered(|_| true)
        .into_iter()
        .map(|title| {
            let (name, year) = match library.card(title.clone()) {
                Some(card) => (card.title, card.year),
                // Not reached: the rows are offered from `library.lists()`, the snapshot the
                // library gave every listed title a card from, so each row's title has one.
                None => (UNKNOWN_TITLE.to_string(), None),
            };
            Row {
                listers: reading.lister_names(&title),
                title,
                name,
                year,
            }
        })
        .collect();
    rows.sort_by_cached_key(|r| table_order(&r.name, &r.year, &r.title.0, r.title.1));
    let leaves_on = ctx
        .now
        .saturating_add(ctx.config.watchlist.removal_delay_secs);
    page(
        StatusCode::OK,
        layout(
            "Finished titles",
            Some(&ctx.user),
            Nav::Finished,
            html! {
                div.finished {
                    h1 { "Finished titles" }
                    @if let Some(notice) = &notice {
                        (notice)
                    }
                    @if rows.is_empty() {
                        p { (NOTHING) }
                    } @else {
                        p { (INTRO) }
                        form method="post" action=(FINISHED) {
                            (table(&rows, true))
                            div.actions {
                                button type="submit" { "Take these off the lists" }
                            }
                            p.hint {
                                "Each title ticked comes off every list, and one the library holds "
                                "leaves it on " (short_date(leaves_on)) ", when the removal delay "
                                "ends. Until then anyone can put it back from its page."
                            }
                        }
                    }
                }
            },
        ),
    )
}

/// `POST /ui/finished`: take every entry of each ticked title the rule still offers off the lists,
/// as finished, in one write. The rule is applied to the lists and the watch state as they are now,
/// and a title that no longer passes is skipped; the notice counts as left on the lists only the
/// skipped titles a list still holds. Each removal is a `ListChange::RemoveFinished`, so
/// the store also leaves an entry that changed between this read and the write. A failed read
/// writes nothing. Then the reconcile job is woken, and the page says what was done.
async fn take_off(ctx: &Ctx, form: &Form) -> Response<Body> {
    let store = &ctx.app.store;
    let wanted = ticked(form);
    let lists = match store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => return unreadable(ctx, &e),
    };
    let reading = match read(ctx, &lists).await {
        Ok(reading) => reading,
        Err(e) => return unreadable(ctx, &e),
    };
    let passing = reading.offered(|title| wanted.contains(title));
    // A ticked title that no list holds any more, because its listers took it off since the page
    // was drawn, is neither taken off nor left on the lists: it is counted apart.
    let failed = wanted.iter().filter(|title| !passing.contains(*title));
    let skipped = failed
        .clone()
        .filter(|title| reading.entries.contains_key(*title))
        .count();
    let gone = failed.count() - skipped;
    let changes: Vec<ListChange> = passing
        .iter()
        .flat_map(|title| reading.entries.get(title).into_iter().flatten())
        .map(|e| ListChange::RemoveFinished {
            user_id: e.user_id.clone(),
            media_type: e.media_type.clone(),
            tmdb_id: e.tmdb_id,
            added_at: e.added_at,
            counts_from: e.counts_from,
        })
        .collect();
    if !changes.is_empty() {
        if let Err(e) = store.apply_list_changes(changes, ctx.now).await {
            warn!("Finished titles could not be taken off the lists: {e}");
            return message(
                StatusCode::INTERNAL_SERVER_ERROR,
                Some(&ctx.user),
                "Change not saved",
                html! { "The change could not be saved. Try again. " a href=(FINISHED) { (BACK_TO_FINISHED) } },
            );
        }
        ctx.app
            .reconcile_nudge
            .send_modify(|n| *n = n.wrapping_add(1));
    }
    info!(
        "User {} took {} finished title(s) off the lists; {skipped} ticked title(s) no longer met the conditions and were left on the lists; {gone} ticked title(s) were on no list any more",
        ctx.user.id,
        passing.len()
    );
    redirect(&format!(
        "{FINISHED}?taken={}&skipped={skipped}",
        passing.len()
    ))
}

/// What the page says after a POST, from the query its redirect carried
/// (`taken=<n>&skipped=<m>`), with the leaving date the removal delay gives from now. It says that
/// what was asked was done when titles came off and none was left on the lists; otherwise it is
/// plain. Anything else says nothing.
fn notice(ctx: &Ctx, query: Option<&str>) -> Option<Notice> {
    let query = Form::parse(query?.as_bytes()).ok()?;
    let taken: usize = query.get("taken")?.parse().ok()?;
    let skipped: usize = query.get("skipped")?.parse().ok()?;
    let on = ctx
        .now
        .saturating_add(ctx.config.watchlist.removal_delay_secs);
    let text = taken_notice(taken, skipped, on);
    Some(if taken > 0 && skipped == 0 {
        Notice::worked(text)
    } else {
        Notice::plain(text)
    })
}

/// How many titles the admin who sent the page took off the lists and the date those the library
/// holds leave it (`on`), then, when `skipped` is not 0, how many were left on the lists: the cause
/// that always holds, that the rule no longer offered them when the form was sent, and then the
/// common ways that comes about. The notice is drawn above the page's own list of conditions, and
/// with nothing left to offer there is no such list, so it names "this page's conditions". A title
/// the library does not hold yet is no longer fetched, so the sentence about leaving speaks only of
/// those it holds.
fn taken_notice(taken: usize, skipped: usize, on: u64) -> String {
    let date = short_date(on);
    let taken = match taken {
        0 => "You took no title off the lists.".to_string(),
        1 => {
            format!("You took 1 title off the lists. If the library holds it, it leaves on {date}.")
        }
        n => format!(
            "You took {n} titles off the lists. Those the library holds leave it on {date}."
        ),
    };
    match skipped {
        0 => taken,
        1 => format!(
            "{taken} 1 title was left on the lists: when you pressed the button it no longer met \
             this page's conditions. Since you opened the page, someone may have started it, \
             added it or kept it forever, or a new episode may have aired."
        ),
        n => format!(
            "{taken} {n} titles were left on the lists: when you pressed the button they no \
             longer met this page's conditions. Since you opened the page, someone may have \
             started them, added them or kept them forever, or a new episode may have aired."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::ui::html::wording::assert_wording;
    use crate::ui::model::short_date;
    use crate::ui::model::test_support::title;
    use crate::ui::test_support::*;
    use crate::ui::UiService;
    use crate::users::{Role, UserRecord};
    use crate::vfs::MediaType;
    use crate::watch_state::{ItemWatch, WatchUpdate};
    use crate::watchlist::{EntryOrigin, LeftReason, ListChange, ListEntry};
    use hyper::StatusCode;
    use std::time::Duration;

    /// A UI after setup with one user, Alex: an admin signed in with `token`.
    struct Fixture {
        ui: UiService,
        store: Store,
        app: crate::app_state::AppState,
        alex: UserRecord,
        token: String,
    }

    async fn fixture() -> Fixture {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let token = session(&f.store, &alex).await;
        Fixture {
            ui: f.ui,
            store: f.store,
            app: f.app,
            alex,
            token,
        }
    }

    impl Fixture {
        async fn get(&self, path: &str) -> (StatusCode, String) {
            let resp = self.ui.handle(signed(get(path), &self.token)).await;
            (resp.status(), body_text(resp).await)
        }

        async fn post(&self, form: &str) -> hyper::Response<Body> {
            self.ui
                .handle(signed(post(FINISHED, form), &self.token))
                .await
        }

        /// Every entry, left record and leaving time.
        async fn lists(&self) -> crate::store::ListSnapshot {
            self.store.list_snapshot().await.unwrap()
        }
    }

    /// Put the title on `user`'s list as made at setup at 100, counting from then.
    async fn listed_at_setup(store: &Store, user: &UserRecord, media_type: MediaType, id: u64) {
        let entry = ListEntry {
            user_id: user.id.clone(),
            media_type,
            tmdb_id: id,
            added_at: 100,
            origin: EntryOrigin::Setup,
            keep_forever: false,
            counts_from: Some(100),
        };
        store
            .apply_list_changes(vec![ListChange::Add(entry)], 100)
            .await
            .unwrap();
    }

    /// `user` played the film to the end at 50, before the entry was made.
    async fn played(store: &Store, user: &UserRecord, id: u64) {
        let update = WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: id,
            item: ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(50),
            },
        };
        store
            .merge_watch(user.id.clone(), vec![update])
            .await
            .unwrap();
    }

    /// A film with a title record, listed at setup by each of `users`, every one of whom has
    /// played it: a title the page offers.
    async fn finished_film(store: &Store, id: u64, name: &str, users: &[&UserRecord]) {
        title(store, MediaType::Movie, id, name, None).await;
        for user in users {
            listed_at_setup(store, user, MediaType::Movie, id).await;
            played(store, user, id).await;
        }
    }

    /// The date a title taken off the lists now leaves the library.
    fn leaving_date() -> String {
        short_date(crate::now_unix_secs() + 604_800)
    }

    #[tokio::test]
    async fn a_signed_out_request_goes_to_sign_in_and_a_user_who_is_no_admin_is_refused() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
        let before = f.lists().await;

        let resp = f.ui.handle(get(FINISHED)).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Ffinished");
        let resp = f.ui.handle(post(FINISHED, "title=m.1")).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        for req in [get(FINISHED), post(FINISHED, "title=m.1")] {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = f.ui.handle(signed(req, &jo_token)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{what}");
            let body = body_text(resp).await;
            assert!(body.contains("Admins only"), "{what}: {body}");
            // The refusal leads to the user's own watchlist (finding 16).
            assert!(
                body.contains(r#"<a href="/ui/watchlist">Go to your watchlist.</a>"#),
                "{what}: {body}"
            );
        }
        let after = f.lists().await;
        assert_eq!(
            (after.entries, after.left, after.leaving),
            (before.entries, before.left, before.leaving)
        );
    }

    #[tokio::test]
    async fn the_page_lists_an_offered_title_ticked_with_its_listers_and_not_one_the_rule_refuses()
    {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex, &jo]).await;
        // Bravo is on Alex's list too, added in the UI, though Alex has played it.
        title(&f.store, MediaType::Movie, 2, "Bravo", None).await;
        crate::ui::model::test_support::list(&f.store, &f.alex, MediaType::Movie, 2, false).await;
        played(&f.store, &f.alex, 2).await;

        let (status, body) = f.get(FINISHED).await;
        assert_eq!(status, StatusCode::OK);
        for part in [
            "<h1>Finished titles</h1>",
            "Each title here is on the list of someone who has finished it, and nobody else is \
             partway through it. A title someone keeps forever, or a show that is still running, \
             is never listed.",
            r#"<form method="post" action="/ui/finished">"#,
            // The tick sits in a label that fills its cell, so a finger has room (finding 3).
            r#"<td><label class="cell"><input type="checkbox" name="title" value="m.1" checked aria-label="Take Alpha off the lists"></label></td>"#,
            r#"<a href="/ui/title/m/1">Alpha</a> (2010)"#,
            "<td>Film</td>",
            "<td>Alex, Jo</td>",
            ">Take these off the lists</button>",
        ] {
            assert!(body.contains(part), "{part} in {body}");
        }
        // The page's button is plain: it is no confirmation and no step of setup (finding 13).
        assert_eq!(filled_buttons(&body), Vec::<String>::new(), "{body}");
        assert!(
            body.contains(&format!(
                "Each title ticked comes off every list, and one the library holds leaves it on \
                 {}, when the removal delay ends. Until then anyone can put it back from its page.",
                leaving_date()
            )),
            "{body}"
        );
        assert!(!body.contains("Bravo"), "{body}");
        assert!(!body.contains("value=\"m.2\""), "{body}");
        for word in ["account", "torrent", "debrid", "cached"] {
            assert!(!body.to_lowercase().contains(word), "{word}: {body}");
        }
        assert_wording(&body);
    }

    /// The notice names the admin who sent the page as the one who took the titles off, and says
    /// why a ticked title was left on the lists, in the words of the page's own introduction.
    #[test]
    fn the_notice_says_what_the_admin_took_off_and_why_the_rest_stayed_on() {
        let on = 1_796_515_200;
        let date = short_date(on);
        // The cause that always holds, then the common examples (finding L-M3 of round 1).
        let stayed_one = "1 title was left on the lists: when you pressed the button it no longer \
                          met this page's conditions. Since you opened the page, someone may have \
                          started it, added it or kept it forever, or a new episode may have \
                          aired.";
        let stayed_two = "2 titles were left on the lists: when you pressed the button they no \
                          longer met this page's conditions. Since you opened the page, someone \
                          may have started them, added them or kept them forever, or a new \
                          episode may have aired.";
        let took_one = format!(
            "You took 1 title off the lists. If the library holds it, it leaves on {date}."
        );
        let took_three =
            format!("You took 3 titles off the lists. Those the library holds leave it on {date}.");
        for (taken, skipped, says) in [
            (0, 0, "You took no title off the lists.".to_string()),
            (1, 0, took_one.clone()),
            (3, 0, took_three.clone()),
            (1, 1, format!("{took_one} {stayed_one}")),
            (3, 2, format!("{took_three} {stayed_two}")),
            (
                0,
                1,
                format!("You took no title off the lists. {stayed_one}"),
            ),
        ] {
            assert_eq!(taken_notice(taken, skipped, on), says);
            crate::ui::html::wording::assert_wording(&says);
        }
    }

    #[tokio::test]
    async fn names_and_titles_on_the_page_are_escaped() {
        let f = fixture().await;
        let jo = person(&f.store, "<i>Jo</i>", Role::User).await;
        finished_film(&f.store, 1, "<b>Alpha</b>", &[&jo]).await;
        let (_, body) = f.get(FINISHED).await;
        assert!(body.contains("&lt;b&gt;Alpha&lt;/b&gt;"), "{body}");
        assert!(body.contains("&lt;i&gt;Jo&lt;/i&gt;"), "{body}");
        assert!(!body.contains("<b>Alpha"), "{body}");
        assert!(!body.contains("<i>Jo"), "{body}");
    }

    #[tokio::test]
    async fn the_post_takes_every_entry_of_a_ticked_title_off_as_finished_and_says_how_many_and_when(
    ) {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex, &jo]).await;
        finished_film(&f.store, 2, "Bravo", &[&f.alex]).await;
        let mut woken = f.app.reconcile_nudge.subscribe();
        let before = crate::now_unix_secs();

        let resp = f.post("title=m.1&title=m.2").await;

        let after = crate::now_unix_secs();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let to = location(&resp).to_string();
        assert!(to.starts_with("/ui/finished?"), "{to}");
        tokio::time::timeout(Duration::from_secs(1), woken.changed())
            .await
            .expect("the reconcile job is woken")
            .unwrap();
        let lists = f.lists().await;
        assert!(lists.entries.is_empty(), "{:?}", lists.entries);
        assert!(
            lists.left.iter().all(|l| l.reason == LeftReason::Finished),
            "{:?}",
            lists.left
        );
        let mut left: Vec<(String, u64)> = lists
            .left
            .iter()
            .map(|l| (l.user_id.clone(), l.tmdb_id))
            .collect();
        left.sort();
        let mut want = vec![
            (f.alex.id.clone(), 1),
            (f.alex.id.clone(), 2),
            (jo.id.clone(), 1),
        ];
        want.sort();
        assert_eq!(left, want);
        assert_eq!(lists.leaving.len(), 2);
        for (media_type, _, since) in &lists.leaving {
            assert_eq!(*media_type, MediaType::Movie);
            assert!((before..=after).contains(since), "{since}");
        }
        let (_, body) = f.get(&to).await;
        assert!(
            body.contains(&format!(
                "You took 2 titles off the lists. Those the library holds leave it on {}.",
                leaving_date()
            )),
            "{body}"
        );
        assert!(!body.contains("left on the lists"), "{body}");
        assert_wording(&body);
        // Nothing is left to offer.
        assert!(!body.contains("<table"), "{body}");
    }

    #[tokio::test]
    async fn a_title_kept_forever_since_the_page_was_drawn_is_skipped_and_the_notice_says_so() {
        let f = fixture().await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
        finished_film(&f.store, 2, "Bravo", &[&f.alex]).await;
        let (_, body) = f.get(FINISHED).await;
        assert!(body.contains("value=\"m.1\"") && body.contains("value=\"m.2\""));
        // Alex keeps Alpha forever in another tab before sending the page.
        f.store
            .apply_list_changes(
                vec![ListChange::SetKeep {
                    user_id: f.alex.id.clone(),
                    media_type: MediaType::Movie,
                    tmdb_id: 1,
                    keep: true,
                }],
                200,
            )
            .await
            .unwrap();
        let kept: Vec<ListEntry> = f
            .lists()
            .await
            .entries
            .into_iter()
            .filter(|e| e.tmdb_id == 1)
            .collect();

        let resp = f.post("title=m.1&title=m.2").await;

        let lists = f.lists().await;
        let alpha: Vec<ListEntry> = lists
            .entries
            .iter()
            .filter(|e| e.tmdb_id == 1)
            .cloned()
            .collect();
        assert_eq!(alpha, kept, "nothing of the kept title changed");
        assert!(
            lists.left.iter().all(|l| l.tmdb_id != 1),
            "{:?}",
            lists.left
        );
        assert!(lists.leaving.iter().all(|(_, id, _)| *id != 1));
        assert!(lists.entries.iter().all(|e| e.tmdb_id != 2));
        let (_, body) = f.get(location(&resp)).await;
        // The whole notice, from the element's opening tag to its end.
        assert!(
            body.contains(&format!(
                "<p class=\"notice\" role=\"status\">You took 1 title off the lists. If the \
                 library holds it, it leaves on {}. 1 title was left on the lists: when you \
                 pressed the button it no longer met this page's conditions. Since you opened \
                 the page, someone may have started it, added it or kept it forever, or a new \
                 episode may have aired.</p>",
                leaving_date()
            )),
            "{body}"
        );
        assert_wording(&body);
    }

    /// A form that cannot be read says so and leads back to the page, and changes nothing.
    #[tokio::test]
    async fn a_form_that_cannot_be_read_says_so_and_leads_back_to_the_page() {
        let f = fixture().await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
        let before = f.lists().await;
        let resp = f.post("title=%FF").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"The form sent could not be read. <a href="/ui/finished">Back to the finished titles.</a>"#
            ),
            "{body}"
        );
        assert_wording(&body);
        assert_eq!(f.lists().await, before);
    }

    /// A store that refuses the write answers 500, says so in the pages' words and leads back to
    /// the page.
    #[tokio::test]
    async fn a_change_that_cannot_be_saved_answers_500_and_leads_back_to_the_page() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let f = before_setup_on(store, None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let token = session(&f.store, &alex).await;
        finished_film(&f.store, 1, "Alpha", &[&alex]).await;
        switch.arm_after(0, 1);
        let resp =
            f.ui.handle(signed(post(FINISHED, "title=m.1"), &token))
                .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"The change could not be saved. Try again. <a href="/ui/finished">Back to the finished titles.</a>"#
            ),
            "{body}"
        );
        assert_wording(&body);
    }

    /// A title whose name is not known, with no record and no copy, reads "Title not known yet"
    /// in the table, linked to its page, never as its TMDB number (finding 23).
    #[tokio::test]
    async fn a_title_whose_name_is_not_known_reads_so_in_the_table() {
        let f = fixture().await;
        listed_at_setup(&f.store, &f.alex, MediaType::Movie, 9).await;
        played(&f.store, &f.alex, 9).await;
        let (_, body) = f.get(FINISHED).await;
        assert!(
            body.contains(r#"<td><a href="/ui/title/m/9">Title not known yet</a></td>"#),
            "{body}"
        );
        assert!(!body.contains("TMDB 9"), "{body}");
        assert_wording(&body);
    }

    /// A ticked title that every lister took off their list after the page was drawn is on no list
    /// any more, so the notice counts it neither as taken off nor as left on the lists.
    #[tokio::test]
    async fn a_title_its_listers_removed_since_the_page_was_drawn_is_not_said_to_be_left_on() {
        let f = fixture().await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
        finished_film(&f.store, 2, "Bravo", &[&f.alex]).await;
        f.store
            .apply_list_changes(
                vec![ListChange::Remove {
                    user_id: f.alex.id.clone(),
                    media_type: MediaType::Movie,
                    tmdb_id: 2,
                    reason: LeftReason::Removed,
                }],
                200,
            )
            .await
            .unwrap();

        let (resp, logs) =
            crate::test_log::capture_async(tracing::Level::INFO, f.post("title=m.1&title=m.2"))
                .await;

        assert_eq!(location(&resp), "/ui/finished?taken=1&skipped=0");
        // The log counts it apart, and does not say it changed and was left as it was.
        assert!(
            logs.contains(
                "took 1 finished title(s) off the lists; 0 ticked title(s) no longer met the \
                 conditions and were left on the lists; 1 ticked title(s) were on no list any more"
            ),
            "{logs}"
        );
        let (_, body) = f.get(location(&resp)).await;
        // Everything ticked that could come off did, so the notice is in the good colour
        // (finding 19); one that also says a title was left on the lists is plain.
        assert!(
            body.contains(&format!(
                "<p class=\"notice good\" role=\"status\">You took 1 title off the lists. If the \
                 library holds it, it leaves on {}.</p>",
                leaving_date()
            )),
            "{body}"
        );
        assert_eq!(filled_buttons(&body), Vec::<String>::new(), "{body}");
    }

    #[tokio::test]
    async fn an_unticked_title_is_left_untouched() {
        let f = fixture().await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
        finished_film(&f.store, 2, "Bravo", &[&f.alex]).await;
        let bravo: Vec<ListEntry> = f
            .lists()
            .await
            .entries
            .into_iter()
            .filter(|e| e.tmdb_id == 2)
            .collect();

        f.post("title=m.1").await;

        let lists = f.lists().await;
        assert_eq!(lists.entries, bravo);
        assert!(
            lists.left.iter().all(|l| l.tmdb_id == 1),
            "{:?}",
            lists.left
        );
        assert_eq!(
            lists
                .leaving
                .iter()
                .map(|(_, id, _)| *id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        // Still offered.
        let (_, body) = f.get(FINISHED).await;
        assert!(body.contains("value=\"m.2\" checked"), "{body}");
    }

    /// A user the read of the users missed (a row that does not decode is skipped) still has
    /// watch state, and their being partway through a title keeps it off the page and the POST.
    #[tokio::test]
    async fn a_user_missing_from_the_users_read_who_is_partway_through_keeps_the_title_off() {
        let f = fixture().await;
        finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
        finished_film(&f.store, 2, "Bravo", &[&f.alex]).await;
        let partway = WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: 1,
            item: ItemWatch {
                season: 0,
                episode: 0,
                played: false,
                position_secs: 600,
                last_played_at: Some(50),
            },
        };
        f.store
            .merge_watch("b2b2b2b2b2b2b2b2".into(), vec![partway])
            .await
            .unwrap();
        let alpha: Vec<ListEntry> = f
            .lists()
            .await
            .entries
            .into_iter()
            .filter(|e| e.tmdb_id == 1)
            .collect();

        let (_, body) = f.get(FINISHED).await;
        assert!(!body.contains("value=\"m.1\""), "{body}");
        assert!(body.contains("value=\"m.2\" checked"), "{body}");
        f.post("title=m.1").await;
        let lists = f.lists().await;
        let still: Vec<ListEntry> = lists
            .entries
            .into_iter()
            .filter(|e| e.tmdb_id == 1)
            .collect();
        assert_eq!(still, alpha);
        assert!(lists.leaving.is_empty(), "{:?}", lists.leaving);
    }

    #[tokio::test]
    async fn with_nothing_to_offer_the_page_says_so_in_one_sentence_and_shows_no_form() {
        let f = fixture().await;
        // A title added in the UI is never offered.
        title(&f.store, MediaType::Movie, 2, "Bravo", None).await;
        crate::ui::model::test_support::list(&f.store, &f.alex, MediaType::Movie, 2, false).await;
        played(&f.store, &f.alex, 2).await;
        let (status, body) = f.get(FINISHED).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("<p>There are no finished titles to take off the lists.</p>"),
            "{body}"
        );
        assert!(
            !body.contains("<form method=\"post\" action=\"/ui/finished\""),
            "{body}"
        );
        assert!(!body.contains("<table"), "{body}");
        assert!(!body.contains("Take these off the lists"), "{body}");
    }

    /// A list or a watch state that cannot be read gives the page other pages give, and the POST
    /// writes nothing, though it would otherwise take Alpha off.
    #[tokio::test]
    async fn a_failed_read_of_the_lists_or_the_watch_state_answers_503_and_writes_nothing() {
        for broken in ["lists", "watch"] {
            let f = fixture().await;
            finished_film(&f.store, 1, "Alpha", &[&f.alex]).await;
            match broken {
                "lists" => f
                    .store
                    .put_undecodable_list_row(crate::store::ListTable::Left),
                _ => {
                    f.store
                        .put_raw_watch_row(&f.alex.id, MediaType::Movie, 9, b"not a watch state")
                }
            }
            let entries = f.store.all_list_entries().await;
            let (status, body) = f.get(FINISHED).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{broken}");
            assert!(
                body.contains("The library could not be read. Try again."),
                "{broken}: {body}"
            );
            assert_wording(&body);
            assert!(!body.contains("<table"), "{broken}: {body}");
            let resp = f.post("title=m.1").await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{broken}");
            assert_eq!(f.store.all_list_entries().await, entries, "{broken}");
            assert!(f.store.all_leaving().await.is_empty(), "{broken}");
        }
    }

    #[tokio::test]
    async fn an_admin_gets_a_finished_titles_link_after_users_and_a_user_does_not() {
        let f = fixture().await;
        let (_, body) = f.get(FINISHED).await;
        let users = body.find(r#"href="/ui/users""#).expect("a Users link");
        let finished = body
            .find(
                r#"<a class="current" href="/ui/finished" aria-current="page">Finished titles</a>"#,
            )
            .expect("the Finished titles link, marked current");
        assert!(users < finished, "{body}");
        let (_, body) = f.get("/ui/library").await;
        assert!(
            body.contains(r#"<a href="/ui/finished">Finished titles</a>"#),
            "{body}"
        );
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        let resp = f.ui.handle(signed(get("/ui/library"), &jo_token)).await;
        let body = body_text(resp).await;
        assert!(!body.contains("/ui/finished"), "{body}");
    }
}
