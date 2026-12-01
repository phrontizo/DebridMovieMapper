//! The watchlist page, and the routes that change a list: add a title, remove one, and keep one
//! forever.
//!
//! Each route acts on the signed-in user's list, or on the list of the user its `user_id` names,
//! which only an admin may name, judged from the user record read for the request. Every change
//! goes through `Store::apply_list_changes`, which keeps the leaving table and the left records
//! right, and a change that succeeds redirects to the form's `back` when `safe_back` accepts it.

use super::{form_error, message, user_error_message};
use crate::error::AppError;
use crate::titles::{ensure_title, TitleRecord};
use crate::ui::html::{layout, list_form, title_list, view_switch, Nav};
use crate::ui::http::{page, read_form, redirect, safe_back, Form, FormError, MAX_FORM_BYTES};
use crate::ui::model::{
    load_library, possessives, short_date, Card, CardStatus, Library, UNKNOWN_TITLE,
};
use crate::ui::Ctx;
use crate::users::{user_changes_guard, Role, UserError, UserRecord};
use crate::vfs::MediaType;
use crate::wanted::is_regular_episode;
use crate::watch_state::{TitleWatch, MOVIE_ITEM};
use crate::watchlist::{
    counts_as_finished, movie_entry_finished, new_entry, show_probably_finished_from, EntryOrigin,
    LeftReason, LeftRecord, ListChange, ListEntry,
};
use dav_server::body::Body;
use hyper::{Request, Response, StatusCode};
use maud::html;
use std::collections::HashMap;
use tracing::{info, warn};

/// The page.
const WATCHLIST: &str = "/ui/watchlist";

/// The words of a link to the page.
const TO_WATCHLIST: &str = "Go to your watchlist.";

/// What the add says when it has no details for the title. `ensure_title` cannot tell a title
/// TMDB does not know from a TMDB outage, so the sentence covers both.
const TITLE_UNREADABLE: &str =
    "That title could not be found, or its details could not be read. Try again.";

/// Whether a path is one of the list routes.
pub(crate) fn is_list_path(path: &str) -> bool {
    action_of(path).is_some()
}

/// What a list route does.
#[derive(Clone, Copy)]
enum Action {
    Add,
    Remove,
    Keep,
}

fn action_of(path: &str) -> Option<Action> {
    match path {
        "/ui/list/add" => Some(Action::Add),
        "/ui/list/remove" => Some(Action::Remove),
        "/ui/list/keep" => Some(Action::Keep),
        _ => None,
    }
}

/// Answer `POST /ui/list/add`, `/ui/list/remove` or `/ui/list/keep`. The form names the title
/// (`media_type` and `tmdb_id`), `keep` is `0` or `1` for the keep route, and `user_id` and `back`
/// are optional. A title or `keep` the form gets wrong answers 400 before anything is read.
pub(crate) async fn change<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let Some(action) = action_of(req.uri().path()) else {
        return super::not_found(Some(&ctx.user));
    };
    let form = match read_form(req.into_body(), MAX_FORM_BYTES).await {
        Ok(form) => form,
        Err(e) => return form_error(e, Some(&ctx.user), WATCHLIST, TO_WATCHLIST),
    };
    let malformed = || {
        let (back, to) = way_back(&form);
        form_error(FormError::Malformed, Some(&ctx.user), back, to)
    };
    let Some((media_type, tmdb_id)) = form.title() else {
        return malformed();
    };
    let keep = match (action, form.get("keep")) {
        (Action::Keep, Some("1")) => true,
        (Action::Keep, Some("0")) => false,
        (Action::Keep, _) => return malformed(),
        _ => false,
    };
    let user = match whose_list(&ctx, &form).await {
        Ok(user) => user,
        Err(why) => return refused(&ctx, why),
    };
    let title = format!("{} {tmdb_id}", kind(&media_type));
    let done = match action {
        Action::Add => add(&ctx, &user, media_type, tmdb_id).await,
        Action::Remove => {
            let before = stored_entry(&ctx, &user, &media_type, tmdb_id).await;
            let change = ListChange::Remove {
                user_id: user.id.clone(),
                media_type,
                tmdb_id,
                reason: LeftReason::Removed,
            };
            let done = apply(&ctx, change).await;
            if done.is_ok() && before.is_some() {
                info!(
                    "User {} removed {title} from the list of {}",
                    ctx.user.id, user.id
                );
            }
            done
        }
        Action::Keep => {
            let before = stored_entry(&ctx, &user, &media_type, tmdb_id).await;
            let change = ListChange::SetKeep {
                user_id: user.id.clone(),
                media_type,
                tmdb_id,
                keep,
            };
            let done = apply(&ctx, change).await;
            if done.is_ok() && before.is_some_and(|e| e.keep_forever != keep) {
                if keep {
                    info!(
                        "User {} kept {title} forever on the list of {}",
                        ctx.user.id, user.id
                    );
                } else {
                    info!(
                        "User {} stopped keeping {title} on the list of {}",
                        ctx.user.id, user.id
                    );
                }
            }
            done
        }
    };
    match done {
        Ok(()) => redirect(safe_back(form.get("back"), WATCHLIST)),
        Err(why) => refused(&ctx, why),
    }
}

/// The link a refused list form offers: back to the page the form came from, which its `back`
/// names when that is a path on this site, else to the watchlist.
fn way_back(form: &Form) -> (&str, &'static str) {
    match safe_back(form.get("back"), "") {
        "" => (WATCHLIST, TO_WATCHLIST),
        back => (back, "Back to the page you came from."),
    }
}

fn kind(media_type: &MediaType) -> &'static str {
    match media_type {
        MediaType::Movie => "movie",
        MediaType::Show => "show",
    }
}

/// `user`'s entry for the title as the store holds it just before a change, so the change's log
/// line is written only when it changed something. A change another request makes in between can
/// make that line wrong; the change itself is applied by the store either way.
async fn stored_entry(
    ctx: &Ctx,
    user: &UserRecord,
    media_type: &MediaType,
    tmdb_id: u64,
) -> Option<ListEntry> {
    ctx.app
        .store
        .all_list_entries()
        .await
        .into_iter()
        .find(|e| e.user_id == user.id && e.media_type == *media_type && e.tmdb_id == tmdb_id)
}

/// Why a list change was not made.
enum Refused {
    /// A user who is not an admin named another user's list.
    NotYours,
    /// An admin named a user who does not exist.
    NoSuchUser,
    /// The add has no details for the title.
    NoTitle,
    /// The store failed; the failure was logged where it happened.
    Unsaved,
    /// What the change is decided from could not be read; the failure was logged where it
    /// happened, and nothing was written.
    Unreadable,
}

/// The page that says why a list change was not made.
fn refused(ctx: &Ctx, why: Refused) -> Response<Body> {
    let (status, heading, text) = match why {
        Refused::NotYours => (
            StatusCode::FORBIDDEN,
            "Not your list",
            "Only an admin can change another user's list.",
        ),
        Refused::NoSuchUser => (
            StatusCode::NOT_FOUND,
            "User not found",
            user_error_message(&UserError::NotFound),
        ),
        Refused::NoTitle => (StatusCode::NOT_FOUND, "Title not found", TITLE_UNREADABLE),
        Refused::Unsaved => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Change not saved",
            "The change could not be saved. Try again.",
        ),
        Refused::Unreadable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Library unavailable",
            "The library could not be read. Try again.",
        ),
    };
    message(
        status,
        Some(&ctx.user),
        heading,
        html! { (text) " " a href=(WATCHLIST) { (TO_WATCHLIST) } },
    )
}

/// The user whose list the form changes: the one its `user_id` names, else the signed-in user.
/// Naming anyone else is refused unless the signed-in user is an admin, and an admin naming a user
/// who does not exist is refused too.
async fn whose_list(ctx: &Ctx, form: &Form) -> Result<UserRecord, Refused> {
    let named = form.get("user_id").filter(|id| !id.is_empty());
    match named {
        None => Ok(ctx.user.clone()),
        Some(id) if id == ctx.user.id => Ok(ctx.user.clone()),
        Some(_) if ctx.user.role != Role::Admin => Err(Refused::NotYours),
        Some(id) => ctx
            .app
            .store
            .get_user(id.to_string())
            .await
            .ok_or(Refused::NoSuchUser),
    }
}

/// Log a store failure of a list change at warn, and refuse the change.
fn unsaved(e: &AppError) -> Refused {
    warn!("A change to a watchlist could not be saved: {e}");
    Refused::Unsaved
}

async fn apply(ctx: &Ctx, change: ListChange) -> Result<(), Refused> {
    ctx.app
        .store
        .apply_list_changes(vec![change], ctx.now)
        .await
        .map_err(|e| unsaved(&e))
}

/// Put a title on `user`'s list, as added in the UI.
///
/// The title's details come first, from `ensure_title`, so the add makes no TMDB request while it
/// holds the user-changes lock. Under that lock it reads the user's watch state and writes the
/// entry, which counts watching from now when the title `counts_as_finished`; a Jellyfin link's
/// reading cannot fall between the two. When that watch state cannot be read the add is refused
/// ([`Refused::Unreadable`]) and writes nothing. A title already on the list changes nothing. A
/// new entry clears the title's fetch misses and wakes the reconcile job and the episode monitor,
/// so the fetch starts at once.
async fn add(
    ctx: &Ctx,
    user: &UserRecord,
    media_type: MediaType,
    tmdb_id: u64,
) -> Result<(), Refused> {
    let store = &ctx.app.store;
    let tmdb = &ctx.app.tmdb_client;
    let Some(record) = ensure_title(store, tmdb, media_type.clone(), tmdb_id, ctx.now).await else {
        return Err(Refused::NoTitle);
    };
    let counts_from = {
        let _guard = user_changes_guard().await;
        let lists = store.list_snapshot().await.map_err(|e| unsaved(&e))?;
        let listed = lists
            .entries
            .iter()
            .any(|e| e.user_id == user.id && e.media_type == media_type && e.tmdb_id == tmdb_id);
        if listed {
            return Ok(());
        }
        // An unread watch state taken for none would make a finished title look unwatched.
        let watch = store
            .try_get_watch(user.id.clone(), media_type.clone(), tmdb_id)
            .await
            .map_err(|e| {
                warn!("A list add could not read the user's watch state: {e}");
                Refused::Unreadable
            })?;
        let finished = counts_as_finished(watch.as_ref(), &media_type, Some(&record));
        let entry = new_entry(
            &user.id,
            media_type.clone(),
            tmdb_id,
            EntryOrigin::Ui,
            ctx.now,
            finished,
        );
        let counts_from = entry.counts_from;
        apply(ctx, ListChange::Add(entry)).await?;
        counts_from
    };
    info!(
        "User {} added {} {tmdb_id} to the list of {}{}",
        ctx.user.id,
        kind(&media_type),
        user.id,
        if counts_from.is_some() {
            ", counting watching from now"
        } else {
            ""
        }
    );
    if let Err(e) = store.clear_fetch_misses_for(media_type, tmdb_id).await {
        warn!("The fetch misses of a title just added could not be cleared: {e}");
    }
    ctx.app
        .reconcile_nudge
        .send_modify(|n| *n = n.wrapping_add(1));
    Ok(())
}

// ── the page ─────────────────────────────────────────────────────────────────

/// How far back the page looks for titles that left the list.
const LEFT_SHOWN_SECS: u64 = 7 * 86_400;

/// What a kept entry says when its user has finished the title. Clearing the mark puts the entry
/// back under the normal rules, so it comes off as finished: a movie at the next list maintenance,
/// a show at the next episode check, which decides by the aired episodes rather than this page's
/// estimate.
const KEPT_FINISHED: &str = "Finished. It stays because it is kept forever.";

pub(crate) fn is_watchlist_path(path: &str) -> bool {
    path == WATCHLIST
}

/// A title that left the user's list, as the page says it.
struct LeftLine {
    title: (MediaType, u64),
    name: String,
    /// "You removed it on 20 Nov." or "You finished it on 20 Nov."
    why: String,
    /// What happens to the title now.
    fate: String,
    put_back: bool,
}

/// Answer `GET /ui/watchlist`: the signed-in user's entries in the shared title list, each with
/// their progress and how it got there, then the titles that left their list in the last seven
/// days.
pub(crate) async fn handle(ctx: Ctx) -> Response<Body> {
    let library = match load_library(&ctx.app, &ctx.config).await {
        Ok(library) => library,
        Err(e) => {
            warn!("The watchlist page could not read the library: {e}");
            return message(
                StatusCode::SERVICE_UNAVAILABLE,
                Some(&ctx.user),
                "Watchlist unavailable",
                html! { "The library could not be read. Try again. " a href=(WATCHLIST) { "Back to your watchlist." } },
            );
        }
    };
    let cards = my_cards(&ctx, &library).await;
    let left = left_lines(&ctx, &library).await;
    page(
        StatusCode::OK,
        layout(
            "My watchlist",
            Some(&ctx.user),
            Nav::Watchlist,
            html! {
                h1 { "My watchlist" }
                @if cards.is_empty() {
                    p.dim {
                        "Nothing is on your list yet. " a href="/ui/search" { "Search" }
                        " for a film or show to add it."
                    }
                } @else {
                    div.toolbar {
                        span.dim { (count_text(cards.len())) }
                        (view_switch())
                    }
                    (title_list(&cards, WATCHLIST))
                }
                @if !left.is_empty() {
                    section.left {
                        h2 { "Left your list in the last 7 days" }
                        ul {
                            @for line in &left {
                                li {
                                    span.name { (line.name) }
                                    " " (line.why) " " (line.fate)
                                    @if line.put_back {
                                        " "
                                        (list_form("/ui/list/add", &line.title, &[], WATCHLIST, "Put back", false))
                                    }
                                }
                            }
                        }
                    }
                }
            },
        ),
    )
}

/// "1 title", "3 titles".
fn count_text(n: usize) -> String {
    format!("{n} title{}", if n == 1 { "" } else { "s" })
}

/// The cards of the titles on the signed-in user's list, in the library's order, each with the
/// user's progress and how the entry got there. A kept entry whose title the user has finished
/// says so.
async fn my_cards(ctx: &Ctx, library: &Library) -> Vec<Card> {
    let store = &ctx.app.store;
    let mine: HashMap<(MediaType, u64), &ListEntry> = library
        .lists()
        .entries
        .iter()
        .filter(|e| e.user_id == ctx.user.id)
        .map(|e| ((e.media_type.clone(), e.tmdb_id), e))
        .collect();
    let mut cards = Vec::with_capacity(mine.len());
    for mut card in library.cards(&ctx.user) {
        let Some(entry) = card.title_ref.as_ref().and_then(|t| mine.get(t)) else {
            continue;
        };
        let (media_type, id) = (entry.media_type.clone(), entry.tmdb_id);
        let watch = store
            .get_watch(ctx.user.id.clone(), media_type.clone(), id)
            .await;
        let record = match media_type {
            MediaType::Show => store.get_title(MediaType::Show, id).await,
            MediaType::Movie => None,
        };
        card.notes
            .push(progress_text(media_type, watch.as_ref(), record.as_ref()));
        card.notes
            .push(listed_since(entry, Whose::Yours, "your list"));
        if entry.keep_forever && finished(entry, watch.as_ref(), record.as_ref()) {
            card.notes.push(KEPT_FINISHED.to_string());
        }
        cards.push(card);
    }
    cards
}

/// Whether `entry` would come off as finished were it not kept forever, counting the plays the
/// list maintenance and the episode monitor count: a movie `movie_entry_finished` judges played
/// (for an entry the user did not make by starting it, a play at or after the entry and its
/// `counts_from`), or a show `show_probably_finished_from` judges done from its title record over
/// the plays at or after the entry's `counts_from`.
fn finished(entry: &ListEntry, watch: Option<&TitleWatch>, record: Option<&TitleRecord>) -> bool {
    match entry.media_type {
        MediaType::Movie => movie_entry_finished(entry, watch),
        MediaType::Show => show_probably_finished_from(watch, entry.counts_from, record),
    }
}

/// The titles that left the signed-in user's list in the last seven days, newest first: why each
/// left, and what happens to it now.
async fn left_lines(ctx: &Ctx, library: &Library) -> Vec<LeftLine> {
    let since = ctx.now.saturating_sub(LEFT_SHOWN_SECS);
    let mut left: Vec<&LeftRecord> = library
        .lists()
        .left
        .iter()
        .filter(|l| l.user_id == ctx.user.id && l.left_at >= since)
        .collect();
    left.sort_by(|a, b| {
        b.left_at
            .cmp(&a.left_at)
            .then_with(|| (&a.media_type, a.tmdb_id).cmp(&(&b.media_type, b.tmdb_id)))
    });
    let mut lines = Vec::with_capacity(left.len());
    for l in left {
        let title = (l.media_type.clone(), l.tmdb_id);
        let card = library.card(title.clone(), &ctx.user);
        // Back on the list since, so it is among the entries.
        if card.as_ref().is_some_and(|c| c.on_my_list) {
            continue;
        }
        let day = short_date(l.left_at);
        let why = match l.reason {
            LeftReason::Removed => format!("You removed it on {day}."),
            LeftReason::Finished => format!("You finished it on {day}."),
        };
        let (fate, put_back) = fate_of(card.as_ref());
        let name = match card {
            Some(card) => card.title,
            None => ctx
                .app
                .store
                .get_title(title.0.clone(), title.1)
                .await
                .map(|r| r.title)
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| UNKNOWN_TITLE.to_string()),
        };
        lines.push(LeftLine {
            title,
            name,
            why,
            fate,
            put_back,
        });
    }
    lines
}

/// What happens to a title that left the list, given its card (none when the library neither
/// holds nor lists it), and whether it can be put back. A title another user lists stays, and so
/// does a collection; any other is leaving or already gone, and "Put back" lists it again. A
/// title's page says the same of a title nobody lists.
pub(crate) fn fate_of(card: Option<&Card>) -> (String, bool) {
    match card {
        Some(c) if !c.lister_names.is_empty() => {
            let lists = if c.lister_names.len() == 1 {
                "list"
            } else {
                "lists"
            };
            (
                format!(
                    "It stays, because it is on {} {lists}.",
                    possessives(&c.lister_names)
                ),
                false,
            )
        }
        Some(Card {
            status: CardStatus::Leaving { on },
            ..
        }) => (
            format!("It is on no list and leaves on {}.", short_date(*on)),
            true,
        ),
        Some(Card {
            status: CardStatus::Collection,
            ..
        }) => (
            "It is on no list, but stays because it holds several films.".to_string(),
            false,
        ),
        Some(Card {
            status: CardStatus::NotInLibrary,
            ..
        })
        | None => ("It is no longer in the library.".to_string(), true),
        Some(_) => ("It is on no list.".to_string(), true),
    }
}

/// Whose entry a sentence speaks of, from where the reader stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Whose {
    /// The reader's own entry.
    Yours,
    /// Another user's.
    Theirs,
}

/// How an entry got onto its user's list, as the ending of the sentence that gives the day it was
/// added ([`listed_since`]): "added here", "added when you started watching it", "added from
/// Trakt", "added when DMM was set up", or "because it was added at the debrid service". An entry
/// added on these pages may have been added by an admin for its user, so that ending names no one.
pub(crate) fn origin_text(entry: &ListEntry, whose: Whose) -> String {
    let who = match whose {
        Whose::Yours => "you",
        Whose::Theirs => "they",
    };
    match entry.origin {
        EntryOrigin::Ui => "added here".to_string(),
        EntryOrigin::StartedWatching => format!("added when {who} started watching it"),
        EntryOrigin::Trakt => "added from Trakt".to_string(),
        EntryOrigin::Setup => "added when DMM was set up".to_string(),
        EntryOrigin::DirectAdd => "because it was added at the debrid service".to_string(),
    }
}

/// Since when an entry is on its user's list and how it got there, with the day once: "On your
/// list since 3 Dec, added here." `list` names the list, such as "your list" or "Jo's list".
pub(crate) fn listed_since(entry: &ListEntry, whose: Whose, list: &str) -> String {
    format!(
        "On {list} since {}, {}.",
        short_date(entry.added_at),
        origin_text(entry, whose)
    )
}

/// How far the user has got with a title. A movie is "Watched", "Partway through" or "Not
/// started". A show counts the regular episodes watched to the end, out of those the title record
/// says have aired, or out of its episode count when it has no aired count; a count of zero is no
/// count, and specials are not counted. It is never out of fewer than were watched: a watched
/// episode has aired, though a record fetched days ago may not know it yet.
pub(crate) fn progress_text(
    media_type: MediaType,
    watch: Option<&TitleWatch>,
    title: Option<&TitleRecord>,
) -> String {
    let watched = watch.map(|w| w.watched(None)).unwrap_or_default();
    match media_type {
        MediaType::Movie => {
            if watched.contains(&MOVIE_ITEM) {
                "Watched"
            } else if watch.is_some_and(|w| w.items.iter().any(|i| i.position_secs > 0)) {
                "Partway through"
            } else {
                "Not started"
            }
        }
        .to_string(),
        MediaType::Show => {
            let n = watched.iter().filter(|e| is_regular_episode(e)).count();
            let out_of = title.and_then(|t| t.aired_episode_count.or(t.episode_count));
            match out_of.filter(|c| *c > 0) {
                _ if n == 0 => "Not started".to_string(),
                Some(count) => {
                    let count = usize::try_from(count).unwrap_or(usize::MAX).max(n);
                    format!("{n} of {count} watched")
                }
                None => format!("{n} watched"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::html::wording::assert_wording;
    use crate::watch_state::ItemWatch;
    use crate::watchlist::new_entry;

    /// 2 November 2026, 12:00 UTC.
    const NOV_2: u64 = 1_793_620_800;

    fn entry(origin: EntryOrigin, added_at: u64) -> ListEntry {
        new_entry(
            "a1b2c3d4e5f60718",
            MediaType::Movie,
            1,
            origin,
            added_at,
            false,
        )
    }

    /// A watch state with each of `items` played to the end.
    fn watch_of(items: &[(u32, u32)]) -> TitleWatch {
        let mut w = TitleWatch::default();
        for (season, episode) in items {
            w.apply(ItemWatch {
                season: *season,
                episode: *episode,
                played: true,
                position_secs: 0,
                last_played_at: Some(NOV_2),
            });
        }
        w
    }

    fn title_with_episodes(n: u32) -> TitleRecord {
        TitleRecord {
            title: "Show".into(),
            year: None,
            status: None,
            overview: String::new(),
            poster_path: None,
            imdb_id: None,
            episode_count: Some(n),
            fetched_at: 1,
            ..Default::default()
        }
    }

    // ── the list routes ───────────────────────────────────────────────────────

    use crate::app_state::AppState;
    use crate::store::{episode_slot, movie_slot, Store};
    use crate::tmdb_client::ShowStatus;
    use crate::ui::model::test_support::{hold, list};
    use crate::ui::test_support::*;
    use crate::ui::UiService;
    use crate::users::{Role, UserRecord};
    use crate::watch_state::WatchUpdate;
    use crate::watchlist::{LeftReason, LeftRecord, ListChange};
    use dav_server::body::Body;
    use hyper::{Response, StatusCode};
    use std::time::Duration;

    /// A UI after setup over an empty library with one user, Sam, who is not an admin and is
    /// signed in with `token`.
    struct Fixture {
        ui: UiService,
        store: Store,
        app: AppState,
        sam: UserRecord,
        token: String,
    }

    async fn fixture() -> Fixture {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let sam = person(&f.store, "Sam", Role::User).await;
        let token = session(&f.store, &sam).await;
        Fixture {
            ui: f.ui,
            store: f.store,
            app: f.app,
            sam,
            token,
        }
    }

    /// The title record TMDB gives, fetched just now, so an add asks TMDB nothing.
    async fn known(
        store: &Store,
        media_type: MediaType,
        id: u64,
        name: &str,
        status: Option<ShowStatus>,
        episode_count: Option<u32>,
    ) {
        let rec = TitleRecord {
            title: name.into(),
            year: Some("2010".into()),
            status,
            overview: String::new(),
            poster_path: None,
            imdb_id: Some(format!("tt{id:07}")),
            episode_count,
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        };
        store.put_title(media_type, id, rec).await.unwrap();
    }

    /// `user` played each of `items` of the title to the end, at `at`.
    async fn played(
        store: &Store,
        user: &UserRecord,
        media_type: MediaType,
        id: u64,
        items: &[(u32, u32)],
        at: u64,
    ) {
        let updates = items
            .iter()
            .map(|(season, episode)| WatchUpdate {
                media_type: media_type.clone(),
                tmdb_id: id,
                item: ItemWatch {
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

    type Lists = (Vec<ListEntry>, Vec<LeftRecord>, Vec<(MediaType, u64, u64)>);

    impl Fixture {
        async fn post(&self, path: &str, form: &str) -> Response<Body> {
            self.ui.handle(signed(post(path, form), &self.token)).await
        }

        async fn post_as(&self, token: &str, path: &str, form: &str) -> Response<Body> {
            self.ui.handle(signed(post(path, form), token)).await
        }

        /// The watchlist page as Sam sees it.
        async fn page(&self) -> (StatusCode, String) {
            let resp = self
                .ui
                .handle(signed(get("/ui/watchlist"), &self.token))
                .await;
            (resp.status(), body_text(resp).await)
        }

        /// The entries, the left records and the leaving times.
        async fn lists(&self) -> Lists {
            (
                self.store.all_list_entries().await,
                self.store.all_left().await,
                self.store.all_leaving().await,
            )
        }

        fn entry_of(&self, entries: &[ListEntry], user: &UserRecord, id: u64) -> Option<ListEntry> {
            entries
                .iter()
                .find(|e| e.user_id == user.id && e.tmdb_id == id)
                .cloned()
        }

        /// What a POST as Sam logs at info level or above.
        async fn logged(&self, path: &str, form: &str) -> String {
            let (_, logs) =
                crate::test_log::capture_async(tracing::Level::INFO, self.post(path, form)).await;
            assert!(!logs.contains(&self.token), "{logs}");
            logs
        }
    }

    // Fix round 1, finding 2
    #[tokio::test]
    async fn a_remove_or_a_keep_is_logged_only_when_it_changed_an_entry() {
        let f = fixture().await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let sam = &f.sam.id;
        let kept = format!("User {sam} kept movie 1 forever on the list of {sam}");
        let unkept = format!("User {sam} stopped keeping movie 1 on the list of {sam}");
        let removed = format!("User {sam} removed movie 1 from the list of {sam}");

        let keep = "media_type=m&tmdb_id=1&keep=1";
        let logs = f.logged("/ui/list/keep", keep).await;
        assert!(logs.contains(&kept), "{logs}");
        let logs = f.logged("/ui/list/keep", keep).await;
        assert!(!logs.contains("kept movie 1"), "already kept: {logs}");
        let stop = "media_type=m&tmdb_id=1&keep=0";
        let logs = f.logged("/ui/list/keep", stop).await;
        assert!(logs.contains(&unkept), "{logs}");
        let logs = f.logged("/ui/list/keep", stop).await;
        assert!(!logs.contains("stopped keeping"), "not kept: {logs}");
        let logs = f
            .logged("/ui/list/keep", "media_type=m&tmdb_id=9&keep=1")
            .await;
        assert!(!logs.contains("kept movie 9"), "not on the list: {logs}");

        let logs = f.logged("/ui/list/remove", "media_type=m&tmdb_id=9").await;
        assert!(!logs.contains("removed movie 9"), "not on the list: {logs}");
        let logs = f.logged("/ui/list/remove", "media_type=m&tmdb_id=1").await;
        assert!(logs.contains(&removed), "{logs}");
        let logs = f.logged("/ui/list/remove", "media_type=m&tmdb_id=1").await;
        assert!(!logs.contains("removed movie 1"), "already gone: {logs}");
    }

    #[tokio::test]
    async fn adding_a_title_lists_it_as_a_ui_entry_and_wakes_the_reconcile_job() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 27205, "Inception", None, None).await;
        let mut woken = f.app.reconcile_nudge.subscribe();
        let resp = f
            .post(
                "/ui/list/add",
                "media_type=m&tmdb_id=27205&back=/ui/search?q=inception",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()["location"], "/ui/search?q=inception");
        tokio::time::timeout(Duration::from_secs(1), woken.changed())
            .await
            .expect("the reconcile job is woken")
            .unwrap();
        let entries = f.store.all_list_entries().await;
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(
            (e.origin, e.user_id.as_str(), e.counts_from),
            (EntryOrigin::Ui, f.sam.id.as_str(), None)
        );
        assert_eq!((e.media_type.clone(), e.tmdb_id), (MediaType::Movie, 27205));
        assert!(!e.keep_forever);
    }

    #[tokio::test]
    async fn adding_a_movie_the_user_has_already_watched_starts_a_rewatch() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        played(&f.store, &f.sam, MediaType::Movie, 1, &[(0, 0)], 1_000).await;
        let before = crate::now_unix_secs();
        let resp = f.post("/ui/list/add", "media_type=m&tmdb_id=1").await;
        let after = crate::now_unix_secs();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let e = f.store.all_list_entries().await.remove(0);
        assert!((before..=after).contains(&e.added_at), "{}", e.added_at);
        assert_eq!(e.counts_from, Some(e.added_at));
        // The next list maintenance does not take it off for the play before the add.
        crate::watchlist::maintain_lists(&f.store, after + 60)
            .await
            .unwrap();
        assert_eq!(f.store.all_list_entries().await, vec![e]);
        assert!(f.store.all_left().await.is_empty());
        // A movie the user has not finished counts every play.
        known(&f.store, MediaType::Movie, 2, "Bravo", None, None).await;
        f.post("/ui/list/add", "media_type=m&tmdb_id=2").await;
        let entries = f.store.all_list_entries().await;
        assert_eq!(f.entry_of(&entries, &f.sam, 2).unwrap().counts_from, None);
    }

    // Notes, "Tests the brief does not list"
    #[tokio::test]
    async fn adding_a_show_the_user_has_watched_an_episode_of_with_no_episode_count_counts_from_now(
    ) {
        let f = fixture().await;
        known(
            &f.store,
            MediaType::Show,
            5,
            "Echo",
            Some(ShowStatus::Returning),
            None,
        )
        .await;
        played(&f.store, &f.sam, MediaType::Show, 5, &[(1, 1)], 1_000).await;
        let resp = f.post("/ui/list/add", "media_type=s&tmdb_id=5").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let e = f.store.all_list_entries().await.remove(0);
        assert_eq!(e.counts_from, Some(e.added_at));
        // A record that can judge the show, and a show the user is partway through, counts every
        // play.
        known(
            &f.store,
            MediaType::Show,
            6,
            "Foxtrot",
            Some(ShowStatus::Returning),
            Some(10),
        )
        .await;
        played(&f.store, &f.sam, MediaType::Show, 6, &[(1, 1)], 1_000).await;
        f.post("/ui/list/add", "media_type=s&tmdb_id=6").await;
        let entries = f.store.all_list_entries().await;
        assert_eq!(f.entry_of(&entries, &f.sam, 6).unwrap().counts_from, None);
        // An ended show with every episode watched counts from now.
        known(
            &f.store,
            MediaType::Show,
            7,
            "Golf",
            Some(ShowStatus::Ended),
            Some(2),
        )
        .await;
        played(
            &f.store,
            &f.sam,
            MediaType::Show,
            7,
            &[(1, 1), (1, 2)],
            1_000,
        )
        .await;
        f.post("/ui/list/add", "media_type=s&tmdb_id=7").await;
        let entries = f.store.all_list_entries().await;
        let golf = f.entry_of(&entries, &f.sam, 7).unwrap();
        assert_eq!(golf.counts_from, Some(golf.added_at));
    }

    /// An add decides from the user's watch state whether the entry counts from now. When that
    /// state cannot be read, the add answers 503 and writes no entry, since an entry made as if the
    /// title were unwatched could come off at once for a play made before it.
    #[tokio::test]
    async fn an_add_whose_watch_state_cannot_be_read_gives_503_and_no_entry() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        f.store
            .put_raw_watch_row(&f.sam.id, MediaType::Movie, 1, b"not a watch state");
        let resp = f.post("/ui/list/add", "media_type=m&tmdb_id=1").await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(
            body.contains("The library could not be read. Try again."),
            "{body}"
        );
        assert_wording(&body);
        assert!(f.store.all_list_entries().await.is_empty());
    }

    #[tokio::test]
    async fn adding_clears_the_titles_fetch_misses() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        known(&f.store, MediaType::Show, 2, "Bravo", None, Some(4)).await;
        for slot in [
            movie_slot(1),
            episode_slot(2, 1, 1),
            episode_slot(2, 1, 2),
            movie_slot(3),
        ] {
            f.store.record_fetch_miss(slot, 50).await.unwrap();
        }
        f.post("/ui/list/add", "media_type=m&tmdb_id=1").await;
        let misses = f.store.all_fetch_misses().await;
        assert!(!misses.contains_key(&movie_slot(1)));
        assert_eq!(misses.len(), 3);
        f.post("/ui/list/add", "media_type=s&tmdb_id=2").await;
        let misses: Vec<String> = f.store.all_fetch_misses().await.into_keys().collect();
        assert_eq!(misses, vec![movie_slot(3)]);
    }

    #[tokio::test]
    async fn adding_twice_keeps_one_entry_and_its_first_added_time() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        f.post("/ui/list/add", "media_type=m&tmdb_id=1").await;
        let first = f.store.all_list_entries().await;
        assert_eq!(first.len(), 1);
        f.post("/ui/list/add", "media_type=m&tmdb_id=1").await;
        assert_eq!(f.store.all_list_entries().await, first);

        // An entry from elsewhere, kept forever, stays as it was, and its title's misses stay too.
        let mut kept = crate::watchlist::new_entry(
            &f.sam.id,
            MediaType::Movie,
            2,
            EntryOrigin::Setup,
            10,
            false,
        );
        kept.keep_forever = true;
        f.store
            .apply_list_changes(vec![ListChange::Add(kept.clone())], 10)
            .await
            .unwrap();
        known(&f.store, MediaType::Movie, 2, "Bravo", None, None).await;
        f.store.record_fetch_miss(movie_slot(2), 50).await.unwrap();
        let woken = f.app.reconcile_nudge.subscribe();
        let resp = f.post("/ui/list/add", "media_type=m&tmdb_id=2").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let entries = f.store.all_list_entries().await;
        assert_eq!(entries.len(), 2);
        assert_eq!(f.entry_of(&entries, &f.sam, 2), Some(kept));
        assert!(f
            .store
            .all_fetch_misses()
            .await
            .contains_key(&movie_slot(2)));
        assert!(!woken.has_changed().unwrap());
    }

    #[tokio::test]
    async fn a_user_cannot_change_another_users_list_but_an_admin_can() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let alex_token = session(&f.store, &alex).await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        known(&f.store, MediaType::Movie, 2, "Bravo", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let before = f.lists().await;
        let sam = &f.sam.id;
        for (path, form) in [
            (
                "/ui/list/add",
                format!("media_type=m&tmdb_id=2&user_id={sam}"),
            ),
            (
                "/ui/list/remove",
                format!("media_type=m&tmdb_id=1&user_id={sam}"),
            ),
            (
                "/ui/list/keep",
                format!("media_type=m&tmdb_id=1&keep=1&user_id={sam}"),
            ),
        ] {
            let resp = f.post_as(&jo_token, path, &form).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            assert_eq!(f.lists().await, before, "{path}");
        }
        // Naming herself is her own list.
        let resp = f
            .post_as(
                &jo_token,
                "/ui/list/add",
                &format!("media_type=m&tmdb_id=2&user_id={}", jo.id),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(f
            .entry_of(&f.store.all_list_entries().await, &jo, 2)
            .is_some());

        // An admin may change anyone's list.
        let resp = f
            .post_as(
                &alex_token,
                "/ui/list/add",
                &format!("media_type=m&tmdb_id=1&user_id={}", jo.id),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let e = f
            .entry_of(&f.store.all_list_entries().await, &jo, 1)
            .expect("Jo's entry");
        assert_eq!(e.origin, EntryOrigin::Ui);
        assert!(f
            .entry_of(&f.store.all_list_entries().await, &alex, 1)
            .is_none());
        let resp = f
            .post_as(
                &alex_token,
                "/ui/list/keep",
                &format!("media_type=m&tmdb_id=1&keep=1&user_id={sam}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let entries = f.store.all_list_entries().await;
        assert!(f.entry_of(&entries, &f.sam, 1).unwrap().keep_forever);
        let resp = f
            .post_as(
                &alex_token,
                "/ui/list/remove",
                &format!("media_type=m&tmdb_id=1&user_id={sam}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(f
            .entry_of(&f.store.all_list_entries().await, &f.sam, 1)
            .is_none());
    }

    // Notes, "Tests the brief does not list"
    #[tokio::test]
    async fn an_admin_naming_an_unknown_user_gets_404_and_nothing_changes() {
        let f = fixture().await;
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let alex_token = session(&f.store, &alex).await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let before = f.lists().await;
        for (path, extra) in [
            ("/ui/list/add", ""),
            ("/ui/list/remove", ""),
            ("/ui/list/keep", "&keep=1"),
        ] {
            let form = format!("media_type=m&tmdb_id=1&user_id=ffffffffffffffff{extra}");
            let resp = f.post_as(&alex_token, path, &form).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            let body = body_text(resp).await;
            assert!(body.contains("That user no longer exists."), "{body}");
            assert_wording(&body);
            assert_eq!(f.lists().await, before, "{path}");
        }
    }

    // Notes, "Tests the brief does not list"
    #[tokio::test]
    async fn a_user_demoted_from_admin_while_signed_in_gets_403_when_naming_another_user() {
        let f = fixture().await;
        person(&f.store, "Alex", Role::Admin).await;
        let kim = person(&f.store, "Kim", Role::Admin).await;
        let kim_token = session(&f.store, &kim).await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        known(&f.store, MediaType::Movie, 2, "Bravo", None, None).await;
        let sam = &f.sam.id;
        let resp = f
            .post_as(
                &kim_token,
                "/ui/list/add",
                &format!("media_type=m&tmdb_id=1&user_id={sam}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "an admin may");
        crate::users::set_role(&f.store, &kim.id, Role::User)
            .await
            .unwrap();
        let before = f.lists().await;
        let resp = f
            .post_as(
                &kim_token,
                "/ui/list/add",
                &format!("media_type=m&tmdb_id=2&user_id={sam}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(f.lists().await, before);
    }

    #[tokio::test]
    async fn removing_records_why_and_starts_the_title_leaving_when_nobody_else_lists_it() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        hold(&f.store, MediaType::Movie, 1).await;
        hold(&f.store, MediaType::Movie, 2).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        list(&f.store, &f.sam, MediaType::Movie, 2, true).await;
        list(&f.store, &jo, MediaType::Movie, 2, false).await;
        let before = crate::now_unix_secs();
        for id in [1, 2] {
            let resp = f
                .post("/ui/list/remove", &format!("media_type=m&tmdb_id={id}"))
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(location(&resp), "/ui/watchlist");
        }
        let after = crate::now_unix_secs();
        let (entries, left, leaving) = f.lists().await;
        assert!(entries.iter().all(|e| e.user_id != f.sam.id), "{entries:?}");
        assert!(f.entry_of(&entries, &jo, 2).is_some());
        assert_eq!(left.len(), 2);
        for l in &left {
            assert_eq!(
                (l.user_id.as_str(), l.reason),
                (f.sam.id.as_str(), LeftReason::Removed)
            );
            assert!((before..=after).contains(&l.left_at));
        }
        // Only the title nobody else lists starts leaving.
        assert_eq!(leaving.len(), 1, "{leaving:?}");
        let (media_type, id, since) = leaving[0].clone();
        assert_eq!((media_type, id), (MediaType::Movie, 1));
        assert!((before..=after).contains(&since));
        // Removing a title that is not on the list changes nothing.
        let now = f.lists().await;
        let resp = f.post("/ui/list/remove", "media_type=m&tmdb_id=9").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(f.lists().await, now);
    }

    #[tokio::test]
    async fn keep_forever_can_be_set_and_cleared() {
        let f = fixture().await;
        hold(&f.store, MediaType::Movie, 1).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let kept = |lists: &Lists| lists.0[0].keep_forever;
        let resp = f
            .post("/ui/list/keep", "media_type=m&tmdb_id=1&keep=1")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(kept(&f.lists().await));
        let resp = f
            .post("/ui/list/keep", "media_type=m&tmdb_id=1&keep=0")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let lists = f.lists().await;
        assert!(!kept(&lists));
        // Nothing left the list and nothing started leaving.
        assert!(lists.1.is_empty() && lists.2.is_empty(), "{lists:?}");
        // A `keep` that is not 0 or 1, or none, changes nothing.
        for form in [
            "media_type=m&tmdb_id=1&keep=yes",
            "media_type=m&tmdb_id=1&keep=",
            "media_type=m&tmdb_id=1",
        ] {
            let resp = f.post("/ui/list/keep", form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{form}");
            assert_eq!(f.lists().await, lists, "{form}");
        }
        // Keeping a title that is not on the list adds nothing.
        let resp = f
            .post("/ui/list/keep", "media_type=m&tmdb_id=9&keep=1")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(f.lists().await, lists);
    }

    #[tokio::test]
    async fn put_back_cancels_the_leaving_time() {
        let f = fixture().await;
        hold(&f.store, MediaType::Movie, 1).await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        f.post("/ui/list/remove", "media_type=m&tmdb_id=1").await;
        let (_, left, leaving) = f.lists().await;
        assert_eq!((left.len(), leaving.len()), (1, 1));
        let resp = f
            .post("/ui/list/add", "media_type=m&tmdb_id=1&back=/ui/watchlist")
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let (entries, left, leaving) = f.lists().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].origin, EntryOrigin::Ui);
        assert!(left.is_empty(), "{left:?}");
        assert!(leaving.is_empty(), "{leaving:?}");
    }

    #[tokio::test]
    async fn a_back_path_outside_the_ui_falls_back_to_the_watchlist() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        for back in [
            "&back=https://evil.example",
            "&back=//evil.example",
            "&back=/Movies/x.mkv",
            // Fix round 1, finding 4: a backslash, sent as it is and escaped.
            "&back=/ui/\\evil.example",
            "&back=/ui/%5Cevil.example",
            "",
        ] {
            for (path, extra) in [
                ("/ui/list/add", ""),
                ("/ui/list/keep", "&keep=1"),
                ("/ui/list/remove", ""),
            ] {
                let resp = f
                    .post(path, &format!("media_type=m&tmdb_id=1{extra}{back}"))
                    .await;
                assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}{back}");
                assert_eq!(location(&resp), "/ui/watchlist", "{path}{back}");
            }
        }
        let resp = f
            .post(
                "/ui/list/add",
                "media_type=m&tmdb_id=1&back=/ui/library?show=mine",
            )
            .await;
        assert_eq!(location(&resp), "/ui/library?show=mine");
    }

    #[tokio::test]
    async fn a_title_id_that_is_not_a_number_answers_400_and_changes_nothing() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let before = f.lists().await;
        let woken = f.app.reconcile_nudge.subscribe();
        for title in [
            "media_type=m&tmdb_id=abc",
            "media_type=m&tmdb_id=-1",
            "media_type=m&tmdb_id=",
            // Fix round 1, finding 4: one past `u64::MAX`.
            "media_type=m&tmdb_id=18446744073709551616",
            "media_type=x&tmdb_id=1",
            "tmdb_id=1",
        ] {
            for (path, extra) in [
                ("/ui/list/add", ""),
                ("/ui/list/keep", "&keep=1"),
                ("/ui/list/remove", ""),
            ] {
                let resp = f.post(path, &format!("{title}{extra}")).await;
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path} {title}");
                assert_eq!(f.lists().await, before, "{path} {title}");
            }
        }
        assert!(!woken.has_changed().unwrap());
    }

    /// A list form that cannot be read says so and leads back to the page it came from when its
    /// `back` is a path on this site, and to the watchlist otherwise.
    #[tokio::test]
    async fn a_list_form_that_cannot_be_read_leads_back_to_the_page_it_came_from() {
        let f = fixture().await;
        for (form, back, to) in [
            (
                "media_type=m&tmdb_id=abc&back=/ui/library?show=mine",
                "/ui/library?show=mine",
                "Back to the page you came from.",
            ),
            (
                "media_type=m&tmdb_id=abc&back=https://evil.example",
                "/ui/watchlist",
                "Go to your watchlist.",
            ),
            (
                "media_type=m&tmdb_id=abc",
                "/ui/watchlist",
                "Go to your watchlist.",
            ),
            // Finding L-M4 of round 1: a dot segment, plain or percent-encoded, is no way back.
            (
                "media_type=m&tmdb_id=abc&back=/ui/../evil",
                "/ui/watchlist",
                "Go to your watchlist.",
            ),
            (
                "media_type=m&tmdb_id=abc&back=/ui/%252e%252E/evil",
                "/ui/watchlist",
                "Go to your watchlist.",
            ),
            ("media_type=%FF", "/ui/watchlist", "Go to your watchlist."),
        ] {
            let resp = f.post("/ui/list/add", form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{form}");
            let body = body_text(resp).await;
            assert!(
                body.contains(&format!(
                    r#"The form sent could not be read. <a href="{back}">{to}</a>"#
                )),
                "{form}: {body}"
            );
            assert!(!body.contains("evil"), "{form}: {body}");
            assert_wording(&body);
        }
    }

    // Notes ruling 4
    #[tokio::test]
    async fn an_add_for_a_title_tmdb_cannot_supply_answers_404_and_adds_nothing() {
        let f = fixture().await;
        let woken = f.app.reconcile_nudge.subscribe();
        // The test TMDB answers 404 to everything, and no record is stored.
        let resp = f.post("/ui/list/add", "media_type=m&tmdb_id=404").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                "That title could not be found, or its details could not be read. Try again."
            ),
            "{body}"
        );
        assert_wording(&body);
        assert!(f.store.all_list_entries().await.is_empty());
        assert!(!woken.has_changed().unwrap());
    }

    // Notes ruling 3
    #[tokio::test]
    async fn an_add_made_while_the_user_changes_lock_is_held_waits_for_it() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        let guard = crate::users::user_changes_guard().await;
        let adding = tokio::spawn({
            let ui = f.ui.clone();
            let req = signed(post("/ui/list/add", "media_type=m&tmdb_id=1"), &f.token);
            async move { ui.handle(req).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            f.store.all_list_entries().await.is_empty(),
            "the add waits for the lock"
        );
        drop(guard);
        let resp = tokio::time::timeout(Duration::from_secs(5), adding)
            .await
            .expect("the add finishes once the lock is free")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(f.store.all_list_entries().await.len(), 1);
    }

    // ── the page ──────────────────────────────────────────────────────────────

    use crate::ui::model::test_support::title as named;

    /// The part of `body` from the card that names `name` to the end of that card.
    fn card_of<'a>(body: &'a str, name: &str) -> &'a str {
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

    /// The line about `name` under "Left your list".
    fn left_line<'a>(body: &'a str, name: &str) -> Option<&'a str> {
        let section = body.split("<section class=\"left\"").nth(1)?;
        let section = section.split("</section>").next()?;
        section
            .split("<li>")
            .skip(1)
            .map(|li| li.split("</li>").next().unwrap())
            .find(|li| li.contains(name))
    }

    /// Whether `html` holds a "Put back" form for movie or show `id`.
    fn puts_back(html: &str, media: &str, id: u64) -> bool {
        html.contains(r#"action="/ui/list/add""#)
            && html.contains(&format!(r#"name="media_type" value="{media}""#))
            && html.contains(&format!(r#"name="tmdb_id" value="{id}""#))
            && html.contains(r#"name="back" value="/ui/watchlist""#)
            && html.contains(">Put back</button>")
    }

    /// Put a title on `user`'s list as `origin`, added at 10.
    async fn listed_as(
        store: &Store,
        user: &UserRecord,
        media_type: MediaType,
        id: u64,
        origin: EntryOrigin,
        keep: bool,
    ) {
        let mut e = new_entry(&user.id, media_type, id, origin, 10, false);
        e.keep_forever = keep;
        store
            .apply_list_changes(vec![ListChange::Add(e)], 10)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_watchlist_page_shows_each_entry_with_how_it_got_there_and_the_progress() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        named(&f.store, MediaType::Movie, 1, "Alpha", None).await;
        known(&f.store, MediaType::Show, 2, "Bravo", None, Some(10)).await;
        named(&f.store, MediaType::Movie, 3, "Charlie", None).await;
        named(&f.store, MediaType::Movie, 4, "Delta", None).await;
        hold(&f.store, MediaType::Movie, 1).await;
        hold(&f.store, MediaType::Show, 2).await;
        listed_as(
            &f.store,
            &f.sam,
            MediaType::Movie,
            1,
            EntryOrigin::Ui,
            false,
        )
        .await;
        listed_as(
            &f.store,
            &f.sam,
            MediaType::Show,
            2,
            EntryOrigin::Setup,
            false,
        )
        .await;
        listed_as(
            &f.store,
            &f.sam,
            MediaType::Movie,
            3,
            EntryOrigin::Trakt,
            true,
        )
        .await;
        listed_as(&f.store, &jo, MediaType::Show, 2, EntryOrigin::Ui, false).await;
        listed_as(&f.store, &jo, MediaType::Movie, 4, EntryOrigin::Ui, false).await;
        played(&f.store, &f.sam, MediaType::Movie, 1, &[(0, 0)], 1_000).await;
        played(
            &f.store,
            &f.sam,
            MediaType::Show,
            2,
            &[(0, 1), (1, 1), (1, 2), (1, 3)],
            1_000,
        )
        .await;

        let (status, body) = f.page().await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h1>My watchlist</h1>"), "{body}");
        assert!(body.contains("3 titles"), "{body}");
        assert!(
            body.contains(r#"<a class="current" href="/ui/watchlist" aria-current="page">"#),
            "{body}"
        );
        assert!(body.contains(r#"class="view-switch""#), "{body}");
        assert!(
            body.contains(r#"class="titles grid" data-back="/ui/watchlist""#),
            "{body}"
        );
        assert!(!body.contains("Delta"), "only Sam's titles: {body}");
        let day = short_date(10);
        let alpha = card_of(&body, "Alpha");
        assert!(alpha.contains(">Watched<"), "{alpha}");
        assert!(
            alpha.contains(&format!(
                r#"<p class="note">On your list since {day}, added here.</p>"#
            )),
            "{alpha}"
        );
        assert!(alpha.contains(">Keep forever</button>"), "{alpha}");
        assert!(alpha.contains(">Remove</button>"), "{alpha}");
        let bravo = card_of(&body, "Bravo");
        assert!(bravo.contains("3 of 10 watched"), "{bravo}");
        assert!(
            bravo.contains(&format!(
                "On your list since {day}, added when DMM was set up."
            )),
            "{bravo}"
        );
        assert!(bravo.contains("On your list and Jo's"), "{bravo}");
        let charlie = card_of(&body, "Charlie");
        assert!(charlie.contains("Not started"), "{charlie}");
        assert!(
            charlie.contains(&format!("On your list since {day}, added from Trakt.")),
            "{charlie}"
        );
        assert!(charlie.contains(">Stop keeping</button>"), "{charlie}");
        // Charlie is kept but not finished, so it says nothing about finishing.
        assert!(!body.contains("Finished. It stays"), "{body}");
        assert!(
            !body.contains("<section class=\"left\""),
            "nothing left: {body}"
        );
        // The page works under its content security policy and uses the library's words.
        for forbidden in [" style=", "onclick", "onerror", "onload", "<script>"] {
            assert!(!body.contains(forbidden), "{forbidden}");
        }
        let lower = body.to_lowercase();
        for word in ["torrent", "debrid", "cached", "account"] {
            assert!(!lower.contains(word), "{word}");
        }
        assert_wording(&body);
    }

    /// A title a user added at the debrid service is on their list because of that, which the card
    /// says in the words of the pages.
    #[tokio::test]
    async fn a_title_added_at_the_debrid_service_says_so_on_its_card() {
        let f = fixture().await;
        named(&f.store, MediaType::Movie, 1, "Alpha", None).await;
        hold(&f.store, MediaType::Movie, 1).await;
        listed_as(
            &f.store,
            &f.sam,
            MediaType::Movie,
            1,
            EntryOrigin::DirectAdd,
            false,
        )
        .await;
        let (_, body) = f.page().await;
        let day = short_date(10);
        assert!(
            card_of(&body, "Alpha").contains(&format!(
                "On your list since {day}, because it was added at the debrid service."
            )),
            "{body}"
        );
        assert_wording(&body);
    }

    #[tokio::test]
    async fn an_empty_watchlist_says_so_and_links_to_search() {
        let f = fixture().await;
        let (status, body) = f.page().await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(
                r#"<p class="dim">Nothing is on your list yet. <a href="/ui/search">Search</a> for a film or show to add it.</p>"#
            ),
            "{body}"
        );
        assert!(!body.contains("titles grid"), "{body}");
        assert_wording(&body);
    }

    #[tokio::test]
    async fn a_failed_read_of_the_lists_gives_503_and_no_entry() {
        let f = fixture().await;
        named(&f.store, MediaType::Movie, 1, "Alpha", None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = f.page().await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains("The library could not be read. Try again."),
            "{body}"
        );
        assert!(body.contains(r#"href="/ui/watchlist""#), "{body}");
        assert!(!body.contains("Alpha"), "{body}");
        assert_wording(&body);
    }

    #[tokio::test]
    async fn the_page_lists_what_left_in_the_last_seven_days_and_why() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let alex = person(&f.store, "Alex", Role::User).await;
        let now = crate::now_unix_secs();
        let day = 86_400;
        for (media_type, id, name) in [
            (MediaType::Movie, 1, "Alpha"),
            (MediaType::Movie, 2, "Bravo"),
            (MediaType::Movie, 3, "Charlie"),
            (MediaType::Show, 4, "Delta"),
            (MediaType::Movie, 5, "Echo"),
            (MediaType::Movie, 6, "Foxtrot"),
        ] {
            named(&f.store, media_type, id, name, None).await;
        }
        for id in [1, 2, 3, 5] {
            hold(&f.store, MediaType::Movie, id).await;
        }
        for id in [1, 2, 3, 5, 6] {
            list(&f.store, &f.sam, MediaType::Movie, id, false).await;
        }
        list(&f.store, &f.sam, MediaType::Show, 4, false).await;
        list(&f.store, &jo, MediaType::Movie, 1, false).await;
        list(&f.store, &alex, MediaType::Movie, 1, false).await;
        list(&f.store, &jo, MediaType::Movie, 6, false).await;
        let remove = |media_type: MediaType, id: u64| ListChange::Remove {
            user_id: f.sam.id.clone(),
            media_type,
            tmdb_id: id,
            reason: LeftReason::Removed,
        };
        let change = |changes: Vec<ListChange>, at: u64| {
            let store = f.store.clone();
            async move { store.apply_list_changes(changes, at).await.unwrap() }
        };
        // Alpha: removed two days ago, and Jo and Alex still list it.
        change(vec![remove(MediaType::Movie, 1)], now - 2 * day).await;
        // Bravo: finished a day ago, on no list, so it is leaving.
        let finished = ListChange::RemoveFinished {
            user_id: f.sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: 2,
            added_at: 10,
            counts_from: None,
        };
        change(vec![finished], now - day).await;
        // Charlie: removed eight days ago, too long ago to show.
        change(vec![remove(MediaType::Movie, 3)], now - 8 * day).await;
        // Delta: removed three days ago, and no longer in the library.
        change(vec![remove(MediaType::Show, 4)], now - 3 * day).await;
        // Echo: Jo's removal is not on Sam's page.
        list(&f.store, &jo, MediaType::Movie, 5, false).await;
        change(
            vec![ListChange::Remove {
                user_id: jo.id.clone(),
                media_type: MediaType::Movie,
                tmdb_id: 5,
                reason: LeftReason::Removed,
            }],
            now - day,
        )
        .await;
        // Foxtrot: removed, and Jo alone still lists it.
        change(vec![remove(MediaType::Movie, 6)], now - day).await;
        // Movie 7: no title record and no copy, removed four days ago.
        list(&f.store, &f.sam, MediaType::Movie, 7, false).await;
        change(vec![remove(MediaType::Movie, 7)], now - 4 * day).await;

        let (status, body) = f.page().await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("<h2>Left your list in the last 7 days</h2>"),
            "{body}"
        );
        // A title whose name is not known reads so, never as its TMDB number (finding 23).
        let unknown = left_line(&body, "Title not known yet").expect("movie 7's line");
        assert!(
            unknown.contains(r#"<span class="name">Title not known yet</span>"#),
            "{unknown}"
        );
        assert!(
            unknown.contains(&format!("You removed it on {}.", short_date(now - 4 * day))),
            "{unknown}"
        );
        assert!(puts_back(unknown, "m", 7), "{unknown}");
        assert!(!body.contains("TMDB 7"), "{body}");
        assert_wording(&body);
        let alpha = left_line(&body, "Alpha").expect("Alpha's line");
        assert!(
            alpha.contains(&format!("You removed it on {}.", short_date(now - 2 * day))),
            "{alpha}"
        );
        assert!(
            alpha.contains("It stays, because it is on Alex's and Jo's lists."),
            "{alpha}"
        );
        assert!(!alpha.contains("Put back"), "{alpha}");
        let foxtrot = left_line(&body, "Foxtrot").expect("Foxtrot's line");
        assert!(
            foxtrot.contains("It stays, because it is on Jo's list."),
            "{foxtrot}"
        );
        let bravo = left_line(&body, "Bravo").expect("Bravo's line");
        assert!(
            bravo.contains(&format!("You finished it on {}.", short_date(now - day))),
            "{bravo}"
        );
        let leaves = short_date(now - day + f.app.config.get().watchlist.removal_delay_secs);
        assert!(
            bravo.contains(&format!("It is on no list and leaves on {leaves}.")),
            "{bravo}"
        );
        assert!(puts_back(bravo, "m", 2), "{bravo}");
        let delta = left_line(&body, "Delta").expect("Delta's line");
        assert!(
            delta.contains(&format!("You removed it on {}.", short_date(now - 3 * day))),
            "{delta}"
        );
        assert!(delta.contains("It is no longer in the library."), "{delta}");
        assert!(puts_back(delta, "s", 4), "{delta}");
        assert!(left_line(&body, "Charlie").is_none(), "{body}");
        assert!(left_line(&body, "Echo").is_none(), "{body}");
        // The newest first.
        let order: Vec<usize> = ["Bravo", "Alpha", "Delta"]
            .iter()
            .map(|name| body.find(left_line(&body, name).unwrap()).unwrap())
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        // "Put back" puts Delta on the list again, and its line goes.
        let resp = f
            .post("/ui/list/add", "media_type=s&tmdb_id=4&back=/ui/watchlist")
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let (_, body) = f.page().await;
        assert!(left_line(&body, "Delta").is_none(), "{body}");
        assert!(card_of(&body, "Delta").contains(">Remove</button>"));
    }

    // Notes ruling 10a
    #[tokio::test]
    async fn a_kept_title_its_user_finished_says_so_and_stop_keeping_lets_it_leave_as_finished() {
        let f = fixture().await;
        hold(&f.store, MediaType::Movie, 1).await;
        named(&f.store, MediaType::Movie, 1, "Alpha", None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, true).await;
        played(&f.store, &f.sam, MediaType::Movie, 1, &[(0, 0)], 1_000).await;
        // A kept show judged finished by its record says it too.
        known(
            &f.store,
            MediaType::Show,
            2,
            "Bravo",
            Some(ShowStatus::Ended),
            Some(2),
        )
        .await;
        list(&f.store, &f.sam, MediaType::Show, 2, true).await;
        played(
            &f.store,
            &f.sam,
            MediaType::Show,
            2,
            &[(1, 1), (1, 2)],
            1_000,
        )
        .await;
        // A kept movie played before its entry counts from: not finished.
        named(&f.store, MediaType::Movie, 3, "Charlie", None).await;
        let mut rewatch = new_entry(&f.sam.id, MediaType::Movie, 3, EntryOrigin::Ui, 2_000, true);
        rewatch.keep_forever = true;
        f.store
            .apply_list_changes(vec![ListChange::Add(rewatch)], 2_000)
            .await
            .unwrap();
        played(&f.store, &f.sam, MediaType::Movie, 3, &[(0, 0)], 1_000).await;

        let (_, body) = f.page().await;
        const SAYS: &str = "Finished. It stays because it is kept forever.";
        assert!(card_of(&body, "Alpha").contains(SAYS), "{body}");
        assert!(card_of(&body, "Bravo").contains(SAYS), "{body}");
        assert!(!card_of(&body, "Charlie").contains(SAYS), "{body}");
        assert_wording(&body);

        let resp = f
            .post("/ui/list/keep", "media_type=m&tmdb_id=1&keep=0")
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let entries = f.store.all_list_entries().await;
        let alpha = f
            .entry_of(&entries, &f.sam, 1)
            .expect("Stop keeping removes nothing");
        assert_eq!((alpha.keep_forever, alpha.counts_from), (false, None));
        assert!(f.store.all_leaving().await.is_empty());

        let now = crate::now_unix_secs();
        crate::watchlist::maintain_lists(&f.store, now)
            .await
            .unwrap();

        let entries = f.store.all_list_entries().await;
        assert!(f.entry_of(&entries, &f.sam, 1).is_none(), "{entries:?}");
        assert!(f.entry_of(&entries, &f.sam, 2).is_some(), "still kept");
        let left = f.store.all_left().await;
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!((left[0].tmdb_id, left[0].reason), (1, LeftReason::Finished));
        let (_, body) = f.page().await;
        let line = left_line(&body, "Alpha").expect("Alpha's line");
        assert!(
            line.contains(&format!("You finished it on {}.", short_date(now))),
            "{line}"
        );
        assert!(line.contains("It is on no list and leaves on "), "{line}");
        assert!(puts_back(line, "m", 1), "{line}");
    }

    /// A kept movie added in the UI counts only the plays from its entry on, as the list
    /// maintenance does: a play older than the entry does not make it say "Finished", and one
    /// after it does.
    #[tokio::test]
    async fn a_kept_movie_says_it_is_finished_only_by_a_play_after_its_entry() {
        let f = fixture().await;
        named(&f.store, MediaType::Movie, 4, "Delta", None).await;
        let mut kept = new_entry(
            &f.sam.id,
            MediaType::Movie,
            4,
            EntryOrigin::Ui,
            2_000,
            false,
        );
        kept.keep_forever = true;
        f.store
            .apply_list_changes(vec![ListChange::Add(kept)], 2_000)
            .await
            .unwrap();
        played(&f.store, &f.sam, MediaType::Movie, 4, &[(0, 0)], 1_000).await;
        let (_, body) = f.page().await;
        assert!(!card_of(&body, "Delta").contains(KEPT_FINISHED), "{body}");
        played(&f.store, &f.sam, MediaType::Movie, 4, &[(0, 0)], 3_000).await;
        let (_, body) = f.page().await;
        assert!(card_of(&body, "Delta").contains(KEPT_FINISHED), "{body}");
    }

    // Fix round 1, finding 1
    #[tokio::test]
    async fn a_kept_show_says_it_is_finished_only_by_the_plays_its_entry_counts() {
        let f = fixture().await;
        known(
            &f.store,
            MediaType::Show,
            2,
            "Bravo",
            Some(ShowStatus::Ended),
            Some(2),
        )
        .await;
        // Added again to watch again: the entry counts from 2000, and every play was at 1000.
        let mut rewatch = new_entry(&f.sam.id, MediaType::Show, 2, EntryOrigin::Ui, 2_000, true);
        rewatch.keep_forever = true;
        f.store
            .apply_list_changes(vec![ListChange::Add(rewatch)], 2_000)
            .await
            .unwrap();
        played(
            &f.store,
            &f.sam,
            MediaType::Show,
            2,
            &[(1, 1), (1, 2)],
            1_000,
        )
        .await;
        let (_, body) = f.page().await;
        assert!(!card_of(&body, "Bravo").contains(KEPT_FINISHED), "{body}");
        // One episode watched again is not enough.
        played(&f.store, &f.sam, MediaType::Show, 2, &[(1, 1)], 3_000).await;
        let (_, body) = f.page().await;
        assert!(!card_of(&body, "Bravo").contains(KEPT_FINISHED), "{body}");
        // Every regular episode watched again after the entry counts from.
        played(&f.store, &f.sam, MediaType::Show, 2, &[(1, 2)], 3_000).await;
        let (_, body) = f.page().await;
        assert!(card_of(&body, "Bravo").contains(KEPT_FINISHED), "{body}");
    }

    #[test]
    fn origin_and_progress_texts() {
        assert_eq!(
            origin_text(&entry(EntryOrigin::Trakt, NOV_2), Whose::Yours),
            "added from Trakt"
        );
        assert_eq!(
            origin_text(&entry(EntryOrigin::Setup, NOV_2), Whose::Yours),
            "added when DMM was set up"
        );
        assert_eq!(
            origin_text(&entry(EntryOrigin::Ui, NOV_2), Whose::Yours),
            "added here"
        );
        assert_eq!(progress_text(MediaType::Movie, None, None), "Not started");
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&[(0, 1), (1, 1), (1, 2)])),
                Some(&title_with_episodes(32))
            ),
            "2 of 32 watched"
        );
        assert_eq!(
            progress_text(MediaType::Show, Some(&watch_of(&[(1, 1)])), None),
            "1 watched"
        );
        // Every origin, as the ending of the sentence that gives the day it was added, which says
        // the day once, for the reader's own entry and for another user's.
        let day = crate::ui::model::short_date(NOV_2);
        for (origin, yours, theirs) in [
            (EntryOrigin::Ui, "added here", "added here"),
            (
                EntryOrigin::StartedWatching,
                "added when you started watching it",
                "added when they started watching it",
            ),
            (EntryOrigin::Trakt, "added from Trakt", "added from Trakt"),
            (
                EntryOrigin::Setup,
                "added when DMM was set up",
                "added when DMM was set up",
            ),
            (
                EntryOrigin::DirectAdd,
                "because it was added at the debrid service",
                "because it was added at the debrid service",
            ),
        ] {
            let e = entry(origin, NOV_2);
            assert_eq!(origin_text(&e, Whose::Yours), yours, "{yours}");
            assert_eq!(origin_text(&e, Whose::Theirs), theirs, "{theirs}");
            assert_eq!(
                listed_since(&e, Whose::Yours, "your list"),
                format!("On your list since {day}, {yours}."),
            );
            assert_eq!(
                listed_since(&e, Whose::Theirs, "Jo's list"),
                format!("On Jo's list since {day}, {theirs}."),
            );
            assert_eq!(
                listed_since(&e, Whose::Yours, "your list")
                    .matches(&day)
                    .count(),
                1
            );
        }
        // A movie watched to the end, or partway through.
        assert_eq!(
            progress_text(MediaType::Movie, Some(&watch_of(&[(0, 0)])), None),
            "Watched"
        );
        let mut partway = TitleWatch::default();
        partway.apply(ItemWatch {
            season: 0,
            episode: 0,
            played: false,
            position_secs: 600,
            last_played_at: Some(NOV_2),
        });
        assert_eq!(
            progress_text(MediaType::Movie, Some(&partway), None),
            "Partway through"
        );
        // A show with nothing watched, or only a special, has not been started.
        assert_eq!(
            progress_text(MediaType::Show, None, Some(&title_with_episodes(32))),
            "Not started"
        );
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&[(0, 1)])),
                Some(&title_with_episodes(32))
            ),
            "Not started"
        );
        // An episode count of zero is no count.
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&[(1, 1)])),
                Some(&title_with_episodes(0))
            ),
            "1 watched"
        );
    }

    /// A show's watched count is out of the regular episodes that have aired when its record has
    /// that count, and out of every episode TMDB lists when it has not.
    #[test]
    fn a_shows_progress_is_out_of_the_episodes_that_have_aired() {
        let season_1: Vec<(u32, u32)> = (1..=8).map(|e| (1, e)).collect();
        let watched = watch_of(&season_1);
        let aired = |n: Option<u32>| TitleRecord {
            aired_episode_count: n,
            ..title_with_episodes(14)
        };
        assert_eq!(
            progress_text(MediaType::Show, Some(&watched), Some(&aired(Some(8)))),
            "8 of 8 watched"
        );
        assert_eq!(
            progress_text(MediaType::Show, Some(&watched), Some(&aired(None))),
            "8 of 14 watched"
        );
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&[(1, 1), (1, 2), (1, 3)])),
                Some(&aired(Some(8)))
            ),
            "3 of 8 watched"
        );
        // A show is never counted out of fewer episodes than were watched: an episode watched has
        // aired, though the record, which can be days old, does not know it yet. Here a ninth
        // episode watched against 8 aired, and a whole second season watched on its first day.
        let eight_aired = aired(Some(8));
        let nine: Vec<(u32, u32)> = (1..=9).map(|e| (1, e)).collect();
        assert_eq!(
            progress_text(MediaType::Show, Some(&watch_of(&nine)), Some(&eight_aired)),
            "9 of 9 watched"
        );
        let two_seasons: Vec<(u32, u32)> = (1..=8)
            .map(|e| (1, e))
            .chain((1..=8).map(|e| (2, e)))
            .collect();
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&two_seasons)),
                Some(&eight_aired)
            ),
            "16 of 16 watched"
        );
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&two_seasons)),
                Some(&aired(None))
            ),
            "16 of 16 watched"
        );
        // Nothing aired and nothing watched reads as before; a count of zero is no count.
        assert_eq!(
            progress_text(MediaType::Show, None, Some(&aired(Some(0)))),
            "Not started"
        );
        assert_eq!(
            progress_text(
                MediaType::Show,
                Some(&watch_of(&[(1, 1)])),
                Some(&aired(Some(0)))
            ),
            "1 watched"
        );
    }
}
