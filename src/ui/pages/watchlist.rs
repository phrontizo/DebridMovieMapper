//! The watchlist page, and the routes that change a list: add a title, remove one, and keep one
//! forever.
//!
//! Each route acts on the signed-in user's list, or on the list of the user its `user_id` names,
//! which only an admin may name, judged from the user record read for the request. Every change
//! goes through `Store::apply_list_changes`, which keeps the leaving table and the left records
//! right, and a change that succeeds redirects to the form's `back` when `safe_back` accepts it,
//! with what the change did beside it, which the page there says ([`list_notice`]).

use super::search::at_card;
use super::users::is_user_id;
use super::{form_error, message, user_error_message};
use crate::error::AppError;
use crate::store::ListSnapshot;
use crate::titles::{ensure_title_within, TitleRecord};
use crate::ui::html::{
    filter_row, layout, list_form, place_notice, title_list, view_switch, Nav, Notice, TitleNotice,
};
use crate::ui::http::{
    card_id, page, read_form, redirect, safe_back, title_of_value, title_value, with_fields, Form,
    FormError, MAX_FORM_BYTES,
};
use crate::ui::model::{
    in_a_set_sentence, in_group_order, load_library, possessives, short_date, Card, CardStatus,
    FetchState, Library, Stage, UNKNOWN_TITLE, UNSPLIT_SET_SENTENCE,
};
use crate::ui::Ctx;
use crate::users::{user_changes_guard, Role, UserError, UserRecord};
use crate::vfs::MediaType;
use crate::watch_state::TitleWatch;
use crate::watchlist::{
    counts_as_finished, new_entry, EntryOrigin, LeftReason, LeftRecord, ListChange, ListEntry,
};
use dav_server::body::Body;
use futures_util::stream::{self, StreamExt};
use hyper::{Request, Response, StatusCode};
use maud::{html, Markup};
use std::borrow::Cow;
use std::time::Instant;
use tracing::{info, warn};

/// The page.
const WATCHLIST: &str = "/ui/watchlist";

/// The words of a link to the page.
const TO_WATCHLIST: &str = "Go to your watchlist.";

/// The words of a refusal's link to the page the change was made on.
pub(super) const TO_PAGE_BEFORE: &str = "Back to the page you came from.";

/// What the add says when it has no details for the title. `ensure_title_within` cannot tell a
/// title TMDB does not know from a TMDB outage, or from a TMDB that did not answer within the
/// page's bound, so the sentence covers them all.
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

/// The fields of the address a list change leads back to that its notice travels in: what was
/// done (`did`), the title (`title`, as [`title_value`] writes it), and, for another user's list,
/// whose (`user`, their id) (finding 33).
pub(super) const NOTICE_FIELDS: [&str; 3] = ["did", "title", "user"];

/// What a change of a list did, which the page it leads back to says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListDone {
    Added,
    Back,
    Removed,
    Kept,
    Unkept,
    Had,
    Absent,
    AlreadyKept,
    NotKept,
}

impl ListDone {
    const EVERY: [ListDone; 9] = [
        ListDone::Added,
        ListDone::Back,
        ListDone::Removed,
        ListDone::Kept,
        ListDone::Unkept,
        ListDone::Had,
        ListDone::Absent,
        ListDone::AlreadyKept,
        ListDone::NotKept,
    ];

    /// The value of `did` that names it.
    fn code(self) -> &'static str {
        match self {
            ListDone::Added => "added",
            ListDone::Back => "back",
            ListDone::Removed => "removed",
            ListDone::Kept => "kept",
            ListDone::Unkept => "unkept",
            ListDone::Had => "had",
            ListDone::Absent => "absent",
            ListDone::AlreadyKept => "already-kept",
            ListDone::NotKept => "not-kept",
        }
    }

    fn from_code(code: &str) -> Option<ListDone> {
        ListDone::EVERY.into_iter().find(|done| done.code() == code)
    }

    /// What the page says of this change of `list` ("your list", or another user's) for the title
    /// `title`: in the good colour when what was asked was done, plain when nothing changed.
    fn notice(self, title: &str, list: &str) -> Notice {
        // A title kept forever is kept on the viewer's own list unless another's is named.
        let on = if list == "your list" {
            String::new()
        } else {
            format!(" on {list}")
        };
        match self {
            ListDone::Added => Notice::worked(format!("{title} is on {list}.")),
            ListDone::Back => Notice::worked(format!("{title} is back on {list}.")),
            ListDone::Removed => Notice::worked(format!("{title} is off {list}.")),
            ListDone::Kept => Notice::worked(format!("{title} is kept forever{on}.")),
            ListDone::Unkept => Notice::worked(format!("{title} is no longer kept forever{on}.")),
            ListDone::Had => Notice::plain(format!(
                "{title} was already on {list}, so nothing changed."
            )),
            ListDone::Absent => {
                Notice::plain(format!("{title} is not on {list}, so nothing changed."))
            }
            ListDone::AlreadyKept => Notice::plain(format!(
                "{title} was already kept forever{on}, so nothing changed."
            )),
            ListDone::NotKept => Notice::plain(format!(
                "{title} was not kept forever{on}, so nothing changed."
            )),
        }
    }

    /// Whether `entry`, the list's entry for the title as the store holds it now, or none, is as
    /// this notice says: "is on", "is back on" and "was already on" need the entry; "is off" and
    /// "is not on" need none; "is kept forever" and "was already kept" need it kept, and "is no
    /// longer kept" and "was not kept" need it not kept.
    fn agrees_with(self, entry: Option<&ListEntry>) -> bool {
        match self {
            ListDone::Added | ListDone::Back | ListDone::Had => entry.is_some(),
            ListDone::Removed | ListDone::Absent => entry.is_none(),
            ListDone::Kept | ListDone::AlreadyKept => entry.is_some_and(|e| e.keep_forever),
            ListDone::Unkept | ListDone::NotKept => entry.is_some_and(|e| !e.keep_forever),
        }
    }
}

/// The entry of user `user_id` in `lists` for the title, if they list it.
fn entry_in<'a>(
    lists: &'a ListSnapshot,
    user_id: &str,
    media_type: &MediaType,
    tmdb_id: u64,
) -> Option<&'a ListEntry> {
    lists
        .entries
        .iter()
        .find(|e| e.user_id == user_id && e.media_type == *media_type && e.tmdb_id == tmdb_id)
}

/// What a page a list change led back to says of it, from the fields [`NOTICE_FIELDS`] names in
/// its address, when the lists of `library`, the library the page loaded, agree with it
/// ([`ListDone::agrees_with`]), so that an address made by hand cannot say a title is on a list
/// it is not on. "Is off" also needs the record a removal leaves of the title having left that
/// list, and "is not on" a title the library knows, so that a key made up by hand draws nothing.
/// The title is named as its card names it ([`Library::name_of`]), by its record or its
/// identified copy, and "The title" when neither gives a name, as for a title added at the debrid
/// service or one a person started watching before its details are read. The list is named by a
/// lookup of the user `user` names, the viewer's own when it names none or the viewer. A `user`
/// that is not shaped as a user id or names no user, a read that fails, and a `did` or a `title`
/// the pages do not know, draw nothing. The library, My watchlist, the search page, a collection's
/// page and a title's page draw it; the notice carries its title, so that a page with cards draws
/// it in the title's card when it has one (`html::place_notice`, finding 42 of the follow-up).
pub(crate) async fn list_notice(
    ctx: &Ctx,
    query: Option<&str>,
    library: &Library,
) -> Option<TitleNotice> {
    let query = Form::parse(query?.as_bytes()).ok()?;
    let done = ListDone::from_code(query.get("did")?)?;
    let (media_type, tmdb_id) = title_of_value(query.get("title")?)?;
    let store = &ctx.app.store;
    let (user_id, list) = match query
        .get("user")
        .filter(|id| !id.is_empty() && *id != ctx.user.id)
    {
        None => (ctx.user.id.clone(), "your list".to_string()),
        Some(id) if is_user_id(id) => {
            let user = store.try_get_user(id.to_string()).await.ok()??;
            let list = format!("{}'s list", user.name);
            (user.id, list)
        }
        Some(_) => return None,
    };
    let lists = library.lists();
    if !done.agrees_with(entry_in(lists, &user_id, &media_type, tmdb_id)) {
        return None;
    }
    let key = (media_type, tmdb_id);
    let vouched = match done {
        ListDone::Removed => lists.left.iter().any(|l| {
            l.user_id == user_id
                && l.media_type == key.0
                && l.tmdb_id == key.1
                && l.reason == LeftReason::Removed
        }),
        ListDone::Absent => library.knows(&key),
        _ => true,
    };
    vouched.then(|| TitleNotice {
        notice: done.notice(library.name_of(&key).unwrap_or(NAMELESS), &list),
        title: key,
    })
}

/// What a notice calls a title that neither its record nor an identified copy names. A card and a
/// heading say "Title not known yet" (`UNKNOWN_TITLE`), which names a thing; a sentence about it
/// needs a subject that reads as one (DESIGN.md, Wording).
const NAMELESS: &str = "The title";

/// What a removal (`keep` is `None`) or a keep (`Some`, with what it asked for) of a user's list
/// did, from their entry for the title as it was just before (`before`).
fn list_done(keep: Option<bool>, before: Option<&ListEntry>) -> ListDone {
    match (keep, before) {
        (_, None) => ListDone::Absent,
        (None, Some(_)) => ListDone::Removed,
        (Some(keep), Some(e)) => match (keep, e.keep_forever) {
            (true, true) => ListDone::AlreadyKept,
            (true, false) => ListDone::Kept,
            (false, true) => ListDone::Unkept,
            (false, false) => ListDone::NotKept,
        },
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
        form_error(FormError::Malformed, Some(&ctx.user), &back, to)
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
        Err(why) => return refused(&ctx, why, way_back(&form)),
    };
    let title = format!("{} {tmdb_id}", kind(&media_type));
    let value = title_value(&media_type, tmdb_id);
    // What the change did, decided under the guard the change is made under, from the lists read
    // through a call that reports its failure: `None` when that read failed, and the page then
    // says nothing of the change.
    let done: Result<Option<ListDone>, Refused> = match action {
        Action::Add => add(&ctx, &user, media_type, tmdb_id).await.map(Some),
        Action::Remove | Action::Keep => {
            let _guard = user_changes_guard().await;
            let before = match ctx.app.store.list_snapshot().await {
                Ok(lists) => Some(entry_in(&lists, &user.id, &media_type, tmdb_id).cloned()),
                Err(e) => {
                    warn!("The lists could not be read before a change of one: {e}");
                    None
                }
            };
            let removal = matches!(action, Action::Remove);
            let change = if removal {
                ListChange::Remove {
                    user_id: user.id.clone(),
                    media_type,
                    tmdb_id,
                    reason: LeftReason::Removed,
                }
            } else {
                ListChange::SetKeep {
                    user_id: user.id.clone(),
                    media_type,
                    tmdb_id,
                    keep,
                }
            };
            let done = apply(&ctx, vec![change]).await;
            if done.is_ok() {
                let changed = before.as_ref().and_then(Option::as_ref);
                match (removal, changed) {
                    (true, Some(_)) => info!(
                        "User {} removed {title} from the list of {}",
                        ctx.user.id, user.id
                    ),
                    (false, Some(e)) if e.keep_forever != keep && keep => info!(
                        "User {} kept {title} forever on the list of {}",
                        ctx.user.id, user.id
                    ),
                    (false, Some(e)) if e.keep_forever != keep => info!(
                        "User {} stopped keeping {title} on the list of {}",
                        ctx.user.id, user.id
                    ),
                    _ => {}
                }
            }
            let keep = (!removal).then_some(keep);
            done.map(|()| before.map(|before| list_done(keep, before.as_ref())))
        }
    };
    match done {
        Ok(did) => {
            // The way back still goes through `safe_back`, which keeps a fragment only when it is
            // a card's id, so a change made from a card lands on it; what the page there says
            // travels beside it, and names only the title, what was done, and whose list.
            let back = safe_back(form.get("back"), WATCHLIST);
            // With no notice, a way back to the Search page at a card says so with a field of
            // its own, so that the page there does not focus its box (`search::at_card`).
            let Some(did) = did else {
                return redirect(&at_card(&with_fields(back, &NOTICE_FIELDS, &[])));
            };
            let mut fields = vec![("did", did.code()), ("title", value.as_str())];
            if user.id != ctx.user.id {
                fields.push(("user", user.id.as_str()));
            }
            redirect(&with_fields(back, &NOTICE_FIELDS, &fields))
        }
        Err(why) => refused(&ctx, why, way_back(&form)),
    }
}

/// The link a refused list form offers, whether it could not be read or the change was refused:
/// back to the page the form came from, which its `back` names when [`safe_back`] takes it, as
/// it does for the redirect after a change that was made, else to the watchlist. So a refusal
/// under a filter leads back to that filter, and one from the Search page at a card leads back
/// there with the field that keeps the page's box unfocused (`search::at_card`).
fn way_back(form: &Form) -> (Cow<'_, str>, &'static str) {
    match safe_back(form.get("back"), "") {
        "" => (Cow::Borrowed(WATCHLIST), TO_WATCHLIST),
        back => (at_card(back), TO_PAGE_BEFORE),
    }
}

fn kind(media_type: &MediaType) -> &'static str {
    match media_type {
        MediaType::Movie => "movie",
        MediaType::Show => "show",
    }
}

/// Why a list change was not made.
pub(super) enum Refused {
    /// A user who is not an admin named another user's list.
    NotYours,
    /// An admin named a user who does not exist.
    NoSuchUser,
    /// An admin named a user whose record is there and cannot be read; `users::find` logged it.
    UserUnreadable,
    /// The add has no details for the title.
    NoTitle,
    /// The store failed; the failure was logged where it happened.
    Unsaved,
    /// What the change is decided from could not be read; the failure was logged where it
    /// happened, and nothing was written.
    Unreadable,
}

/// The page that says why a list change was not made, with a link back, as [`way_back`] gives one.
pub(super) fn refused(ctx: &Ctx, why: Refused, (back, to): (Cow<'_, str>, &str)) -> Response<Body> {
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
        // As the users page answers a change to such a user.
        Refused::UserUnreadable => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "User not read",
            user_error_message(&UserError::Unreadable),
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
        html! { (text) " " a href=(&*back) { (to) } },
    )
}

/// The user whose list the form changes: the one its `user_id` names, else the signed-in user.
/// Naming anyone else is refused unless the signed-in user is an admin, and an admin naming a user
/// who does not exist is refused too. The named user is read as the users page reads one
/// (`users::find`), so a record that is there and cannot be read is refused as unreadable, not
/// taken for a user who is gone.
async fn whose_list(ctx: &Ctx, form: &Form) -> Result<UserRecord, Refused> {
    let named = form.get("user_id").filter(|id| !id.is_empty());
    match named {
        None => Ok(ctx.user.clone()),
        Some(id) if id == ctx.user.id => Ok(ctx.user.clone()),
        Some(_) if ctx.user.role != Role::Admin => Err(Refused::NotYours),
        Some(id) => stored_user(ctx, id).await,
    }
}

/// The user `id` as stored now, or why a change to their list is refused.
async fn stored_user(ctx: &Ctx, id: &str) -> Result<UserRecord, Refused> {
    crate::users::find(&ctx.app.store, id)
        .await
        .map_err(|e| match e {
            UserError::Unreadable => Refused::UserUnreadable,
            _ => Refused::NoSuchUser,
        })
}

/// The user-changes lock, for an add to the list of `user`, who is looked up again under it. An
/// add reads TMDB before it takes the lock, and an admin can remove the user meanwhile: entries
/// written then would keep titles, and nobody could take them off.
async fn lock_to_add(
    ctx: &Ctx,
    user: &UserRecord,
) -> Result<tokio::sync::MutexGuard<'static, ()>, Refused> {
    let guard = user_changes_guard().await;
    stored_user(ctx, &user.id).await?;
    Ok(guard)
}

/// Log a store failure of a list change at warn, and refuse the change.
fn unsaved(e: &AppError) -> Refused {
    warn!("A change to a watchlist could not be saved: {e}");
    Refused::Unsaved
}

/// Make `changes` in one write.
async fn apply(ctx: &Ctx, changes: Vec<ListChange>) -> Result<(), Refused> {
    ctx.app
        .store
        .apply_list_changes(changes, ctx.now)
        .await
        .map_err(|e| unsaved(&e))
}

/// Put `entries` on their users' lists in one write, all or none, while `guard`, the user-changes
/// lock they were decided under, is held. Then do what follows an add: the log says each, the
/// titles' fetch misses are cleared, and the reconcile job and the episode monitor wake once, so
/// the fetches start at once.
///
/// All of it runs in a task of its own. A browser that goes away drops its request, and without
/// the task the titles could be on the list with their misses kept and nobody looking for them.
async fn write_adds(
    ctx: &Ctx,
    guard: tokio::sync::MutexGuard<'static, ()>,
    entries: Vec<ListEntry>,
) -> Result<(), Refused> {
    let (app, now, by) = (ctx.app.clone(), ctx.now, ctx.user.id.clone());
    let written = tokio::spawn(async move {
        let changes = entries.iter().cloned().map(ListChange::Add).collect();
        app.store.apply_list_changes(changes, now).await?;
        drop(guard);
        for entry in &entries {
            info!(
                "User {by} added {} {} to the list of {}{}",
                kind(&entry.media_type),
                entry.tmdb_id,
                entry.user_id,
                if entry.counts_from.is_some() {
                    ", counting watching from now"
                } else {
                    ""
                }
            );
        }
        let titles = entries
            .into_iter()
            .map(|e| (e.media_type, e.tmdb_id))
            .collect();
        if let Err(e) = app.store.clear_fetch_misses_for(titles).await {
            warn!("The fetch misses of the titles just added could not be cleared: {e}");
        }
        app.reconcile_nudge.send_modify(|n| *n = n.wrapping_add(1));
        Ok(())
    });
    written
        .await
        .unwrap_or_else(|e| Err(AppError::Task(e.to_string())))
        .map_err(|e| unsaved(&e))
}

/// Put a title on `user`'s list, as added in the UI.
///
/// The title's details come first, from `ensure_title_within`, which waits for TMDB no longer than
/// the page's bound (`Ctx::tmdb_wait`, finding 47 of the follow-up) and then gives the stored
/// record, as when TMDB fails, so the add makes no TMDB request while it holds the user-changes
/// lock. Under that lock it reads the user's watch state and writes the
/// entry, which counts watching from now when the title `counts_as_finished`; a Jellyfin link's
/// reading cannot fall between the two. When that watch state cannot be read the add is refused
/// ([`Refused::Unreadable`]) and writes nothing. A title already on the list changes nothing. A
/// new entry clears the title's fetch misses and wakes the reconcile job and the episode monitor,
/// so the fetch starts at once. What it did is decided from the lists it reads under that lock:
/// nothing for a title already on the list ([`ListDone::Had`]), and for a new entry whether the
/// title had left the list ([`ListDone::Back`]) or not ([`ListDone::Added`]).
async fn add(
    ctx: &Ctx,
    user: &UserRecord,
    media_type: MediaType,
    tmdb_id: u64,
) -> Result<ListDone, Refused> {
    let store = &ctx.app.store;
    let tmdb = &ctx.app.tmdb_client;
    let Some(record) = ensure_title_within(
        store,
        tmdb,
        media_type.clone(),
        tmdb_id,
        ctx.now,
        ctx.tmdb_wait,
    )
    .await
    else {
        return Err(Refused::NoTitle);
    };
    let guard = lock_to_add(ctx, user).await?;
    let lists = store.list_snapshot().await.map_err(|e| unsaved(&e))?;
    if entry_in(&lists, &user.id, &media_type, tmdb_id).is_some() {
        return Ok(ListDone::Had);
    }
    let came_back = lists
        .left
        .iter()
        .any(|l| l.user_id == user.id && l.media_type == media_type && l.tmdb_id == tmdb_id);
    let done = if came_back {
        ListDone::Back
    } else {
        ListDone::Added
    };
    let watch = store
        .try_get_watch(user.id.clone(), media_type.clone(), tmdb_id)
        .await
        .map_err(|e| watch_unread(&e))?;
    let entry = ui_entry(ctx, user, (media_type, tmdb_id), watch.as_ref(), &record);
    write_adds(ctx, guard, vec![entry]).await?;
    Ok(done)
}

/// How many films' missing details a press of a collection's button reads from TMDB at once.
const READS_AT_ONCE: usize = 4;

/// Put `films` on the signed-in user's own list in one write, leaving out those already on it.
/// Returns the films it added, in the order given.
///
/// `films` names each film once. A film with no title record is read from TMDB first
/// ([`film_records`]), and a film none is found for refuses the whole press. The rest is as
/// [`add`] does it for one title: under the user-changes lock the lists and the user's watch
/// states are read and the entries written, all of them or none, and a read that fails, or a
/// watch state that does not decode, refuses the press. A stored record is taken as it is, however
/// old, since a film's entry depends on nothing in it.
pub(super) async fn add_films(ctx: &Ctx, films: &[u64]) -> Result<Vec<u64>, Refused> {
    let user = &ctx.user;
    let store = &ctx.app.store;
    let records = film_records(ctx, films).await.ok_or(Refused::NoTitle)?;
    let guard = lock_to_add(ctx, user).await?;
    let lists = store.list_snapshot().await.map_err(|e| unsaved(&e))?;
    let new: Vec<((MediaType, u64), &TitleRecord)> = films
        .iter()
        .zip(&records)
        .filter(|(id, _)| entry_in(&lists, &user.id, &MediaType::Movie, **id).is_none())
        .map(|(id, record)| ((MediaType::Movie, *id), record))
        .collect();
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let watch = store
        .watch_of_user(user.id.clone())
        .await
        .map_err(|e| watch_unread(&e))?;
    let added = new.iter().map(|((_, id), _)| *id).collect();
    let entries = new
        .into_iter()
        .map(|(title, record)| {
            let watched = watch.get(&title);
            ui_entry(ctx, user, title, watched, record)
        })
        .collect();
    write_adds(ctx, guard, entries).await?;
    Ok(added)
}

/// The title record of each of `films`, in their order: the stored one, or for a film that has
/// none the one TMDB gives. `None` as soon as a film has neither.
///
/// [`READS_AT_ONCE`] films are read at a time, all within one `Ctx::tmdb_wait`, so that a press
/// TMDB does not answer leaves few reads holding places in the client's pacing.
async fn film_records(ctx: &Ctx, films: &[u64]) -> Option<Vec<TitleRecord>> {
    let (store, tmdb) = (&ctx.app.store, &ctx.app.tmdb_client);
    let deadline = Instant::now() + ctx.tmdb_wait;
    let reads = films.iter().copied().map(|id| async move {
        let stored = store.get_title(MediaType::Movie, id).await;
        if stored.is_some() {
            return stored;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        ensure_title_within(store, tmdb, MediaType::Movie, id, ctx.now, left).await
    });
    let mut reads = stream::iter(reads).buffered(READS_AT_ONCE);
    let mut records = Vec::with_capacity(films.len());
    while let Some(record) = reads.next().await {
        records.push(record?);
    }
    Some(records)
}

/// The entry an add on these pages makes for `title` on `user`'s list, from their watch state of
/// it and its record: it counts watching from now when the title [`counts_as_finished`].
fn ui_entry(
    ctx: &Ctx,
    user: &UserRecord,
    (media_type, tmdb_id): (MediaType, u64),
    watch: Option<&TitleWatch>,
    record: &TitleRecord,
) -> ListEntry {
    let finished = counts_as_finished(watch, &media_type, Some(record));
    let origin = EntryOrigin::Ui;
    new_entry(&user.id, media_type, tmdb_id, origin, ctx.now, finished)
}

/// Log a failed read of the watch state an add is decided from at warn, and refuse the add: an
/// unread state taken for none would make a finished title look unwatched.
fn watch_unread(e: &AppError) -> Refused {
    warn!("A list add could not read the user's watch state: {e}");
    Refused::Unreadable
}

// ── the page ─────────────────────────────────────────────────────────────────

/// How far back the page looks for titles that left the list.
const LEFT_SHOWN_SECS: u64 = 7 * 86_400;

/// What a kept card under "Watched" says, below a heading that already says the title is watched.
/// Clearing the mark puts the entry back under the normal rules, which take a finished title off
/// at the next list maintenance or episode check, by their own count of what was watched.
const KEPT: &str = "It stays because it is kept forever.";

/// What the page says, above its one list, when the user's watch state could not be read, and what
/// a collection's page says then in place of its button.
pub(super) const PROGRESS_UNREAD: &str = "Your progress could not be read just now.";

pub(crate) fn is_watchlist_path(path: &str) -> bool {
    path == WATCHLIST
}

/// Which titles of the list the page shows: all of them, or those in one state that keeps the
/// viewer from watching (rules 16 to 22 of the watchlist-fetch-states design).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Show {
    All,
    State(FetchState),
}

impl Show {
    /// The filters in the order the page draws them: what DMM is at work on, then what waits for
    /// it, then the two a person may act on.
    const EVERY: [Show; 5] = [
        Show::All,
        Show::State(FetchState::Fetching),
        Show::State(FetchState::Waiting),
        Show::State(FetchState::NotFoundYet),
        Show::State(FetchState::CannotBeFetched),
    ];

    /// The filter a `show` value names; any other value, or none, shows the whole list.
    fn from_value(value: Option<&str>) -> Self {
        Show::EVERY
            .into_iter()
            .find(|show| value == Some(show.value()))
            .unwrap_or(Show::All)
    }

    fn value(self) -> &'static str {
        match self {
            Show::All => "all",
            Show::State(FetchState::Fetching) => "fetching",
            Show::State(FetchState::Waiting) => "waiting",
            Show::State(FetchState::NotFoundYet) => "not-found",
            Show::State(FetchState::CannotBeFetched) => "cannot-fetch",
        }
    }

    /// The filter's name: a state's is the name its cards' ribbon says.
    fn label(self) -> &'static str {
        match self {
            Show::All => "All",
            Show::State(state) => state.label(),
        }
    }

    /// The page's address under this filter, which its link leads to and its cards' buttons come
    /// back to: the page's own for the whole list.
    fn href(self) -> String {
        match self {
            Show::All => WATCHLIST.to_string(),
            Show::State(_) => format!("{WATCHLIST}?show={}", self.value()),
        }
    }

    /// What the page says when the filter holds no title (rule 21): for a state, that nothing on
    /// the list is in it, then, when `left` titles left the list in the last 7 days, how many
    /// (rule 20), and one link to the whole list; for the whole list, that nothing is on it, with
    /// "Search" a link to the search page.
    fn empty(self, left: usize) -> Markup {
        let state = match self {
            Show::All => {
                return html! {
                    "Nothing is on your list yet. " a href="/ui/search" { "Search" }
                    " for a film or show to add it."
                }
            }
            Show::State(FetchState::Fetching) => "Nothing on your list is being fetched.",
            Show::State(FetchState::Waiting) => "Nothing on your list is waiting to be fetched.",
            Show::State(FetchState::NotFoundYet) => {
                "DMM has found everything on your list that it searched for."
            }
            Show::State(FetchState::CannotBeFetched) => {
                "Nothing on your list has incomplete details."
            }
        };
        html! {
            (state) " "
            @if left > 0 {
                (left_lately(left)) " "
            }
            a href=(WATCHLIST) { "Show the whole list." }
        }
    }

    /// Whether the filter holds `card`: every card for the whole list, and for a state a card one
    /// of whose states it is, so a show with episodes in two states is under both (rule 18).
    fn keeps(self, card: &Card) -> bool {
        match self {
            Show::All => true,
            Show::State(state) => card.states().contains(&state),
        }
    }
}

/// How many titles left the list in the last 7 days, as a filtered page counts them (rule 20):
/// "1 title left your list in the last 7 days."
fn left_lately(n: usize) -> String {
    format!("{} left your list in the last 7 days.", count_text(n))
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
/// their progress, in four groups by how far they have got ([`Stage`]), then the titles that left
/// their list in the last seven days. When the user's watch state cannot be read, the page says so
/// and draws the entries as one list, with no group and nothing said of progress. Its address can
/// carry what a list change did ([`list_notice`]), said in the title's card when the page draws
/// one and under the heading otherwise, or that the viewer, once an admin, made themselves a user,
/// which the page says, under the heading, only to a viewer who is not an admin. "Put back" comes
/// back to the card its title will have.
///
/// Under the heading and any notice, a row of filters ([`Show`]) gives "All" and each state a
/// title of the list is in, or that `show` names, with how many titles it holds; the row is left
/// out when it would hold "All" alone, and the list's count is said in its place. Under a filter
/// the page draws the cards it holds as one list in the order the groups give them, with no
/// heading and no titles that left the list, and each card's buttons come back to the filter.
pub(crate) async fn handle(ctx: Ctx, query: Option<&str>) -> Response<Body> {
    let fields = query.and_then(|q| Form::parse(q.as_bytes()).ok());
    let demoted = fields
        .as_ref()
        .is_some_and(|q| q.get("did") == Some(super::users::DEMOTED));
    let show = Show::from_value(fields.as_ref().and_then(|q| q.get("show")));
    let library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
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
    let cards = my_cards(&library);
    let count = cards.len();
    // A state's filter is drawn when a title is in it or when it is the one chosen (rule 17).
    let filters: Vec<(Show, usize)> = Show::EVERY
        .into_iter()
        .map(|f| (f, cards.iter().filter(|card| f.keeps(card)).count()))
        .filter(|&(f, n)| f == Show::All || f == show || n > 0)
        .collect();
    let cards: Vec<Card> = cards.into_iter().filter(|card| show.keeps(card)).collect();
    let back = show.href();
    // The notice of a list change stands in its title's card when the page draws one, and under
    // the heading when the change took the card away (finding 42 of the follow-up).
    let (notice, in_card) = if demoted && ctx.user.role == Role::User {
        (Some(super::users::demoted_notice()), None)
    } else {
        place_notice(list_notice(&ctx, query, &library).await, &cards)
    };
    let in_card = in_card.as_ref();
    let progress_read = library.progress_read();
    let shown = cards.len();
    let (groups, ungrouped) = match show {
        Show::All if progress_read => (grouped(cards, true), Vec::new()),
        Show::State(_) if progress_read => (
            Vec::new(),
            grouped(cards, false)
                .into_iter()
                .flat_map(|(_, group)| group)
                .collect(),
        ),
        _ => (Vec::new(), cards),
    };
    // Under a filter the section of what left is not drawn (rule 20), and a line at the end counts
    // its titles and links to the whole list, where "Put back" is.
    let (left, left_elsewhere) = match show {
        Show::All => (left_lines(&ctx, &library).await, 0),
        Show::State(_) => (Vec::new(), left_records(&ctx, &library).len()),
    };
    page(
        StatusCode::OK,
        layout(
            "My watchlist",
            Some(&ctx.user),
            Nav::Watchlist,
            html! {
                // Every card here is the viewer's, so the stylesheet draws no outline of the
                // viewer's own titles inside `.watchlist`.
                div.watchlist {
                    h1 { "My watchlist" }
                    @if let Some(notice) = &notice {
                        (notice)
                    }
                    @if count == 0 && show == Show::All {
                        p.dim { (show.empty(0)) }
                    } @else {
                        div.toolbar {
                            @if filters.len() > 1 {
                                (filter_row(filters.iter().map(|(f, n)| {
                                    (f.href(), format!("{} {n}", f.label()), *f == show)
                                })))
                            } @else {
                                span.dim { (count_text(count)) }
                            }
                            // A filter that holds no title draws no list to switch.
                            @if shown > 0 {
                                (view_switch())
                            }
                        }
                        @if !progress_read {
                            p.problem { (PROGRESS_UNREAD) }
                        }
                        // A filter that holds no title counts what left in its own sentence's
                        // paragraph, so the page links to the whole list once.
                        @if shown == 0 {
                            p.dim { (show.empty(left_elsewhere)) }
                        }
                        @for (stage, cards) in &groups {
                            section.group {
                                h2 { (stage.heading()) }
                                (title_list(cards, &back, in_card))
                            }
                        }
                        @if !ungrouped.is_empty() {
                            (title_list(&ungrouped, &back, in_card))
                        }
                        @if left_elsewhere > 0 && shown > 0 {
                            p.dim {
                                (left_lately(left_elsewhere)) " "
                                a href=(WATCHLIST) { "Show the whole list." }
                            }
                        }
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
                                            // It comes back to the card the title will have.
                                            (list_form("/ui/list/add", &line.title, &[], &format!("{WATCHLIST}#{}", card_id(&line.title)), "Put back", false, Some("Putting back…")))
                                        }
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
/// user's progress, which the library gives the card of every title its viewer lists when it could
/// read their watch state. The watch state and the title records come from the library's one read
/// of each, not a read for each card. Every title here is the user's, so each card names only the
/// others who list it (`Card::on_own_list`, finding 39 of the follow-up).
fn my_cards(library: &Library) -> Vec<Card> {
    library
        .cards()
        .into_iter()
        .filter(|c| c.on_my_list)
        .map(Card::on_own_list)
        .collect()
}

/// `cards` in the groups of the page: the groups in [`Stage::IN_ORDER`], each in its own order
/// (`model::in_group_order`, finding 16 of the follow-up), and a group with no card left out. A
/// card's group is the one its progress gives (`model::progress`), from the facts its progress
/// line says. When `headed`, the page draws each group under its heading, so a card whose line is
/// the words of that heading has no line; under a filter, which draws no heading, the line stays.
/// A card the user keeps forever under "Watched" says why it stays ([`KEPT`]), unless its own line
/// already says it is kept forever.
fn grouped(cards: Vec<Card>, headed: bool) -> Vec<(Stage, Vec<Card>)> {
    let mut groups: Vec<(Stage, Vec<Card>)> =
        Stage::IN_ORDER.iter().map(|s| (*s, Vec::new())).collect();
    for mut card in cards {
        // Every card here is of a title the viewer lists, and the page groups them only when the
        // library read their progress, so each has one.
        let stage = card
            .progress
            .as_ref()
            .map_or(Stage::NotStarted, |p| p.stage);
        if headed
            && card
                .progress
                .as_ref()
                .is_some_and(|p| p.text == stage.heading())
        {
            card.progress = None;
        }
        // A kept card whose own line says "Kept forever" says it once; one whose line gives a
        // state that keeps the viewer from watching, such as that it waits to be fetched or that
        // an episode of it does, says why it stays (round 1 of task 9, W-M4).
        if stage == Stage::Watched && card.kept_by_me && !card.states().is_empty() {
            card.notes.push(KEPT.to_string());
        }
        if let Some((_, group)) = groups.iter_mut().find(|(s, _)| *s == stage) {
            group.push(card);
        }
    }
    groups.retain(|(_, group)| !group.is_empty());
    for (stage, group) in &mut groups {
        in_group_order(*stage, group);
    }
    groups
}

/// The records of the titles "Left your list in the last 7 days" shows, newest first: those that
/// left the signed-in user's list in the last seven days and are not back on it since. A filtered
/// page counts them from here too, so its count is the section's.
fn left_records<'a>(ctx: &Ctx, library: &'a Library) -> Vec<&'a LeftRecord> {
    let since = ctx.now.saturating_sub(LEFT_SHOWN_SECS);
    let mut left: Vec<&LeftRecord> = library
        .lists()
        .left
        .iter()
        .filter(|l| l.user_id == ctx.user.id && l.left_at >= since)
        // Back on the list since, so it is among the entries.
        .filter(|l| {
            !library
                .card((l.media_type.clone(), l.tmdb_id))
                .is_some_and(|c| c.on_my_list)
        })
        .collect();
    left.sort_by(|a, b| {
        b.left_at
            .cmp(&a.left_at)
            .then_with(|| (&a.media_type, a.tmdb_id).cmp(&(&b.media_type, b.tmdb_id)))
    });
    left
}

/// The titles that left the signed-in user's list in the last seven days, newest first: why each
/// left, and what happens to it now.
async fn left_lines(ctx: &Ctx, library: &Library) -> Vec<LeftLine> {
    let left = left_records(ctx, library);
    let mut lines = Vec::with_capacity(left.len());
    for l in left {
        let title = (l.media_type.clone(), l.tmdb_id);
        let card = library.card(title.clone());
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
/// does one a set keeps (rule 57), which leaves with the set, and one whose copy is in a set DMM
/// could not split (ruling 23 of the plan), which DMM never removes; any other is leaving or
/// already gone, and "Put back" lists it again. A title's page says the same of a title nobody
/// lists.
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
            status: CardStatus::InASet(set),
            set_with,
            ..
        }) => (in_a_set_sentence(set, set_with.as_deref()), false),
        Some(Card {
            status: CardStatus::InAnUnsplitSet,
            ..
        }) => (UNSPLIT_SET_SENTENCE.to_string(), false),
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
/// added ([`listed_since`]): "added here", "added when you started watching it", "added when DMM
/// was set up", or "because it was added at the debrid service". An entry a Trakt setup carried
/// over was made at setup too, and reads so. An entry added on these pages may have been added by
/// an admin for its user, so that ending names no one.
pub(crate) fn origin_text(entry: &ListEntry, whose: Whose) -> String {
    let who = match whose {
        Whose::Yours => "you",
        Whose::Theirs => "they",
    };
    match entry.origin {
        EntryOrigin::Ui => "added here".to_string(),
        EntryOrigin::StartedWatching => format!("added when {who} started watching it"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::titles::TitleRecord;
    use crate::ui::html::wording::assert_wording;
    use crate::ui::model::progress_text;
    use crate::watch_state::{ItemWatch, TitleWatch};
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

    /// The notices of `body`, each as `(good, words)`: whether it is in the good colour, and what
    /// it says.
    fn notices(body: &str) -> Vec<(bool, String)> {
        body.split(r#"<p class="notice"#)
            .skip(1)
            .map(|notice| {
                let words = notice.split_once(r#"role="status">"#).unwrap().1;
                (
                    notice.starts_with(" good\""),
                    words.split_once("</p>").unwrap().0.to_string(),
                )
            })
            .collect()
    }

    /// Finding 33: every change of a list comes back to the page it was made on with one notice,
    /// which names the title by a lookup of the key its address carries: in the good colour when
    /// what was asked was done, plain when nothing changed. Each of the pages a list can be
    /// changed on draws it: the library, My watchlist, the search page and a title's page.
    #[tokio::test]
    async fn every_change_of_a_list_comes_back_with_one_notice_that_names_the_title() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        let token = f.token.clone();
        for (path, form, back, did, good, words) in [
            (
                "/ui/list/add",
                "",
                "/ui/library?show=leaving",
                "added",
                true,
                "Alpha is on your list.",
            ),
            (
                "/ui/list/add",
                "",
                "/ui/watchlist",
                "had",
                false,
                "Alpha was already on your list, so nothing changed.",
            ),
            (
                "/ui/list/keep",
                "&keep=1",
                "/ui/search",
                "kept",
                true,
                "Alpha is kept forever.",
            ),
            (
                "/ui/list/keep",
                "&keep=1",
                "/ui/title/m/1",
                "already-kept",
                false,
                "Alpha was already kept forever, so nothing changed.",
            ),
            (
                "/ui/list/keep",
                "&keep=0",
                "/ui/library",
                "unkept",
                true,
                "Alpha is no longer kept forever.",
            ),
            (
                "/ui/list/keep",
                "&keep=0",
                "/ui/watchlist",
                "not-kept",
                false,
                "Alpha was not kept forever, so nothing changed.",
            ),
            (
                "/ui/list/remove",
                "",
                "/ui/title/m/1",
                "removed",
                true,
                "Alpha is off your list.",
            ),
            (
                "/ui/list/remove",
                "",
                "/ui/search",
                "absent",
                false,
                "Alpha is not on your list, so nothing changed.",
            ),
            (
                "/ui/list/add",
                "",
                "/ui/watchlist",
                "back",
                true,
                "Alpha is back on your list.",
            ),
        ] {
            let resp = f
                .post(path, &format!("media_type=m&tmdb_id=1{form}&back={back}"))
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}{form}");
            let to = location(&resp).to_string();
            let joined = if back.contains('?') { '&' } else { '?' };
            assert_eq!(
                to,
                format!("{back}{joined}did={did}&title=m.1"),
                "{path}{form}"
            );
            let resp = f.ui.handle(signed(get(&to), &token)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{to}");
            let body = body_text(resp).await;
            assert_eq!(notices(&body), [(good, words.to_string())], "{to}");
            crate::ui::html::wording::assert_wording(&body);
        }
    }

    /// Finding 42 of the follow-up: a change made from a card sends the card's id as the fragment
    /// of its way back, and the redirect keeps it after the notice's fields, so the browser lands
    /// on the card. A fragment of any other shape is dropped and the rest of the way back kept.
    #[tokio::test]
    async fn a_change_made_from_a_card_comes_back_to_the_card() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        for (path, form, back, to) in [
            (
                "/ui/list/add",
                "",
                "/ui/library%23card-m-1",
                "/ui/library?did=added&title=m.1#card-m-1",
            ),
            (
                "/ui/list/keep",
                "&keep=1",
                "/ui/search?q=alpha%23card-m-1",
                "/ui/search?q=alpha&did=kept&title=m.1#card-m-1",
            ),
            (
                "/ui/list/keep",
                "&keep=0",
                "/ui/library?show=mine%23top",
                "/ui/library?show=mine&did=unkept&title=m.1",
            ),
            (
                "/ui/list/remove",
                "",
                "/ui/watchlist%23card-m-01",
                "/ui/watchlist?did=removed&title=m.1",
            ),
            (
                "/ui/list/add",
                "",
                "/ui/watchlist%23card-m-1",
                "/ui/watchlist?did=back&title=m.1#card-m-1",
            ),
            (
                "/ui/list/remove",
                "",
                "https://evil.example%23card-m-1",
                "/ui/watchlist?did=removed&title=m.1",
            ),
        ] {
            let resp = f
                .post(path, &format!("media_type=m&tmdb_id=1{form}&back={back}"))
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}{form}");
            assert_eq!(location(&resp), to, "{path}{form} {back}");
        }
        // A form the route refuses links back to the card it came from.
        let resp = f
            .post(
                "/ui/list/keep",
                "media_type=m&tmdb_id=1&back=/ui/library%23card-m-1",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            body.contains(r#"<a href="/ui/library#card-m-1">Back to the page you came from.</a>"#),
            "{body}"
        );
    }

    /// Finding 42 of the follow-up: on My watchlist the notice of a change stands in the card of
    /// its title when the page draws one, under the card's buttons, and under the page's heading
    /// when the change took the card away, never both. "Put back" sends the id of the card its
    /// title will have, and comes back to it.
    #[tokio::test]
    async fn on_my_watchlist_a_notice_stands_in_its_titles_card_or_under_the_heading() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        known(&f.store, MediaType::Movie, 2, "Bravo", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        list(&f.store, &f.sam, MediaType::Movie, 2, false).await;
        let (ui, token) = (&f.ui, f.token.as_str());
        let follow = |resp: Response<Body>| {
            let to = location(&resp).to_string();
            let req = signed(get(&to), token);
            async move { (to, body_text(ui.handle(req).await).await) }
        };
        let heading = r#"<h1>My watchlist</h1><p class="notice"#;

        let (to, body) = follow(
            f.post(
                "/ui/list/keep",
                "media_type=m&tmdb_id=1&keep=1&back=/ui/watchlist%23card-m-1",
            )
            .await,
        )
        .await;
        assert_eq!(to, "/ui/watchlist?did=kept&title=m.1#card-m-1");
        assert_eq!(
            notices(&body),
            [(true, "Alpha is kept forever.".to_string())]
        );
        assert!(!body.contains(heading), "{body}");
        let alpha = crate::ui::test_support::card_of(&body, r#"id="card-m-1""#);
        assert!(
            alpha.ends_with(
                r#"<button type="submit">Remove</button></form></div><p class="notice good" id="card-m-1" role="status">Alpha is kept forever.</p></div>"#
            ),
            "{alpha}"
        );
        assert_wording(&body);

        let (to, body) = follow(
            f.post(
                "/ui/list/remove",
                "media_type=m&tmdb_id=2&back=/ui/watchlist%23card-m-2",
            )
            .await,
        )
        .await;
        assert_eq!(to, "/ui/watchlist?did=removed&title=m.2#card-m-2");
        assert_eq!(
            notices(&body),
            [(true, "Bravo is off your list.".to_string())]
        );
        assert!(!body.contains(r#"id="card-m-2""#), "{body}");
        assert!(
            body.contains(r#"<h1>My watchlist</h1><p class="notice good" role="status">Bravo is off your list.</p>"#),
            "{body}"
        );

        // "Put back" names the card Bravo will have, and the notice is drawn there.
        let put_back = body
            .split("<form")
            .find(|f| f.contains(">Put back</button>"))
            .unwrap_or_else(|| panic!("no Put back in {body}"));
        assert!(
            put_back
                .contains(r#"<input type="hidden" name="back" value="/ui/watchlist#card-m-2">"#),
            "{put_back}"
        );
        let (to, body) = follow(
            f.post(
                "/ui/list/add",
                "media_type=m&tmdb_id=2&back=/ui/watchlist%23card-m-2",
            )
            .await,
        )
        .await;
        assert_eq!(to, "/ui/watchlist?did=back&title=m.2#card-m-2");
        assert_eq!(
            notices(&body),
            [(true, "Bravo is back on your list.".to_string())]
        );
        assert!(!body.contains(heading), "{body}");
        assert!(
            crate::ui::test_support::card_of(&body, r#"id="card-m-2""#).contains(
                r#"<p class="notice good" id="card-m-2" role="status">Bravo is back on your list.</p>"#
            ),
            "{body}"
        );
    }

    /// Finding 33: an admin's change of another user's list names that user, by a lookup of the id
    /// its address carries.
    #[tokio::test]
    async fn a_change_of_another_users_list_names_whose_list_it_is() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let alex_token = session(&f.store, &alex).await;
        let sam = f.sam.id.clone();
        for (path, form, did, words) in [
            ("/ui/list/add", "", "added", "Alpha is on Sam's list."),
            (
                "/ui/list/keep",
                "&keep=1",
                "kept",
                "Alpha is kept forever on Sam's list.",
            ),
            (
                "/ui/list/keep",
                "&keep=0",
                "unkept",
                "Alpha is no longer kept forever on Sam's list.",
            ),
            ("/ui/list/remove", "", "removed", "Alpha is off Sam's list."),
        ] {
            let resp = f
                .post_as(
                    &alex_token,
                    path,
                    &format!("media_type=m&tmdb_id=1&user_id={sam}{form}&back=/ui/title/m/1"),
                )
                .await;
            let to = location(&resp).to_string();
            assert_eq!(
                to,
                format!("/ui/title/m/1?did={did}&title=m.1&user={sam}"),
                "{path}{form}"
            );
            let body = body_text(f.ui.handle(signed(get(&to), &alex_token)).await).await;
            assert_eq!(notices(&body), [(true, words.to_string())], "{to}");
        }
        // The admin's own list names nobody, though the form named the admin.
        let resp = f
            .post_as(
                &alex_token,
                "/ui/list/add",
                &format!(
                    "media_type=m&tmdb_id=1&user_id={}&back=/ui/watchlist",
                    alex.id
                ),
            )
            .await;
        assert_eq!(location(&resp), "/ui/watchlist?did=added&title=m.1");
    }

    /// Fix round 1, N-I1: a list page draws a notice only when the lists agree with it as the page
    /// is drawn, so an address made by hand cannot say a title is on a list it is not on: "is on",
    /// "is back on" and "was already on" need the entry, "is off" and "is not on" need none, "is
    /// kept forever" and "was already kept" need the entry kept, "is no longer kept" and "was not
    /// kept" need it not kept. A title with no record, a `user` that is not shaped as a user id or
    /// names no user, and a `did` or a `title` the pages do not know draw nothing. A way back that
    /// is not one goes to the watchlist, as before, with the notice beside it.
    #[tokio::test]
    async fn a_list_notice_draws_only_when_the_lists_agree_with_it() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        let page = |query: String| {
            let req = signed(get(&format!("/ui/watchlist?{query}")), &f.token);
            async { body_text(f.ui.handle(req).await).await }
        };
        let off = ["removed", "absent"];
        let on = ["added", "back", "had"];
        let kept = ["kept", "already-kept"];
        let unkept = ["unkept", "not-kept"];
        // Alpha on no list, then on Sam's, then kept forever there, then taken off it. "Is off"
        // needs the left record a removal leaves, so it is drawn only after the removal.
        for (state, agree) in [
            ("on no list", vec!["absent"]),
            ("listed", [&on[..], &unkept[..]].concat()),
            ("kept", [&on[..], &kept[..]].concat()),
            ("removed", off.to_vec()),
        ] {
            match state {
                "listed" => list(&f.store, &f.sam, MediaType::Movie, 1, false).await,
                "kept" => {
                    f.post("/ui/list/keep", "media_type=m&tmdb_id=1&keep=1")
                        .await;
                }
                "removed" => {
                    f.post("/ui/list/remove", "media_type=m&tmdb_id=1").await;
                }
                _ => {}
            }
            for did in [&on[..], &off[..], &kept[..], &unkept[..]].concat() {
                let body = page(format!("did={did}&title=m.1")).await;
                assert_eq!(
                    notices(&body).len(),
                    usize::from(agree.contains(&did)),
                    "{state}: {did}"
                );
            }
        }
        // A key made up by hand, which the library does not know, draws no sentence.
        for did in [&on[..], &off[..], &kept[..], &unkept[..]].concat() {
            let query = format!("did={did}&title=m.999");
            assert_eq!(notices(&page(query.clone()).await), [], "{query}");
        }
        for query in [
            "did=added&title=m.1&user=not-an-id",
            "did=added&title=m.1&user=ffffffffffffffff",
            "did=removed&title=m.1&user=ffffffffffffffff",
            "did=added&title=x.1",
            "did=added&title=m.one",
            "did=added",
            "did=listed&title=m.1",
            "did=user-added&title=m.1",
            "title=m.1",
        ] {
            assert_eq!(notices(&page(query.to_string()).await), [], "{query}");
        }
        // Alpha has left Sam's list by now, so the add puts it back.
        let resp = f
            .post(
                "/ui/list/add",
                "media_type=m&tmdb_id=1&back=https://evil.example",
            )
            .await;
        assert_eq!(location(&resp), "/ui/watchlist?did=back&title=m.1");
    }

    /// Fix round 2, NB-I1: a title can be on a list with no title record, as one added at the
    /// debrid service or one a person started watching is until its details are read. Its notice
    /// is drawn all the same, the title named as its card names it, from the library the page
    /// loaded: by the copy that was identified, or "The title" when nothing gives a name. Movie 2
    /// has an identified copy and movie 3 has neither; each is kept forever, stopped keeping and
    /// taken off Sam's list.
    #[tokio::test]
    async fn a_title_with_no_record_is_named_in_its_notice_as_its_card_names_it() {
        let f = fixture().await;
        hold(&f.store, MediaType::Movie, 2).await;
        list(&f.store, &f.sam, MediaType::Movie, 2, false).await;
        list(&f.store, &f.sam, MediaType::Movie, 3, false).await;
        for (id, name) in [(2, "Identified 2"), (3, "The title")] {
            assert!(f.store.get_title(MediaType::Movie, id).await.is_none());
            for (path, form, words) in [
                ("keep", "keep=1", format!("{name} is kept forever.")),
                (
                    "keep",
                    "keep=0",
                    format!("{name} is no longer kept forever."),
                ),
                ("remove", "", format!("{name} is off your list.")),
            ] {
                let resp = f
                    .post(
                        &format!("/ui/list/{path}"),
                        &format!("media_type=m&tmdb_id={id}&{form}"),
                    )
                    .await;
                let req = signed(get(location(&resp)), &f.token);
                let body = body_text(f.ui.handle(req).await).await;
                assert_eq!(notices(&body), [(true, words.clone())], "{id}: {words}");
            }
        }
    }

    /// Fix round 1, N-M3: what a removal or a keep did is decided from the lists read through a
    /// call that reports its failure; when that read fails, the change is still made and its way
    /// back carries no notice, rather than one chosen from an empty answer.
    #[tokio::test]
    async fn a_change_whose_lists_could_not_be_read_first_comes_back_with_no_notice() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Left);
        let resp = f
            .post(
                "/ui/list/keep",
                "media_type=m&tmdb_id=1&keep=1&back=/ui/library",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/library");
        let entries = f.store.all_list_entries().await;
        assert!(f.entry_of(&entries, &f.sam, 1).unwrap().keep_forever);
    }

    /// A way back to the Search page that keeps a card's fragment and carries no notice says so
    /// with `card=1`, which the page reads to leave its box unfocused, so that the browser lands
    /// on the card: the redirect of a change that says nothing of itself, here a keep whose lists
    /// could not be read first. A way back to another page is left as it was.
    #[tokio::test]
    async fn a_change_with_no_notice_back_to_a_search_at_a_card_says_it_points_at_the_card() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        f.store
            .put_undecodable_list_row(crate::store::ListTable::Left);
        for (back, to) in [
            (
                "/ui/search?q=alpha%26pages=2%23card-m-1",
                "/ui/search?q=alpha&pages=2&card=1#card-m-1",
            ),
            (
                "/ui/search?q=alpha%23card-m-1",
                "/ui/search?q=alpha&card=1#card-m-1",
            ),
            ("/ui/search?q=alpha", "/ui/search?q=alpha"),
            ("/ui/library%23card-m-1", "/ui/library#card-m-1"),
        ] {
            let resp = f
                .post(
                    "/ui/list/keep",
                    &format!("media_type=m&tmdb_id=1&keep=1&back={back}"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{back}");
            assert_eq!(location(&resp), to, "{back}");
        }
    }

    /// The link of a refused list change, or of a list form that cannot be read, back to the
    /// Search page at a card carries `card=1`, so the page leaves its box unfocused and the
    /// browser lands on the card. A link back to another page is left as it was.
    #[tokio::test]
    async fn a_refused_change_back_to_a_search_at_a_card_says_it_points_at_the_card() {
        let f = fixture().await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        let ann = person(&f.store, "Ann", Role::User).await;
        let link = |to: &str| format!(r#"<a href="{to}">Back to the page you came from.</a>"#);
        for (form, status) in [
            // `keep` missing: the form cannot be read.
            ("media_type=m&tmdb_id=1", StatusCode::BAD_REQUEST),
            // Another user's list, named by someone who is not an admin.
            (
                &*format!("media_type=m&tmdb_id=1&keep=1&user_id={}", ann.id),
                StatusCode::FORBIDDEN,
            ),
        ] {
            for (back, to) in [
                (
                    "/ui/search?q=alpha%23card-m-1",
                    "/ui/search?q=alpha&amp;card=1#card-m-1",
                ),
                ("/ui/library%23card-m-1", "/ui/library#card-m-1"),
            ] {
                let resp = f
                    .post("/ui/list/keep", &format!("{form}&back={back}"))
                    .await;
                assert_eq!(resp.status(), status, "{form} {back}");
                let body = body_text(resp).await;
                assert!(body.contains(&link(to)), "{form} {back}: {body}");
            }
        }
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
        assert_eq!(
            resp.headers()["location"],
            "/ui/search?q=inception&did=added&title=m.27205"
        );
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
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"<p>Only an admin can change another user's list. <a href="/ui/watchlist">Go to your watchlist.</a></p>"#
                ),
                "{path}: {body}"
            );
            assert_wording(&body);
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

    /// Finding 47 of the follow-up: an add waits for TMDB's answer for its title no longer than the
    /// page's bound. With no record of the title it is then refused as when TMDB fails, and adds
    /// nothing; with a record stored, such as a search's, it adds the title from that record, as
    /// when TMDB fails. Either answers well before the client's own timeout of 10 seconds.
    #[tokio::test]
    async fn an_add_waits_for_tmdb_no_longer_than_the_bound() {
        let f = fixture().await;
        let tmdb = crate::test_loopback::serve(
            Vec::new(),
            Some(crate::test_loopback::Step::HangUntilClosed),
        )
        .await;
        let mut app = f.app.clone();
        app.tmdb_client = std::sync::Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap(),
        );
        let wait = Duration::from_millis(300);
        let ui = UiService::new(app).with_tmdb_wait(wait);
        let add = |form: &'static str| {
            let ui = ui.clone();
            let token = f.token.clone();
            async move {
                let at = std::time::Instant::now();
                let resp = tokio::time::timeout(
                    Duration::from_secs(8),
                    ui.handle(signed(post("/ui/list/add", form), &token)),
                )
                .await
                .expect("the add answers within the bound");
                (resp, at.elapsed())
            }
        };
        let (resp, took) = add("media_type=m&tmdb_id=1").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(took >= wait, "{took:?}");
        let body = body_text(resp).await;
        assert!(body.contains(TITLE_UNREADABLE), "{body}");
        assert!(f.store.all_list_entries().await.is_empty());

        let stub = TitleRecord {
            title: "Stub Film".into(),
            fetched_at: 0,
            ..Default::default()
        };
        f.store
            .put_title(MediaType::Movie, 2, stub.clone())
            .await
            .unwrap();
        let (resp, _) = add("media_type=m&tmdb_id=2").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(f
            .entry_of(&f.store.all_list_entries().await, &f.sam, 2)
            .is_some());
        assert_eq!(
            f.store.get_title(MediaType::Movie, 2).await,
            Some(stub),
            "nothing came from TMDB to write over the stub"
        );
    }

    /// Task 13 of the follow-up fixes: a user whose record is there and cannot be read is not a
    /// user who is gone. An admin's add, keep or remove on such a user's list is refused as the
    /// users page refuses a change to them, with 500 and "That user's record could not be read, so
    /// nothing was changed.", and nothing changes.
    #[tokio::test]
    async fn an_admin_naming_a_user_whose_record_cannot_be_read_gets_500_and_nothing_changes() {
        let f = fixture().await;
        let alex = person(&f.store, "Alex", Role::Admin).await;
        let alex_token = session(&f.store, &alex).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        known(&f.store, MediaType::Movie, 1, "Alpha", None, None).await;
        list(&f.store, &jo, MediaType::Movie, 1, false).await;
        f.store.put_raw_user_row(&jo.id, b"not a user");
        let before = f.lists().await;
        for (path, extra) in [
            ("/ui/list/add", ""),
            ("/ui/list/remove", ""),
            ("/ui/list/keep", "&keep=1"),
        ] {
            let form = format!("media_type=m&tmdb_id=1&user_id={}{extra}", jo.id);
            let resp = f.post_as(&alex_token, path, &form).await;
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            let body = body_text(resp).await;
            assert!(
                body.contains("That user's record could not be read, so nothing was changed."),
                "{body}"
            );
            assert!(!body.contains("no longer exists"), "{body}");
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
            assert_eq!(
                location(&resp),
                format!("/ui/watchlist?did=removed&title=m.{id}")
            );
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
        assert_eq!(location(&resp), "/ui/watchlist?did=back&title=m.1");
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
                // The watchlist, with nothing beside it but what the change did (finding 33).
                let to = location(&resp);
                let (at, query) = to.split_once('?').unwrap();
                assert_eq!(at, "/ui/watchlist", "{path}{back}");
                let fields: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect();
                assert_eq!(fields.len(), 2, "{path}{back}: {to}");
                assert_eq!(fields[0].0, "did", "{path}{back}: {to}");
                assert_eq!(fields[1], ("title".into(), "m.1".into()), "{path}{back}");
            }
        }
        let resp = f
            .post(
                "/ui/list/add",
                "media_type=m&tmdb_id=1&back=/ui/library?show=mine",
            )
            .await;
        assert_eq!(location(&resp), "/ui/library?show=mine&did=back&title=m.1");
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

    /// Whether `html` holds a "Put back" form for movie or show `id`. It asks TMDB for the title
    /// first, so it carries the words its button shows while it waits (finding 6).
    fn puts_back(html: &str, media: &str, id: u64) -> bool {
        html.contains(r#"action="/ui/list/add""#)
            && html.contains(&format!(r#"name="media_type" value="{media}""#))
            && html.contains(&format!(r#"name="tmdb_id" value="{id}""#))
            // It comes back to the card the title will have (finding 42 of the follow-up).
            && html.contains(&format!(
                r#"name="back" value="/ui/watchlist#card-{media}-{id}""#
            ))
            && html.contains(">Put back</button>")
            && crate::ui::test_support::busy_words(html)
                == [(
                    "/ui/list/add".to_string(),
                    Some("Putting back…".to_string()),
                )]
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

    /// Each of the viewer's entries has a card with their progress on it, and no line that says
    /// when or how the entry was added, which a title's page gives (finding 17).
    #[tokio::test]
    async fn the_watchlist_page_shows_each_entry_with_the_viewers_progress() {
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
            EntryOrigin::Setup,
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
        // The page is one `.watchlist`, where every card is the viewer's, so the stylesheet draws
        // no outline of the viewer's own titles there (round 1, C-I1).
        assert!(
            body.contains(r#"<main><div class="watchlist"><h1>My watchlist</h1>"#),
            "{body}"
        );
        // Charlie waits to be fetched, so the row of filters is drawn, and "All" says the count
        // (rule 16 of the watchlist-fetch-states design).
        assert!(
            body.contains(r#"href="/ui/watchlist" aria-current="true">All 3</a>"#),
            "{body}"
        );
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
        // Alpha, watched, is under "Watched", and Charlie under "Not started": each card's line
        // would only repeat its heading, so neither has one (finding P-M1 of round 1).
        assert_eq!(
            groups(&body),
            want(&[
                ("Continue watching", &["Bravo"]),
                ("Not started", &["Charlie"]),
                ("Watched", &["Alpha"]),
            ])
        );
        let alpha = card_of(&body, "Alpha");
        assert!(!alpha.contains(r#"class="progress""#), "{alpha}");
        assert!(alpha.contains(">Keep forever</button>"), "{alpha}");
        assert!(alpha.contains(">Remove</button>"), "{alpha}");
        let bravo = card_of(&body, "Bravo");
        assert!(
            bravo.contains(r#"<p class="progress">3 of 10 watched</p>"#),
            "{bravo}"
        );
        // Every title here is Sam's, so a card names only the others who list it, and draws
        // their initials alone (finding 39 of the follow-up).
        assert!(
            bravo.contains(r#"<p class="reason">Also on Jo's list</p>"#),
            "{bravo}"
        );
        assert!(
            bravo.contains(
                r#"<p class="who" aria-hidden="true"><span class="initial">J</span></p>"#
            ),
            "{bravo}"
        );
        let charlie = card_of(&body, "Charlie");
        assert!(!charlie.contains(r#"class="progress""#), "{charlie}");
        assert!(charlie.contains(">Stop keeping</button>"), "{charlie}");
        // Charlie is kept, but the library holds no copy of it, so its state is that it waits.
        assert!(
            charlie.contains(r#"<p class="reason">Waiting to be fetched</p>"#),
            "{charlie}"
        );
        assert!(!charlie.contains(r#"class="who""#), "{charlie}");
        assert!(!alpha.contains(r#"class="reason""#), "{alpha}");
        assert!(!body.contains("your list"), "{body}");
        // When and how each entry was added is on the title's page, not on the card.
        for card in [alpha, bravo, charlie] {
            assert!(!card.contains("since"), "{card}");
            assert!(!card.contains("added"), "{card}");
        }
        // Charlie is kept but not finished, so it is under "Not started", and only a kept card
        // under "Watched" carries the kept note.
        assert!(!charlie.contains(KEPT), "{charlie}");
        assert!(!charlie.contains(r#"class="note""#), "{charlie}");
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

    /// When and how an entry was added leaves its watchlist card, and the title's page gives it
    /// under "Who lists it", here for a title the user added at the debrid service, in the words
    /// of the pages (finding 17).
    #[tokio::test]
    async fn when_and_how_an_entry_was_added_is_on_the_titles_page_and_not_on_its_card() {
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
        let says = format!(
            "On your list since {}, because it was added at the debrid service.",
            short_date(10)
        );
        let (_, body) = f.page().await;
        let card = card_of(&body, "Alpha");
        assert!(!card.contains(&says), "{card}");
        assert!(!card.contains("debrid service"), "{card}");
        assert_wording(&body);
        let resp = f.ui.handle(signed(get("/ui/title/m/1"), &f.token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let page = body_text(resp).await;
        assert!(
            page.contains(&format!(r#"<span class="line">{says}</span>"#)),
            "{page}"
        );
        assert_wording(&page);
    }

    /// The record of a show TMDB lists `episodes` regular episodes of, `aired` of them aired,
    /// with `status`, fetched just now.
    fn show_record(
        name: &str,
        status: Option<ShowStatus>,
        episodes: Option<u32>,
        aired: Option<u32>,
    ) -> TitleRecord {
        TitleRecord {
            title: name.into(),
            year: Some("2010".into()),
            status,
            episode_count: episodes,
            aired_episode_count: aired,
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        }
    }

    /// The groups the page should hold, in the form [`groups`] reads them.
    fn want(groups: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        groups
            .iter()
            .map(|(heading, names)| {
                (
                    heading.to_string(),
                    names.iter().map(|n| n.to_string()).collect(),
                )
            })
            .collect()
    }

    /// `user` stopped episode `item` of show `id` ten minutes in, at 1000.
    async fn paused_in(store: &Store, user: &UserRecord, id: u64, item: (u32, u32)) {
        let update = crate::watch_state::WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: id,
            item: ItemWatch {
                season: item.0,
                episode: item.1,
                played: false,
                position_secs: 600,
                last_played_at: Some(1_000),
            },
        };
        store
            .merge_watch(user.id.clone(), vec![update])
            .await
            .unwrap();
    }

    /// My watchlist is in four groups, in the order of what a person picks up next: "Continue
    /// watching", "Up to date", "Not started" and "Watched", each under its heading, and a group
    /// with nothing in it is not drawn. Which group a title is in comes from what its progress
    /// line says (finding 16). Inside a group the titles are in the order that group is read in
    /// (finding 16 of the follow-up): under "Continue watching" and "Watched" the one played
    /// most recently first, under "Up to date" the show whose next episode airs soonest, and
    /// under "Not started" the one put on the list most recently, each with a title that has
    /// nothing to order it by after those that have, and ties in name order. Neither the names
    /// nor the ids run in any of those orders. On this page a card whose progress would only
    /// repeat its group's heading has no progress line (finding P-M1 of round 1), and every kept
    /// card under "Watched", and no other, says it stays because it is kept (finding P-M3).
    #[tokio::test]
    async fn the_watchlist_is_in_four_groups_each_in_the_order_of_what_comes_next() {
        let f = fixture().await;
        let s = &f.store;
        let sam = &f.sam;
        let now = crate::now_unix_secs();
        let airs_in = |days: u64| {
            Some(crate::tmdb_client::NextEpisode {
                season: 1,
                episode: 5,
                air_date: crate::titles::utc_date(now + days * 86_400),
            })
        };
        // Continue watching: a running show with 3 of its 10 aired episodes watched, played at
        // 4000; a show whose record has no count of aired episodes with one watched, at 2000; a
        // film partway through and a show stopped partway through its first episode, both at
        // 1000.
        s.put_title(
            MediaType::Show,
            2,
            show_record("Echo", Some(ShowStatus::Returning), Some(12), Some(10)),
        )
        .await
        .unwrap();
        played(s, sam, MediaType::Show, 2, &[(1, 1), (1, 2), (1, 3)], 4_000).await;
        s.put_title(
            MediaType::Show,
            5,
            show_record("Bravo", Some(ShowStatus::Returning), None, None),
        )
        .await
        .unwrap();
        played(s, sam, MediaType::Show, 5, &[(1, 1)], 2_000).await;
        named(s, MediaType::Movie, 3, "Charlie", None).await;
        hold(s, MediaType::Movie, 3).await;
        partway(s, sam, 3).await;
        s.put_title(
            MediaType::Show,
            10,
            show_record("Juliet", Some(ShowStatus::Returning), Some(8), Some(8)),
        )
        .await
        .unwrap();
        paused_in(s, sam, 10, (1, 1)).await;
        // Not started: a kept film nothing of which is watched and a film waiting for DMM's next
        // run, since the library holds no copy of it, both put on the list at 30, and a show
        // with nothing aired, put on it at 20.
        named(s, MediaType::Movie, 4, "Golf", None).await;
        hold(s, MediaType::Movie, 4).await;
        s.put_title(
            MediaType::Show,
            6,
            show_record("Foxtrot", Some(ShowStatus::Returning), Some(8), Some(0)),
        )
        .await
        .unwrap();
        named(s, MediaType::Movie, 7, "Delta", None).await;
        // Up to date: running shows with every aired episode watched, whose next episodes air in
        // ten days and in three, and one whose record names no next episode.
        for (id, name, next) in [
            (8, "Hotel", airs_in(10)),
            (12, "Lima", airs_in(3)),
            (13, "Mike", None),
        ] {
            s.put_title(
                MediaType::Show,
                id,
                TitleRecord {
                    next_episode: next,
                    ..show_record(name, Some(ShowStatus::Returning), Some(12), Some(4))
                },
            )
            .await
            .unwrap();
            let four = [(1, 1), (1, 2), (1, 3), (1, 4)];
            played(s, sam, MediaType::Show, id, &four, 1_000).await;
        }
        // Watched: a kept film watched at 1000, a kept show that has ended, watched to the end at
        // 3000, and a film watched at 2000 and not kept.
        named(s, MediaType::Movie, 1, "India", None).await;
        hold(s, MediaType::Movie, 1).await;
        played(s, sam, MediaType::Movie, 1, &[(0, 0)], 1_000).await;
        s.put_title(
            MediaType::Show,
            9,
            show_record("Alpha", Some(ShowStatus::Ended), Some(2), Some(2)),
        )
        .await
        .unwrap();
        played(s, sam, MediaType::Show, 9, &[(1, 1), (1, 2)], 3_000).await;
        named(s, MediaType::Movie, 11, "Kilo", None).await;
        hold(s, MediaType::Movie, 11).await;
        played(s, sam, MediaType::Movie, 11, &[(0, 0)], 2_000).await;
        for (media_type, id, keep, at) in [
            (MediaType::Show, 2, false, 10),
            (MediaType::Show, 5, false, 10),
            (MediaType::Movie, 3, false, 10),
            (MediaType::Show, 10, false, 10),
            (MediaType::Movie, 4, true, 30),
            (MediaType::Show, 6, false, 20),
            (MediaType::Movie, 7, false, 30),
            (MediaType::Show, 8, false, 10),
            (MediaType::Show, 12, false, 10),
            (MediaType::Show, 13, false, 10),
            (MediaType::Movie, 1, true, 10),
            (MediaType::Show, 9, true, 10),
            (MediaType::Movie, 11, false, 10),
        ] {
            let mut entry = new_entry(&sam.id, media_type, id, EntryOrigin::Ui, at, false);
            entry.keep_forever = keep;
            s.apply_list_changes(vec![ListChange::Add(entry)], at)
                .await
                .unwrap();
        }

        let (status, body) = f.page().await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            groups(&body),
            want(&[
                ("Continue watching", &["Echo", "Bravo", "Charlie", "Juliet"]),
                ("Up to date", &["Lima", "Hotel", "Mike"]),
                ("Not started", &["Delta", "Golf", "Foxtrot"]),
                ("Watched", &["Alpha", "Kilo", "India"]),
            ])
        );
        // The title waiting for DMM's next run is among those not started, with its ribbon, which
        // says it waits (finding 37 of the follow-up).
        assert!(
            card_of(&body, "Delta").contains(r#"<span class="ribbon ribbon-other">Waiting</span>"#),
            "{body}"
        );
        // A progress line that says more than the heading stays; one that would repeat it goes.
        for (name, line) in [
            ("Bravo", Some("1 watched")),
            ("Charlie", Some("Partway through")),
            ("Echo", Some("3 of 10 watched")),
            ("Juliet", Some("Partway through S01E01")),
            ("Delta", None),
            ("Foxtrot", None),
            ("Golf", None),
            ("Hotel", Some("4 of 4 watched")),
            ("Lima", Some("4 of 4 watched")),
            ("Mike", Some("4 of 4 watched")),
            ("Alpha", Some("2 of 2 watched")),
            ("India", None),
            ("Kilo", None),
        ] {
            let card = card_of(&body, name);
            match line {
                Some(line) => assert!(
                    card.contains(&format!(r#"</h3><p class="progress">{line}</p>"#)),
                    "{name}: {card}"
                ),
                None => assert!(!card.contains(r#"class="progress""#), "{name}: {card}"),
            }
        }
        // Juliet's progress line already says where Sam stopped, so no line under it says it
        // again (round 1 of task 9, W-M2).
        assert!(
            !card_of(&body, "Juliet").contains(r#"class="coming""#),
            "{body}"
        );
        // A kept card under "Watched" says why it stays, unless its own line already says it is
        // kept forever (round 1 of task 9, W-M4): Alpha, whose copy the library does not hold,
        // waits to be fetched and says why it stays; India, held, says "Kept forever" once. A kept
        // card elsewhere, and a card under "Watched" that is not kept, say neither.
        const STAYS: &str = r#"<p class="note">It stays because it is kept forever.</p>"#;
        for (name, says) in [
            ("Alpha", true),
            ("India", false),
            ("Kilo", false),
            ("Golf", false),
        ] {
            assert_eq!(card_of(&body, name).contains(STAYS), says, "{name}");
        }
        assert!(
            card_of(&body, "India").contains(r#"<p class="reason">Kept forever</p>"#),
            "{body}"
        );
        assert_eq!(body.matches(r#"class="note""#).count(), 1, "{body}");
        // Each group's titles are a list of their own, which the one view switch changes.
        assert_eq!(
            body.matches(r#"class="titles grid" data-back="/ui/watchlist""#)
                .count(),
            4
        );
        assert_eq!(body.matches(r#"class="view-switch""#).count(), 1);
        // A title here waits to be fetched, so the row of filters is drawn, and "All" says the
        // count (rule 16 of the watchlist-fetch-states design).
        assert!(
            body.contains(r#"href="/ui/watchlist" aria-current="true">All 13</a>"#),
            "{body}"
        );
        assert_wording(&body);

        // A group with nothing in it is not drawn.
        for id in [8, 12, 13] {
            f.post("/ui/list/remove", &format!("media_type=s&tmdb_id={id}"))
                .await;
        }
        let (_, body) = f.page().await;
        let headings: Vec<String> = groups(&body).into_iter().map(|(h, _)| h).collect();
        assert_eq!(headings, ["Continue watching", "Not started", "Watched"]);
        assert!(!body.contains("Up to date"), "{body}");
        // The titles that left the list are below the groups.
        let left = body.find(r#"<section class="left""#).expect("Hotel left");
        assert!(body.rfind(r#"<section class="group">"#).unwrap() < left);
    }

    /// A card says the viewer's progress first under the title's name, as the card's main fact
    /// (finding 17). Then a show the viewer is partway through says where they stopped, running
    /// or ended, and a running show they are up to date with says what airs next, in the words
    /// of the title's page (finding 40 of the follow-up); a film's card says neither.
    #[tokio::test]
    async fn a_watchlist_card_says_the_progress_first_then_where_the_viewer_stopped_or_what_airs_next(
    ) {
        let f = fixture().await;
        let s = &f.store;
        let sam = &f.sam;
        let jo = person(s, "Jo", Role::User).await;
        let now = crate::now_unix_secs();
        let airs = crate::titles::utc_date(now + 3 * 86_400);
        let day = chrono::NaiveDate::parse_from_str(&airs, "%Y-%m-%d")
            .unwrap()
            .format("%-d %b %Y")
            .to_string();
        let next = Some(crate::tmdb_client::NextEpisode {
            season: 1,
            episode: 7,
            air_date: airs,
        });
        s.put_title(
            MediaType::Show,
            1,
            TitleRecord {
                next_episode: next.clone(),
                ..show_record("Kilo", Some(ShowStatus::Returning), Some(10), Some(6))
            },
        )
        .await
        .unwrap();
        s.put_title(
            MediaType::Show,
            2,
            show_record("Lima", Some(ShowStatus::Ended), Some(4), Some(4)),
        )
        .await
        .unwrap();
        named(s, MediaType::Movie, 3, "Mike", None).await;
        s.put_title(
            MediaType::Show,
            4,
            TitleRecord {
                next_episode: next,
                ..show_record("Oscar", Some(ShowStatus::Returning), Some(10), Some(6))
            },
        )
        .await
        .unwrap();
        for (media_type, id) in [
            (MediaType::Show, 1),
            (MediaType::Show, 2),
            (MediaType::Movie, 3),
            (MediaType::Show, 4),
        ] {
            hold(s, media_type.clone(), id).await;
            list(s, sam, media_type, id, false).await;
        }
        list(s, &jo, MediaType::Show, 1, false).await;
        played(s, sam, MediaType::Show, 1, &[(1, 1), (1, 2)], 1_000).await;
        played(s, sam, MediaType::Show, 2, &[(1, 1)], 1_000).await;
        // Lima: Sam watched the first episode and stopped partway through the second.
        paused_in(s, sam, 2, (1, 2)).await;
        played(s, sam, MediaType::Movie, 3, &[(0, 0)], 1_000).await;
        let six: Vec<(u32, u32)> = (1..=6).map(|e| (1, e)).collect();
        played(s, sam, MediaType::Show, 4, &six, 1_000).await;

        let (_, body) = f.page().await;

        let kilo = card_of(&body, "Kilo");
        assert!(
            kilo.contains(
                r#"</h3><p class="progress">2 of 6 watched</p><p class="coming">Last watched S01E02</p><p class="reason">Also on Jo's list</p>"#
            ),
            "{kilo}"
        );
        assert!(!kilo.contains("airs"), "{kilo}");
        let lima = card_of(&body, "Lima");
        assert!(
            lima.contains(
                r#"</h3><p class="progress">1 of 4 watched</p><p class="coming">Partway through S01E02</p><div class="buttons">"#
            ),
            "{lima}"
        );
        let oscar = card_of(&body, "Oscar");
        assert!(
            oscar.contains(&format!(
                r#"</h3><p class="progress">6 of 6 watched</p><p class="coming">S01E07 airs on {day}</p><div class="buttons">"#
            )),
            "{oscar}"
        );
        // A watched film is under "Watched", whose heading says what its line would, and nobody
        // else lists it, so it has no line under its name.
        let mike = card_of(&body, "Mike");
        assert!(mike.contains(r#"</h3><div class="buttons">"#), "{mike}");
        assert_eq!(body.matches(r#"class="coming""#).count(), 3, "{body}");
        assert_wording(&body);
    }

    /// Finding 39 of the follow-up: on My watchlist, where every title is the viewer's, a card
    /// never says "On your list" and never shows the viewer's initial. It names only the others,
    /// after the title's state when it has one, and a plain title nobody else lists has no such
    /// line. The library's card of the same title keeps naming the viewer's list.
    #[tokio::test]
    async fn on_my_watchlist_a_card_names_only_the_others_who_list_the_title() {
        let f = fixture().await;
        let s = &f.store;
        let sam = &f.sam;
        let jo = person(s, "Jo", Role::User).await;
        let james = person(s, "James", Role::User).await;
        let alex = person(s, "Alex", Role::User).await;
        for (id, name) in [
            (1, "Alpha"),
            (2, "Bravo"),
            (3, "Charlie"),
            (4, "Delta"),
            (5, "Echo"),
            (6, "Foxtrot"),
            (7, "Golf"),
        ] {
            named(s, MediaType::Movie, id, name, None).await;
        }
        for id in [1, 2, 3, 4, 6] {
            hold(s, MediaType::Movie, id).await;
        }
        // Alpha: Sam's alone. Bravo: Jo's too. Charlie: kept, and James's and Jo's too. Delta:
        // Alex's, James's and Jo's too. Echo: waiting for DMM's next run, and Jo's too. Foxtrot:
        // Jo's too, and Jo keeps it, not Sam. Golf: Jo's too, and a run found it has no IMDB id.
        for (id, keep) in [
            (1, false),
            (2, false),
            (3, true),
            (4, false),
            (5, false),
            (6, false),
            (7, false),
        ] {
            list(s, sam, MediaType::Movie, id, keep).await;
        }
        for (user, ids) in [
            (&jo, &[2, 3, 4, 5, 7][..]),
            (&james, &[3, 4]),
            (&alex, &[4]),
        ] {
            for id in ids {
                list(s, user, MediaType::Movie, *id, false).await;
            }
        }
        list(s, &jo, MediaType::Movie, 6, true).await;
        s.record_no_imdb_id(movie_slot(7), crate::now_unix_secs() - 86_400)
            .await
            .unwrap();

        let (status, body) = f.page().await;

        assert_eq!(status, StatusCode::OK);
        let reason = |name: &str| {
            let card = card_of(&body, name);
            card.split(r#"<p class="reason">"#)
                .nth(1)
                .map(|r| r.split("</p>").next().unwrap().to_string())
        };
        assert_eq!(reason("Alpha"), None);
        assert_eq!(reason("Bravo").as_deref(), Some("Also on Jo's list"));
        assert_eq!(
            reason("Charlie").as_deref(),
            Some("Kept forever, also on James's and Jo's lists")
        );
        assert_eq!(
            reason("Delta").as_deref(),
            Some("Also on Alex's, James's and Jo's lists")
        );
        assert_eq!(
            reason("Echo").as_deref(),
            Some("Waiting to be fetched, also on Jo's list")
        );
        // Round 1 of task 9: whose keep it is (W-M3), and a sentence of its own after a colon
        // (W-I1).
        assert_eq!(
            reason("Foxtrot").as_deref(),
            Some("Also on Jo's list, where it is kept forever")
        );
        assert!(
            card_of(&body, "Foxtrot").contains(">Keep forever</button>"),
            "{body}"
        );
        assert_eq!(
            reason("Golf").as_deref(),
            Some("Cannot be fetched: its details are incomplete. Also on Jo's list.")
        );
        let initials = |name: &str| {
            card_of(&body, name)
                .split(r#"<span class="initial">"#)
                .skip(1)
                .map(|i| i.split("</span>").next().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert!(initials("Alpha").is_empty());
        assert_eq!(initials("Bravo"), ["J"]);
        assert_eq!(initials("Delta"), ["A", "J", "J"]);
        assert!(!body.contains("your list"), "{body}");
        assert_wording(&body);

        // The library names Sam's list, with any number of others.
        let resp = f.ui.handle(signed(get("/ui/library"), &f.token)).await;
        let library = body_text(resp).await;
        for (name, line) in [
            ("Alpha", "On your list"),
            (
                "Charlie",
                "On your list and on James's and Jo's, kept forever",
            ),
            ("Delta", "On your list and on Alex's, James's and Jo's"),
            ("Foxtrot", "On your list and Jo's, kept forever by Jo"),
            (
                "Golf",
                "On your list and Jo's, cannot be fetched: its details are incomplete",
            ),
        ] {
            assert!(
                card_of(&library, name).contains(&format!(r#"<p class="reason">{line}</p>"#)),
                "{name}: {library}"
            );
        }
        assert_eq!(
            card_of(&library, "Delta")
                .matches(r#"class="initial""#)
                .count(),
            4
        );
    }

    /// When the viewer's watch state cannot be read, the page says so in one sentence and draws
    /// every title in one list, with no group and no card that says anything of progress or of
    /// what is coming (finding P-M2 of round 1).
    #[tokio::test]
    async fn a_watch_state_that_cannot_be_read_gives_one_list_and_says_so() {
        let f = fixture().await;
        let s = &f.store;
        let mut kilo = show_record("Kilo", Some(ShowStatus::Returning), Some(10), Some(6));
        kilo.next_episode = Some(crate::tmdb_client::NextEpisode {
            season: 1,
            episode: 7,
            air_date: crate::titles::utc_date(crate::now_unix_secs() + 3 * 86_400),
        });
        s.put_title(MediaType::Show, 1, kilo).await.unwrap();
        named(s, MediaType::Movie, 2, "Lima", None).await;
        // Lima went on the list after Kilo and was played after it, so a list ordered by either
        // would put Lima first (round 1 of task 9, W-M6).
        for (media_type, id, at) in [(MediaType::Show, 1, 10), (MediaType::Movie, 2, 50)] {
            hold(s, media_type.clone(), id).await;
            let mut entry = new_entry(&f.sam.id, media_type, id, EntryOrigin::Ui, at, false);
            entry.keep_forever = true;
            s.apply_list_changes(vec![ListChange::Add(entry)], at)
                .await
                .unwrap();
        }
        played(s, &f.sam, MediaType::Show, 1, &[(1, 1)], 1_000).await;
        played(s, &f.sam, MediaType::Movie, 2, &[(0, 0)], 5_000).await;
        s.put_raw_watch_row(&f.sam.id, MediaType::Movie, 3, b"from a later build");

        let (status, body) = f.page().await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<p class="problem">Your progress could not be read just now.</p>"#),
            "{body}"
        );
        assert!(groups(&body).is_empty(), "{body}");
        assert!(!body.contains("<h2>"), "{body}");
        assert_eq!(
            body.matches(r#"class="titles grid" data-back="/ui/watchlist""#)
                .count(),
            1
        );
        for name in ["Kilo", "Lima"] {
            let card = card_of(&body, name);
            for class in ["progress", "coming", "note"] {
                assert!(
                    !card.contains(&format!(r#"class="{class}""#)),
                    "{name}: {card}"
                );
            }
        }
        assert!(body.contains("2 titles"), "{body}");
        // The one list is in the order it had, by name (finding 16 of the follow-up).
        assert!(
            body.find("Kilo").unwrap() < body.find("Lima").unwrap(),
            "{body}"
        );
        // The one list names no list of Sam's either (finding 39 of the follow-up).
        assert!(
            card_of(&body, "Kilo").contains(r#"<p class="reason">Kept forever</p>"#),
            "{body}"
        );
        assert!(!body.contains("your list"), "{body}");
        assert_wording(&body);
    }

    // ── the filters ───────────────────────────────────────────────────────────

    impl Fixture {
        /// The page at `path`, as Sam sees it.
        async fn page_at(&self, path: &str) -> String {
            let resp = self.ui.handle(signed(get(path), &self.token)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            body_text(resp).await
        }
    }

    /// Put the films `films`, each an id and a name, on Sam's list, none kept.
    async fn sams_films(f: &Fixture, films: &[(u64, &str)]) {
        for (id, name) in films {
            named(&f.store, MediaType::Movie, *id, name, None).await;
            list(&f.store, &f.sam, MediaType::Movie, *id, false).await;
        }
    }

    /// Two plain films the library holds, Alpha and Bravo, on Sam's list.
    async fn two_plain(f: &Fixture) {
        sams_films(f, &[(1, "Alpha"), (2, "Bravo")]).await;
        hold(&f.store, MediaType::Movie, 1).await;
        hold(&f.store, MediaType::Movie, 2).await;
    }

    /// Delta, a film on Sam's list the library holds no copy of and no run has tried, waits.
    async fn delta_waiting(f: &Fixture) {
        sams_films(f, &[(4, "Delta")]).await;
    }

    /// Sam's list with [`two_plain`] and a film in each state: Charlie being fetched, Delta
    /// waiting, Echo not found yet and Foxtrot that cannot be fetched.
    async fn one_in_each_state(f: &Fixture) {
        use crate::store::OwnedStatus;
        use crate::ui::model::test_support::{hash, record};
        let s = &f.store;
        let yesterday = crate::now_unix_secs() - 86_400;
        two_plain(f).await;
        delta_waiting(f).await;
        sams_films(f, &[(3, "Charlie"), (5, "Echo"), (6, "Foxtrot")]).await;
        s.put_owned(hash(3), record(MediaType::Movie, 3, OwnedStatus::Pending))
            .await
            .unwrap();
        s.record_fetch_miss(movie_slot(5), yesterday).await.unwrap();
        s.record_no_imdb_id(movie_slot(6), yesterday).await.unwrap();
    }

    /// The row of filters on `body`, as it is drawn; `None` when the page draws none.
    fn filters_of(body: &str) -> Option<&str> {
        let at = body.find(r#"<nav class="filters""#)?;
        Some(&body[at..at + body[at..].find("</nav>").unwrap() + "</nav>".len()])
    }

    /// The names on the cards of `body`, in order.
    fn names_of(body: &str) -> Vec<String> {
        body.split(r#"<h3 class="name">"#)
            .skip(1)
            .map(|h3| {
                let link = h3.split("</a>").next().unwrap();
                let text = &link[link.find('>').unwrap() + 1..];
                text.split(r#" <span class="year">"#)
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// Rules 16 and 17 of the watchlist-fetch-states design: under the heading, a row of filters,
    /// "All" and then a filter for each state a title of the list is in, in the order "Fetching",
    /// "Waiting", "Not found yet" and "Cannot be fetched", each saying how many titles it holds,
    /// and "All" marked as the one chosen. The row says the list's count, so the page does not say
    /// it again.
    #[tokio::test]
    async fn my_watchlist_draws_a_filter_for_each_state_with_its_count() {
        let f = fixture().await;
        one_in_each_state(&f).await;
        let body = f.page_at("/ui/watchlist").await;
        assert_eq!(
            filters_of(&body),
            Some(concat!(
                r#"<nav class="filters" aria-label="Filter">"#,
                r#"<a class="pill on" href="/ui/watchlist" aria-current="true">All 6</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=fetching">Fetching 1</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=waiting">Waiting 1</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=not-found">Not found yet 1</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=cannot-fetch">Cannot be fetched 1</a>"#,
                "</nav>",
            )),
            "{body}"
        );
        let heading = body.find("<h1>My watchlist</h1>").unwrap();
        let row = body.find(r#"<nav class="filters""#).unwrap();
        assert!(heading < row, "{body}");
        assert!(row < body.find(r#"<section class="group">"#).unwrap());
        assert!(!body.contains("6 titles"), "{body}");
        assert_eq!(
            groups(&body),
            want(&[(
                "Not started",
                &["Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot"]
            )])
        );
        assert_wording(&body);
    }

    /// Rule 17: a list with no title in any state draws no row of filters, and says its count; a
    /// list with a waiting title and no other state draws "All" and "Waiting" alone.
    #[tokio::test]
    async fn a_filter_is_drawn_only_for_a_state_the_list_has_a_title_in() {
        let f = fixture().await;
        two_plain(&f).await;
        let body = f.page_at("/ui/watchlist").await;
        assert_eq!(filters_of(&body), None, "{body}");
        assert!(body.contains("2 titles"), "{body}");

        delta_waiting(&f).await;
        let body = f.page_at("/ui/watchlist").await;
        assert_eq!(
            filters_of(&body),
            Some(concat!(
                r#"<nav class="filters" aria-label="Filter">"#,
                r#"<a class="pill on" href="/ui/watchlist" aria-current="true">All 3</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=waiting">Waiting 1</a>"#,
                "</nav>",
            )),
            "{body}"
        );
        assert_wording(&body);
    }

    /// Rules 19 and 20: under a filter the page draws only the cards it holds, as one list with no
    /// group heading, in the order they have on the whole page, the groups in their order, and
    /// leaves out "Left your list in the last 7 days". The filter is marked as the one chosen, and
    /// each card's buttons come back to it. With no heading above them, the cards keep the
    /// progress line a heading would have said: Able, kept and watched, the library holds no copy
    /// of, and its card says "Watched" and why it stays.
    #[tokio::test]
    async fn under_a_filter_the_page_draws_its_cards_alone_in_the_pages_order() {
        let f = fixture().await;
        let s = &f.store;
        one_in_each_state(&f).await;
        named(s, MediaType::Movie, 7, "Able", None).await;
        list(s, &f.sam, MediaType::Movie, 7, true).await;
        played(s, &f.sam, MediaType::Movie, 7, &[(0, 0)], 1_000).await;
        // Golf left Sam's list yesterday, so the whole page lists it under the titles that left.
        sams_films(&f, &[(8, "Golf")]).await;
        f.post("/ui/list/remove", "media_type=m&tmdb_id=8").await;
        let whole = f.page_at("/ui/watchlist").await;
        assert_eq!(
            groups(&whole),
            want(&[
                (
                    "Not started",
                    &["Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot"]
                ),
                ("Watched", &["Able"]),
            ])
        );
        assert!(whole.contains("Left your list in the last 7 days"));

        let body = f.page_at("/ui/watchlist?show=waiting").await;
        // In the page's order, where Delta's group comes before Able's, and not by name.
        assert_eq!(names_of(&body), ["Delta", "Able"], "{body}");
        assert!(!body.contains("<h2>"), "{body}");
        assert!(!body.contains(r#"<section class="group">"#), "{body}");
        assert!(!body.contains("Left your list"), "{body}");
        assert!(!body.contains("Golf"), "{body}");
        assert_eq!(
            body.matches(r#"class="titles grid" data-back="/ui/watchlist?show=waiting""#)
                .count(),
            1,
            "{body}"
        );
        let row = filters_of(&body).unwrap();
        assert!(
            row.contains(r#"<a class="pill on" href="/ui/watchlist?show=waiting" aria-current="true">Waiting 2</a>"#),
            "{row}"
        );
        assert!(
            row.contains(r#"<a class="pill" href="/ui/watchlist">All 7</a>"#),
            "{row}"
        );
        let able = card_of(&body, "Able");
        assert!(
            able.contains(r#"<p class="progress">Watched</p>"#),
            "{able}"
        );
        assert!(able.contains(KEPT), "{able}");
        assert_wording(&body);
    }

    /// Rule 18: a show with one episode not found yet and another waiting is counted under both
    /// filters and drawn under each.
    #[tokio::test]
    async fn a_show_with_episodes_in_two_states_is_under_both_filters() {
        use crate::store::{episode_plan, OwnedStatus};
        use crate::torrents::TitleCopy;
        use crate::ui::model::test_support::{hash, info, record};
        let f = fixture().await;
        let s = &f.store;
        delta_waiting(&f).await;
        // Hotel: the library holds its first season, and the monitor planned two episodes of the
        // second, of which a search missed the first.
        named(s, MediaType::Show, 9, "Hotel", None).await;
        let season_one: Vec<(u32, u32)> = (1..=6).map(|e| (1, e)).collect();
        let copy = TitleCopy {
            provides: season_one,
            ..record(MediaType::Show, 9, OwnedStatus::Verified)
        };
        s.put_owned(hash(9), copy).await.unwrap();
        s.put_infos(vec![(format!("id-{}", hash(9)), info(&hash(9), "pack"))])
            .await
            .unwrap();
        list(s, &f.sam, MediaType::Show, 9, false).await;
        s.put_episode_plan(9, episode_plan(&[(2, 1), (2, 2)], 50))
            .await
            .unwrap();
        s.record_fetch_miss(episode_slot(9, 2, 1), 40)
            .await
            .unwrap();

        let body = f.page_at("/ui/watchlist").await;
        assert_eq!(
            filters_of(&body),
            Some(concat!(
                r#"<nav class="filters" aria-label="Filter">"#,
                r#"<a class="pill on" href="/ui/watchlist" aria-current="true">All 2</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=waiting">Waiting 2</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=not-found">Not found yet 1</a>"#,
                "</nav>",
            )),
            "{body}"
        );
        let waiting = f.page_at("/ui/watchlist?show=waiting").await;
        assert_eq!(names_of(&waiting), ["Delta", "Hotel"], "{waiting}");
        let not_found = f.page_at("/ui/watchlist?show=not-found").await;
        assert_eq!(names_of(&not_found), ["Hotel"], "{not_found}");
        assert!(
            card_of(&not_found, "Hotel")
                .contains("S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking."),
            "{not_found}"
        );
        assert_wording(&not_found);
    }

    /// Rules 17 and 21: a filter named in the address that holds no title is still drawn, with
    /// its count of 0, and the page says so in a sentence of its own and links to the whole list.
    #[tokio::test]
    async fn a_chosen_filter_with_no_title_says_so_and_links_to_the_whole_list() {
        let f = fixture().await;
        two_plain(&f).await;
        delta_waiting(&f).await;
        let body = f.page_at("/ui/watchlist?show=fetching").await;
        assert_eq!(
            filters_of(&body),
            Some(concat!(
                r#"<nav class="filters" aria-label="Filter">"#,
                r#"<a class="pill" href="/ui/watchlist">All 3</a>"#,
                r#"<a class="pill on" href="/ui/watchlist?show=fetching" aria-current="true">Fetching 0</a>"#,
                r#"<a class="pill" href="/ui/watchlist?show=waiting">Waiting 1</a>"#,
                "</nav>",
            )),
            "{body}"
        );
        assert!(
            body.contains(r#"<p class="dim">Nothing on your list is being fetched. <a href="/ui/watchlist">Show the whole list.</a></p>"#),
            "{body}"
        );
        assert!(!body.contains("titles grid"), "{body}");
        // With no list on the page, "Grid" and "Rows" would switch nothing, so they are not drawn
        // (the browser suite's walk of every control, finding 12).
        assert!(!body.contains(r#"class="view-switch""#), "{body}");
        assert_wording(&body);

        // Each filter's own sentence, on a list of plain films.
        let plain = fixture().await;
        two_plain(&plain).await;
        for (value, sentence) in [
            ("fetching", "Nothing on your list is being fetched."),
            ("waiting", "Nothing on your list is waiting to be fetched."),
            (
                "not-found",
                "DMM has found everything on your list that it searched for.",
            ),
            (
                "cannot-fetch",
                "Nothing on your list has incomplete details.",
            ),
        ] {
            let body = plain.page_at(&format!("/ui/watchlist?show={value}")).await;
            assert!(
                body.contains(&format!(
                    r#"<p class="dim">{sentence} <a href="/ui/watchlist">Show the whole list.</a></p>"#
                )),
                "{value}: {body}"
            );
            assert_eq!(names_of(&body), Vec::<String>::new(), "{value}: {body}");
            assert_wording(&body);
        }
    }

    /// A `show` value the page does not know draws the whole list, with "All" chosen.
    #[tokio::test]
    async fn a_filter_the_page_does_not_know_draws_the_whole_list() {
        let f = fixture().await;
        one_in_each_state(&f).await;
        let whole = f.page_at("/ui/watchlist").await;
        for path in ["/ui/watchlist?show=nonsense", "/ui/watchlist?show=all"] {
            let body = f.page_at(path).await;
            assert_eq!(groups(&body), groups(&whole), "{path}");
            assert_eq!(filters_of(&body), filters_of(&whole), "{path}");
        }
    }

    /// Rule 19 and the review's focus: a removal made under a filter comes back to that filter,
    /// with its notice under the heading, above the row, since the card is gone; the filter it
    /// left empty is still drawn, says so, and links to the whole list.
    #[tokio::test]
    async fn a_removal_made_under_a_filter_comes_back_to_it_with_its_notice() {
        let f = fixture().await;
        two_plain(&f).await;
        delta_waiting(&f).await;
        let body = f.page_at("/ui/watchlist?show=waiting").await;
        let back = "/ui/watchlist?show=waiting#card-m-4";
        let delta = card_of(&body, "Delta");
        assert!(
            delta.contains(&format!(
                r#"<input type="hidden" name="back" value="{back}">"#
            )),
            "{delta}"
        );

        let form = format!(
            "media_type=m&tmdb_id=4&back={}",
            form_urlencoded::byte_serialize(back.as_bytes()).collect::<String>()
        );
        let resp = f.post("/ui/list/remove", &form).await;
        let to = location(&resp).to_string();
        assert_eq!(
            to,
            "/ui/watchlist?show=waiting&did=removed&title=m.4#card-m-4"
        );
        let body = f.page_at(&to).await;
        assert_eq!(notices(&body), [(true, "Delta is off your list.".into())]);
        let notice = body.find("Delta is off your list.").unwrap();
        assert!(body.find("<h1>My watchlist</h1>").unwrap() < notice);
        assert!(
            notice < body.find(r#"<nav class="filters""#).unwrap(),
            "{body}"
        );
        assert!(
            filters_of(&body).unwrap().contains(
                r#"<a class="pill on" href="/ui/watchlist?show=waiting" aria-current="true">Waiting 0</a>"#
            ),
            "{body}"
        );
        // Delta has just left the list, so the empty filter counts it in the same paragraph.
        assert!(
            body.contains(r#"<p class="dim">Nothing on your list is waiting to be fetched. 1 title left your list in the last 7 days. <a href="/ui/watchlist">Show the whole list.</a></p>"#),
            "{body}"
        );
        assert_eq!(body.matches("Show the whole list.").count(), 1, "{body}");
        assert_wording(&body);
    }

    /// Rule 22: when Sam's progress cannot be read, the page draws one list, and a filter narrows
    /// it, under the same sentence.
    #[tokio::test]
    async fn a_filter_narrows_the_one_list_when_the_progress_cannot_be_read() {
        let f = fixture().await;
        one_in_each_state(&f).await;
        f.store
            .put_raw_watch_row(&f.sam.id, MediaType::Movie, 3, b"from a later build");
        let body = f.page_at("/ui/watchlist?show=waiting").await;
        assert!(
            body.contains(r#"<p class="problem">Your progress could not be read just now.</p>"#),
            "{body}"
        );
        assert_eq!(names_of(&body), ["Delta"], "{body}");
        assert!(!body.contains("<h2>"), "{body}");
        assert!(
            filters_of(&body).unwrap().contains(
                r#"<a class="pill on" href="/ui/watchlist?show=waiting" aria-current="true">Waiting 1</a>"#
            ),
            "{body}"
        );
        assert_wording(&body);
    }

    /// Sam's film `id`, named `name`, on his list and then removed `days` ago.
    async fn sam_removed(f: &Fixture, id: u64, name: &str, days: u64) {
        sams_films(f, &[(id, name)]).await;
        let change = ListChange::Remove {
            user_id: f.sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: id,
            reason: LeftReason::Removed,
        };
        let at = crate::now_unix_secs() - days * 86_400;
        f.store.apply_list_changes(vec![change], at).await.unwrap();
    }

    /// The line a filtered page ends with when `n` titles left Sam's list in the last seven days.
    fn left_since(n: &str) -> String {
        format!(
            r#"<p class="dim">{n} left your list in the last 7 days. <a href="/ui/watchlist">Show the whole list.</a></p>"#
        )
    }

    /// Rule 20 and the controller's ruling on M3 of task 8's review: under a filter, which leaves
    /// out "Left your list in the last 7 days", the page ends with a line that counts the titles
    /// that section holds on the whole list and links to it, so a title removed under a filter
    /// can still be put back. A title that left eight days ago, or that is back on the list, is not
    /// in the section, so it is not counted.
    #[tokio::test]
    async fn under_a_filter_the_titles_that_left_are_counted_and_linked() {
        let f = fixture().await;
        one_in_each_state(&f).await;
        sam_removed(&f, 7, "Golf", 1).await;
        sam_removed(&f, 8, "Hotel", 8).await;
        sam_removed(&f, 9, "India", 2).await;
        list(&f.store, &f.sam, MediaType::Movie, 9, false).await;
        let body = f.page_at("/ui/watchlist?show=waiting").await;
        assert!(body.contains(&left_since("1 title")), "{body}");
        // At the end of the page, after the cards.
        assert!(
            body.find(&left_since("1 title")).unwrap() > body.rfind("</article>").unwrap(),
            "{body}"
        );
        assert!(!body.contains("<h2>"), "{body}");
        assert_wording(&body);

        sam_removed(&f, 10, "Juliett", 3).await;
        let body = f.page_at("/ui/watchlist?show=waiting").await;
        assert!(body.contains(&left_since("2 titles")), "{body}");
        assert_eq!(body.matches("left your list").count(), 1, "{body}");

        // Charlie, the one film being fetched, leaves too: "Fetching", chosen, holds no title, says
        // so, then counts what left, in one paragraph with one link to the whole list.
        let charlie = ListChange::Remove {
            user_id: f.sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: 3,
            reason: LeftReason::Removed,
        };
        f.store
            .apply_list_changes(vec![charlie], crate::now_unix_secs())
            .await
            .unwrap();
        let body = f.page_at("/ui/watchlist?show=fetching").await;
        assert!(
            body.contains(concat!(
                r#"<p class="dim">Nothing on your list is being fetched. "#,
                r#"3 titles left your list in the last 7 days. "#,
                r#"<a href="/ui/watchlist">Show the whole list.</a></p>"#
            )),
            "{body}"
        );
        assert_eq!(body.matches("Show the whole list.").count(), 1, "{body}");
        assert_eq!(body.matches("left your list").count(), 1, "{body}");
        assert_wording(&body);
    }

    /// Under a filter with nothing that left in the last seven days, and on the whole list, which
    /// shows the section itself, the page draws no such line.
    #[tokio::test]
    async fn the_line_of_what_left_is_drawn_only_under_a_filter_and_only_when_a_title_left() {
        let f = fixture().await;
        one_in_each_state(&f).await;
        sam_removed(&f, 8, "Hotel", 8).await;
        let body = f.page_at("/ui/watchlist?show=waiting").await;
        assert!(!body.contains("left your list"), "{body}");
        let body = f.page_at("/ui/watchlist?show=fetching").await;
        assert!(!body.contains("left your list"), "{body}");

        sam_removed(&f, 7, "Golf", 1).await;
        let whole = f.page_at("/ui/watchlist").await;
        assert!(
            whole.contains("<h2>Left your list in the last 7 days</h2>"),
            "{whole}"
        );
        assert!(!whole.contains("title left your list"), "{whole}");
        assert!(!whole.contains("titles left your list"), "{whole}");
    }

    /// The page that refuses a list change leads back to the page the form came from, as one that
    /// cannot be read does, through the same check of `back`: a refusal under a filter keeps it.
    #[tokio::test]
    async fn a_refused_list_change_leads_back_to_the_page_it_came_from() {
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        named(&f.store, MediaType::Movie, 1, "Alpha", None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let sam = &f.sam.id;
        for (back, href, words) in [
            (
                "%2Fui%2Fwatchlist%3Fshow%3Dwaiting",
                "/ui/watchlist?show=waiting",
                "Back to the page you came from.",
            ),
            (
                "https%3A%2F%2Fevil.example",
                "/ui/watchlist",
                "Go to your watchlist.",
            ),
            ("", "/ui/watchlist", "Go to your watchlist."),
        ] {
            let form = format!("media_type=m&tmdb_id=1&user_id={sam}&back={back}");
            let resp = f.post_as(&jo_token, "/ui/list/remove", &form).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{back}");
            let body = body_text(resp).await;
            assert!(
                body.contains(&format!(
                    r#"<p>Only an admin can change another user's list. <a href="{href}">{words}</a></p>"#
                )),
                "{back}: {body}"
            );
            assert!(!body.contains("evil"), "{back}: {body}");
        }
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
        assert_eq!(location(&resp), "/ui/watchlist?did=back&title=s.4");
        let (_, body) = f.page().await;
        assert!(left_line(&body, "Delta").is_none(), "{body}");
        assert!(card_of(&body, "Delta").contains(">Remove</button>"));
    }

    /// Rule 57: a title Sam took off their list that a set keeps says so, and that it leaves with
    /// the set, in place of a day it would not leave on, and offers no "Put back". A set whose one
    /// kept title is another's names it; a set with several kept titles gives its size.
    #[tokio::test]
    async fn a_title_a_set_keeps_says_so_once_it_has_left_the_list() {
        use crate::torrents::fixtures::{added_directly, fetched, film, film_file};
        use crate::ui::model::test_support::{hash, hold_torrent};
        let f = fixture().await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let now = crate::now_unix_secs();
        let films = [
            (1, "Skyfall", "2012"),
            (2, "Quantum of Solace", "2008"),
            (3, "Spectre", "2015"),
            (4, "Casino Royale", "2006"),
            (5, "Dr. No", "1962"),
        ];
        for (id, name, _) in films {
            named(&f.store, MediaType::Movie, id, name, None).await;
        }
        let held = |ids: &[u64]| {
            let titles: Vec<_> = films
                .iter()
                .filter(|(id, _, _)| ids.contains(id))
                .map(|(id, name, year)| film(*id, name, year))
                .collect();
            let files = ids
                .iter()
                .map(|id| film_file(&format!("{id}.mkv"), 8_000_000_000, *id))
                .collect();
            (titles, files)
        };
        // DMM fetched a set for Skyfall, which Jo lists, and Quantum of Solace came with it.
        let (titles, files) = held(&[1, 2]);
        hold_torrent(
            &f.store,
            &hash(81),
            fetched(&titles[0], titles.clone(), files),
        )
        .await;
        // A set added directly holds Spectre and Casino Royale, which Jo lists, and Dr. No.
        let (titles, files) = held(&[3, 4, 5]);
        hold_torrent(&f.store, &hash(82), added_directly(titles, files)).await;
        for id in [1, 3, 4] {
            list(&f.store, &jo, MediaType::Movie, id, false).await;
        }
        for id in [2, 5] {
            list(&f.store, &f.sam, MediaType::Movie, id, false).await;
        }
        let removed = |id: u64| ListChange::Remove {
            user_id: f.sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: id,
            reason: LeftReason::Removed,
        };
        f.store
            .apply_list_changes(vec![removed(2), removed(5)], now - 86_400)
            .await
            .unwrap();

        let (status, body) = f.page().await;
        assert_eq!(status, StatusCode::OK);
        let quantum = left_line(&body, "Quantum of Solace").expect("its line");
        assert!(
            quantum.contains(
                "It is on no list, but stays: it is part of a set with Skyfall, and leaves when \
                 the set does."
            ),
            "{quantum}"
        );
        assert!(!quantum.contains("Put back"), "{quantum}");
        let dr_no = left_line(&body, "Dr. No").expect("its line");
        assert!(
            dr_no.contains(
                "It is on no list, but stays: it is part of a set of 3 films, and leaves when \
                 the set does."
            ),
            "{dr_no}"
        );
        assert!(!dr_no.contains("Put back"), "{dr_no}");
        assert!(!body.contains("It is on no list and leaves on"), "{body}");
        assert_wording(&body);
    }

    /// Rules 24 and 57: two films of a set added directly that Sam takes off the list together
    /// leave on their day, since nothing then keeps the set, so each line gives that day and
    /// offers "Put back".
    #[tokio::test]
    async fn films_of_one_set_taken_off_together_are_leaving_and_can_be_put_back() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        use crate::ui::model::test_support::{hash, hold_torrent};
        let f = fixture().await;
        let now = crate::now_unix_secs();
        let day = 86_400;
        for (id, name) in [(1, "Skyfall"), (2, "Quantum of Solace")] {
            named(&f.store, MediaType::Movie, id, name, None).await;
            list(&f.store, &f.sam, MediaType::Movie, id, false).await;
        }
        let set = added_directly(
            vec![
                film(1, "Skyfall", "2012"),
                film(2, "Quantum of Solace", "2008"),
            ],
            vec![
                film_file("Skyfall.mkv", 8_000_000_000, 1),
                film_file("Quantum.of.Solace.mkv", 8_000_000_000, 2),
            ],
        );
        hold_torrent(&f.store, &hash(84), set).await;
        let removed = |id: u64| ListChange::Remove {
            user_id: f.sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: id,
            reason: LeftReason::Removed,
        };
        f.store
            .apply_list_changes(vec![removed(1), removed(2)], now - day)
            .await
            .unwrap();

        let (_, body) = f.page().await;
        let leaves = short_date(now - day + f.app.config.get().watchlist.removal_delay_secs);
        for (name, id) in [("Skyfall", 1), ("Quantum of Solace", 2)] {
            let line = left_line(&body, name).expect("its line");
            assert!(
                line.contains(&format!("It is on no list and leaves on {leaves}.")),
                "{line}"
            );
            assert!(puts_back(line, "m", id), "{line}");
        }
        assert_wording(&body);
    }

    /// Ruling 23 of the plan: a film Sam took off the list whose copy is in a set DMM could not
    /// split stays, so its line says why and offers no "Put back".
    #[tokio::test]
    async fn a_film_in_a_set_dmm_could_not_split_that_left_the_list_says_it_stays() {
        use crate::acquire::FEATURE_MIN_BYTES;
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, film, film_file};
        use crate::ui::model::test_support::{hash, hold_torrent};
        let f = fixture().await;
        named(&f.store, MediaType::Movie, 1, "Toy Story 3", None).await;
        list(&f.store, &f.sam, MediaType::Movie, 1, false).await;
        let set = added_directly(
            vec![film(1, "Toy Story 3", "2010")],
            vec![
                beside("Toy.Story.2.mkv", FEATURE_MIN_BYTES, MediaKind::Movie, 1),
                film_file("Toy.Story.3.mkv", 9_000_000_000, 1),
            ],
        );
        hold_torrent(&f.store, &hash(85), set).await;
        let removed = ListChange::Remove {
            user_id: f.sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: 1,
            reason: LeftReason::Removed,
        };
        f.store
            .apply_list_changes(vec![removed], crate::now_unix_secs() - 86_400)
            .await
            .unwrap();

        let (_, body) = f.page().await;
        let line = left_line(&body, "Toy Story 3").expect("its line");
        assert!(
            line.contains(
                "It is on no list, but stays: its copy is in a set whose other films DMM could \
                 not tell apart, and DMM never removes such a set."
            ),
            "{line}"
        );
        assert!(!puts_back(line, "m", 1), "{line}");
        assert_wording(&body);
    }

    // Notes ruling 10a, and finding P-M3 of round 1: a kept card under "Watched" says why it
    // stays, once. Round 1 of task 9, W-M4: Alpha's own line says "Kept forever", so it has no
    // note; Bravo and Charlie, whose copies the library does not hold, wait to be fetched and say
    // why they stay.
    #[tokio::test]
    async fn a_kept_title_under_watched_says_it_stays_and_stop_keeping_lets_it_leave_as_finished() {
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
        // A kept movie played before its entry counts from is under "Watched" too, since its
        // progress counts every play, so it says the same.
        named(&f.store, MediaType::Movie, 3, "Charlie", None).await;
        let mut rewatch = new_entry(&f.sam.id, MediaType::Movie, 3, EntryOrigin::Ui, 2_000, true);
        rewatch.keep_forever = true;
        f.store
            .apply_list_changes(vec![ListChange::Add(rewatch)], 2_000)
            .await
            .unwrap();
        played(&f.store, &f.sam, MediaType::Movie, 3, &[(0, 0)], 1_000).await;

        let (_, body) = f.page().await;
        const SAYS: &str = "It stays because it is kept forever.";
        assert_eq!(
            groups(&body),
            want(&[("Watched", &["Alpha", "Bravo", "Charlie"])])
        );
        let alpha = card_of(&body, "Alpha");
        assert!(
            alpha.contains(r#"<p class="reason">Kept forever</p>"#),
            "{alpha}"
        );
        assert!(!alpha.contains(SAYS), "{alpha}");
        for name in ["Bravo", "Charlie"] {
            let card = card_of(&body, name);
            assert!(
                card.contains(r#"<p class="reason">Waiting to be fetched</p>"#),
                "{name}: {card}"
            );
            assert!(card.contains(SAYS), "{name}: {card}");
        }
        assert!(!body.contains("Finished."), "{body}");
        assert_wording(&body);

        let resp = f
            .post("/ui/list/keep", "media_type=m&tmdb_id=1&keep=0")
            .await;
        assert_eq!(location(&resp), "/ui/watchlist?did=unkept&title=m.1");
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

    /// The kept note follows the card's group, not the plays the list rules count: a kept show
    /// that has ended with every aired episode watched is under "Watched" and says it is kept,
    /// though its record lists more episodes than aired; a kept show partway through, and a kept
    /// film nothing of which is watched, do not (finding P-M3 of round 1). A kept card under
    /// "Watched" whose own line says "Kept forever" says it once, with no note; one whose line
    /// says something else, such as that it waits to be fetched, keeps the note (round 1 of task
    /// 9, W-M4).
    #[tokio::test]
    async fn the_kept_note_is_on_a_kept_card_under_watched_whose_line_does_not_say_it() {
        let f = fixture().await;
        let s = &f.store;
        let sam = &f.sam;
        s.put_title(
            MediaType::Show,
            2,
            show_record("Bravo", Some(ShowStatus::Ended), Some(10), Some(8)),
        )
        .await
        .unwrap();
        let eight: Vec<(u32, u32)> = (1..=8).map(|e| (1, e)).collect();
        played(s, sam, MediaType::Show, 2, &eight, 1_000).await;
        s.put_title(
            MediaType::Show,
            3,
            show_record("Charlie", Some(ShowStatus::Ended), Some(2), Some(2)),
        )
        .await
        .unwrap();
        played(s, sam, MediaType::Show, 3, &[(1, 1)], 1_000).await;
        named(s, MediaType::Movie, 4, "Delta", None).await;
        for (media_type, id) in [
            (MediaType::Show, 2),
            (MediaType::Show, 3),
            (MediaType::Movie, 4),
        ] {
            hold(s, media_type.clone(), id).await;
            list(s, sam, media_type, id, true).await;
        }
        // Echo: a kept film watched to the end that the library holds no copy of.
        named(s, MediaType::Movie, 5, "Echo", None).await;
        list(s, sam, MediaType::Movie, 5, true).await;
        played(s, sam, MediaType::Movie, 5, &[(0, 0)], 1_000).await;
        let (_, body) = f.page().await;
        assert_eq!(
            groups(&body),
            want(&[
                ("Continue watching", &["Charlie"]),
                ("Not started", &["Delta"]),
                ("Watched", &["Bravo", "Echo"]),
            ])
        );
        let bravo = card_of(&body, "Bravo");
        assert!(
            bravo.contains(r#"<p class="reason">Kept forever</p>"#),
            "{bravo}"
        );
        assert!(!bravo.contains(KEPT), "{bravo}");
        let echo = card_of(&body, "Echo");
        assert!(
            echo.contains(r#"<p class="reason">Waiting to be fetched</p>"#),
            "{echo}"
        );
        assert!(echo.contains(KEPT), "{echo}");
        assert!(!card_of(&body, "Charlie").contains(KEPT), "{body}");
        assert!(!card_of(&body, "Delta").contains(KEPT), "{body}");
        assert_eq!(body.matches(r#"class="note""#).count(), 1, "{body}");
        assert_wording(&body);
    }

    /// In "Left your list in the last 7 days" a title's name reads as a name: in the text colour
    /// and the strong weight, where the sentences after it on its line are dimmed. Nothing moves
    /// for it, and a "Put back" button on the line keeps the text colour of every button.
    #[test]
    fn a_left_titles_name_stands_apart_from_the_sentences_after_it() {
        let rules = css_rules(crate::ui::APP_CSS);
        let name = css_rule(&rules, ".left .name");
        assert!(name.body.contains("color: var(--text)"), "{}", name.body);
        assert!(name.body.contains("font-weight: 600"), "{}", name.body);
        let line = css_rule(&rules, ".left li");
        assert!(
            line.body.contains("color: var(--text-dim)"),
            "{}",
            line.body
        );
        assert!(!line.body.contains("font-size") || line.body.contains("var(--size-small)"));
        assert!(css_rule(&rules, "button")
            .body
            .contains("color: var(--text)"));
    }

    #[test]
    fn origin_and_progress_texts() {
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
