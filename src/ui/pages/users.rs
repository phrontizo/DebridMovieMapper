//! The admin's users page: the users and their watchlists, adding and removing users, their
//! passwords, roles and Jellyfin links, the user who receives titles added to the library
//! directly, and, with Jellyfin, the URL of the Jellyfin webhook.
//!
//! Every route needs a session whose user is an admin, checked from the user record read for the
//! request, and answers 403 to anyone else. Every change to a user goes through `users::`. A path's
//! user id is 16 lowercase hex characters, and any other is answered 404 before any lookup. A
//! password is never put back into a form, a redirect or a log line. A POST that succeeds
//! redirects to the page; one a rule refuses shows the page again with the rule's message.

use super::{
    chosen_link, form_error, home_link, jellyfin_field, jellyfin_users, message, not_found,
    password_label, user_error_message, JellyfinUsers, HOME, JELLYFIN_UNREADABLE,
};
use crate::auth::MIN_PASSWORD_CHARS;
use crate::jellyfin_sync::{sync_user, WEBHOOK_SECRET};
use crate::ui::html::{layout, Nav, Notice};
use crate::ui::http::{cookie, page, read_form, redirect, Form, FormError, MAX_FORM_BYTES};
use crate::ui::model::short_date;
use crate::ui::pages::signin::clear_session_cookie;
use crate::ui::{Ctx, SESSION_COOKIE, WEBHOOK_PATH};
use crate::users::{self, NewUser, Role, UserError, UserRecord};
use crate::watchlist::{designated_among, DIRECT_ADD_USER};
use dav_server::body::Body;
use hyper::header::HeaderMap;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::HashMap;
use tracing::{info, warn};

/// The page.
const USERS: &str = "/ui/users";

/// The words of the link back to the page.
const BACK_TO_USERS: &str = "Back to the users.";

/// Whether a path belongs to this page: `/ui/users` or anything under `/ui/users/`.
pub(crate) fn is_users_path(path: &str) -> bool {
    path == USERS || path.starts_with("/ui/users/")
}

/// Whether `id` has the form of a user id: 16 lowercase hex characters.
pub(crate) fn is_user_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a change of the page did, which its redirect carries in `did`, with the id of the user it
/// was made to in `user`, so that the page it leads back to says so (finding 32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Done {
    Added,
    Removed,
    Role,
    RoleKept,
    Password,
    PasswordCleared,
    Direct,
    DirectKept,
    Unlinked,
    LinkKept,
}

impl Done {
    const EVERY: [Done; 10] = [
        Done::Added,
        Done::Removed,
        Done::Role,
        Done::RoleKept,
        Done::Password,
        Done::PasswordCleared,
        Done::Direct,
        Done::DirectKept,
        Done::Unlinked,
        Done::LinkKept,
    ];

    /// The value of `did` that names it, none of which a list page knows (`watchlist::list_notice`).
    fn code(self) -> &'static str {
        match self {
            Done::Added => "user-added",
            Done::Removed => "user-removed",
            Done::Role => "role",
            Done::RoleKept => "role-same",
            Done::Password => "password",
            Done::PasswordCleared => "password-cleared",
            Done::Direct => "direct",
            Done::DirectKept => "direct-same",
            Done::Unlinked => "unlinked",
            Done::LinkKept => "link-same",
        }
    }

    fn from_code(code: &str) -> Option<Done> {
        Done::EVERY.into_iter().find(|done| done.code() == code)
    }

    /// The page with its notice of this change to the user `id`.
    fn to(self, id: &str) -> String {
        format!("{USERS}?did={}&user={id}", self.code())
    }

    /// What the page says of this change to the user `id`, when the store agrees with it as the
    /// page is drawn, so that an address made by hand cannot report a change that is not so: a
    /// removal needs no user with the id; a password set needs the user to have one, and one
    /// cleared to have none; a link taken away needs no link; "Give them to" needs the user to be
    /// the one who receives titles added at the debrid service; and every other notice needs the
    /// user, whose name it gives. In the good colour when what was asked was done, plain when
    /// nothing changed. `None` when the store disagrees, or a read it needs fails.
    async fn notice(self, ctx: &Ctx, id: &str) -> Option<Notice> {
        let store = &ctx.app.store;
        let user = store.try_get_user(id.to_string()).await.ok()?;
        if self == Done::Removed {
            return user
                .is_none()
                .then(|| Notice::worked("The user is removed, with their watchlist."));
        }
        let user = user?;
        let agrees = match self {
            Done::Password => user.password_hash.is_some(),
            Done::PasswordCleared => user.password_hash.is_none(),
            Done::Unlinked => user.jellyfin_user_id.is_none(),
            Done::Direct | Done::DirectKept => {
                let users = store.try_all_users().await.ok()?;
                let setting = store.try_ui_setting(DIRECT_ADD_USER).await.ok()?;
                designated_among(&users, setting.as_deref()).is_some_and(|d| d.id == user.id)
            }
            _ => true,
        };
        if !agrees {
            return None;
        }
        let n = &user.name;
        Some(match self {
            Done::Added => Notice::worked(format!("{n} is added.")),
            Done::Role if user.role == Role::Admin => {
                Notice::worked(format!("{n} is now an admin."))
            }
            Done::Role => Notice::worked(format!("{n} is now a user.")),
            Done::RoleKept => Notice::plain(format!("{n}'s role was not changed.")),
            Done::Password => Notice::worked(format!("{n}'s password is set.")),
            Done::PasswordCleared => Notice::worked(format!(
                "{n}'s password is cleared, so they sign in with their Jellyfin password."
            )),
            Done::Direct => Notice::worked(format!(
                "Titles added at the debrid service now go on {n}'s list."
            )),
            Done::DirectKept => Notice::plain(format!(
                "Nothing was changed: titles added at the debrid service still go on {n}'s list."
            )),
            Done::Unlinked => {
                Notice::worked(format!("{n} is no longer linked to a Jellyfin account."))
            }
            Done::LinkKept => Notice::plain(format!("{n}'s Jellyfin account was not changed.")),
            Done::Removed => return None,
        })
    }
}

/// What a form under `/ui/users/{id}/` does to that user.
#[derive(Clone, Copy)]
enum Action {
    Remove,
    Password,
    Role,
    Link,
}

enum Route<'a> {
    List,
    Add,
    DirectAdd,
    User(&'a str, Action),
}

/// The route a path names, or `None` for a path this page does not have.
fn route(path: &str) -> Option<Route<'_>> {
    match path {
        USERS => return Some(Route::List),
        "/ui/users/add" => return Some(Route::Add),
        "/ui/users/direct-add" => return Some(Route::DirectAdd),
        _ => {}
    }
    let (id, action) = path.strip_prefix("/ui/users/")?.split_once('/')?;
    if !is_user_id(id) {
        return None;
    }
    let action = match action {
        "remove" => Action::Remove,
        "password" => Action::Password,
        "role" => Action::Role,
        "link" => Action::Link,
        _ => return None,
    };
    Some(Route::User(id, action))
}

/// Answer a request for this page.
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
            html! { "Only an admin can manage users. " (home_link()) },
        );
    }
    let path = req.uri().path().to_string();
    let Some(route) = route(&path) else {
        return not_found(Some(&ctx.user));
    };
    match (req.method().clone(), route) {
        (Method::GET, Route::List) => {
            let notice = notice(&ctx, req.uri().query()).await;
            list_page(&ctx, StatusCode::OK, notice, None).await
        }
        (Method::GET, Route::User(id, Action::Remove)) => remove_page(&ctx, id).await,
        (Method::POST, route) => {
            let headers = req.headers().clone();
            let form = match read_form(req.into_body(), MAX_FORM_BYTES).await {
                Ok(form) => form,
                Err(e) => return form_error(e, Some(&ctx.user), USERS, BACK_TO_USERS),
            };
            match route {
                Route::List => not_found(Some(&ctx.user)),
                Route::Add => post_add(&ctx, &form).await,
                Route::DirectAdd => post_direct_add(&ctx, &form).await,
                Route::User(id, Action::Remove) => post_remove(&ctx, id, &headers).await,
                Route::User(id, Action::Password) => {
                    post_password(&ctx, id, &form, cookie(&headers, SESSION_COOKIE)).await
                }
                Route::User(id, Action::Role) => post_role(&ctx, id, &form).await,
                Route::User(id, Action::Link) => {
                    post_link(&ctx, id, &form, cookie(&headers, SESSION_COOKIE)).await
                }
            }
        }
        _ => not_found(Some(&ctx.user)),
    }
}

// ── the forms ────────────────────────────────────────────────────────────────

/// The page again with why a change was refused: 400 for a rule, 503 when Jellyfin could not be
/// read, 500 when the store failed or the user's record could not be read. `name` is the name
/// typed into the add form.
async fn refused(ctx: &Ctx, e: &UserError, name: &str) -> Response<Body> {
    let status = match e {
        UserError::Store(_) | UserError::Unreadable => StatusCode::INTERNAL_SERVER_ERROR,
        UserError::JellyfinUnreadable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    list_page(ctx, status, None, Some((user_error_message(e), name))).await
}

/// `POST /ui/users/add`: a user with a name, a role, and a password, a Jellyfin account or both.
/// A linked user's watch state is read once at once; when that read fails the user stays, and the
/// page says it is read at the next sync. It holds `AppState::jellyfin_gate` for reading from the
/// read of Jellyfin's users to the reading stored, so no move to another server comes between.
async fn post_add(ctx: &Ctx, form: &Form) -> Response<Body> {
    let name = form.get("name").unwrap_or_default();
    let role = match form.get("role") {
        Some("admin") => Role::Admin,
        _ => Role::User,
    };
    let _run = ctx.app.jellyfin_gate.run().await;
    let client = ctx.app.jellyfin_client.get();
    let jellyfin = match chosen_link(client.as_deref(), form).await {
        Ok(link) => link,
        Err(text) => {
            return list_page(ctx, StatusCode::BAD_REQUEST, None, Some((text, name))).await
        }
    };
    let new = NewUser {
        name: name.to_string(),
        role,
        password: form
            .get("password")
            .filter(|p| !p.is_empty())
            .map(str::to_string),
        jellyfin,
    };
    let user = match users::add_user(&ctx.app.store, new, ctx.now).await {
        Ok(user) => user,
        Err(e) => return refused(ctx, &e, name).await,
    };
    if let (Some(client), Some(_)) = (client, &user.jellyfin_user_id) {
        if let Err(e) = sync_user(&ctx.app.store, &client, &user, ctx.now).await {
            warn!(
                "The watch state of new user {} was not read from Jellyfin: {e}",
                user.id
            );
            return redirect(&format!("{USERS}?unread={}", user.id));
        }
    }
    redirect(&Done::Added.to(&user.id))
}

/// `POST /ui/users/{id}/password`: set a password, or clear it with `clear`. Either ends the
/// user's sessions apart from the one that sent the form, since sessions opened with the old
/// password must not survive a reset.
async fn post_password(ctx: &Ctx, id: &str, form: &Form, session: Option<&str>) -> Response<Body> {
    let password = match form.get("clear") {
        Some(_) => None,
        None => Some(form.get("password").unwrap_or_default()),
    };
    if let Err(e) = users::set_password(&ctx.app.store, id, password).await {
        return refused(ctx, &e, "").await;
    }
    let done = match password {
        Some(_) => Done::Password,
        None => Done::PasswordCleared,
    };
    end_other_sessions(ctx, id, session, &done.to(id), "The password was changed").await
}

/// After a change to how user `id` signs in, which raised their credentials version and so ended
/// every session opened before it, tidy up and go to `to`. When the change is the signed-in user's
/// own, `session`, the one that sent the form, is rewritten with the new version, so they stay
/// signed in. Their other sessions' rows are then removed. Either failure is logged at warn
/// (`changed` says what changed) and the page goes on: a session with the old version is already
/// no session.
async fn end_other_sessions(
    ctx: &Ctx,
    id: &str,
    session: Option<&str>,
    to: &str,
    changed: &str,
) -> Response<Body> {
    let store = &ctx.app.store;
    if let (true, Some(token)) = (id == ctx.user.id, session) {
        let kept = match (
            store.get_user(id.to_string()).await,
            store.get_session(token.to_string()).await,
        ) {
            (Some(user), Some(mut own)) => {
                own.credentials_version = user.credentials_version;
                store
                    .put_session(token.to_string(), own)
                    .await
                    .map_err(|e| e.to_string())
            }
            _ => Err("the user or the session could not be read".to_string()),
        };
        if let Err(e) = kept {
            warn!("{changed}, but the session that made the change was not kept: {e}");
        }
    }
    match store
        .remove_sessions_of(id.to_string(), session.map(str::to_string))
        .await
    {
        Ok(ended) if ended > 0 => {
            info!("Ended {ended} session(s) of user {id} after a change to how they sign in");
        }
        Ok(_) => {}
        Err(e) => warn!(
            "{changed}; the rows of user {id}'s other sessions were not removed, though those \
             sessions no longer sign in: {e}"
        ),
    }
    redirect(to)
}

/// `POST /ui/users/{id}/role`: make the user an admin or a user. An admin who demotes themselves
/// goes to their own watchlist, as this page is no longer theirs, and it says so. The role before
/// the change is read through a call that reports its failure; when it fails, the page says
/// nothing of the change.
async fn post_role(ctx: &Ctx, id: &str, form: &Form) -> Response<Body> {
    let role = match form.get("role") {
        Some("admin") => Role::Admin,
        Some("user") => Role::User,
        _ => return form_error(FormError::Malformed, Some(&ctx.user), USERS, BACK_TO_USERS),
    };
    // `set_role` gives back the role it replaced, read under the lock it sets the role under.
    match users::set_role(&ctx.app.store, id, role).await {
        Ok(_) if id == ctx.user.id && role == Role::User => {
            redirect(&format!("{HOME}?did={DEMOTED}"))
        }
        Ok(replaced) if replaced == role => redirect(&Done::RoleKept.to(id)),
        Ok(_) => redirect(&Done::Role.to(id)),
        Err(e) => refused(ctx, &e, "").await,
    }
}

/// The `did` of an admin's own watchlist after they made themselves a user, which the watchlist
/// says only to a user who is not an admin.
pub(crate) const DEMOTED: &str = "demoted";

/// What the watchlist says to its viewer after they made themselves a user.
pub(crate) fn demoted_notice() -> Notice {
    Notice::worked("You are now a user.")
}

/// `POST /ui/users/{id}/link`: link the user to the Jellyfin account the form chose from the list
/// read for this request, taking that account's reading with the link
/// ([`users::link_jellyfin_with_reading`]), or unlink them on an empty choice. No account for a
/// user with none changes nothing. The account the user already has takes no reading and ends no
/// session; when the name the list gives it differs from the stored one, the stored name follows
/// it ([`users::refresh_jellyfin_name`]), and when the list cannot be read nothing changes. Removing
/// a link, or moving it to another account, ends the user's sessions apart from the one that sent
/// the form. After a link the page says how many titles on their list came off as already
/// finished, and how many of those leave the library ([`link_notice`]). It holds
/// `AppState::jellyfin_gate` for reading from the read of Jellyfin's users to the link's write, so
/// the account chosen, the reading and the server the link's state is reckoned against (rule 44)
/// are all of one server.
async fn post_link(ctx: &Ctx, id: &str, form: &Form, session: Option<&str>) -> Response<Body> {
    let _run = ctx.app.jellyfin_gate.run().await;
    let store = &ctx.app.store;
    let current = store
        .get_user(id.to_string())
        .await
        .map(|u| u.jellyfin_user_id);
    let posted = form.get("jellyfin").filter(|j| !j.is_empty());
    let held = ctx.app.jellyfin_client.get();
    let client = held.as_deref();
    let kept = Done::LinkKept.to(id);
    if current.as_ref().is_some_and(|c| c.as_deref() == posted) {
        if posted.is_none() {
            return redirect(&kept);
        }
        return match chosen_link(client, form).await {
            Ok(Some(link)) => match users::refresh_jellyfin_name(store, id, link).await {
                Ok(_) => redirect(&kept),
                Err(e) => refused(ctx, &e, "").await,
            },
            Ok(None) | Err(_) => redirect(&kept),
        };
    }
    let link = match chosen_link(client, form).await {
        Ok(link) => link,
        Err(text) => return list_page(ctx, StatusCode::BAD_REQUEST, None, Some((text, ""))).await,
    };
    let result = match (link, client) {
        (None, _) => users::link_jellyfin(store, id, None, ctx.now)
            .await
            .map(|()| Done::Unlinked.to(id)),
        (Some(link), Some(client)) => {
            users::link_jellyfin_with_reading(store, client, id, link, ctx.now)
                .await
                .map(|reading| {
                    format!(
                        "{USERS}?linked={id}&finished={}&leaving={}",
                        reading.finished, reading.leaving
                    )
                })
        }
        // `chosen_link` gives a link only from a list a client read.
        (Some(_), None) => Err(UserError::JellyfinUnreadable),
    };
    match result {
        Ok(to) if current.flatten().is_some() => {
            end_other_sessions(ctx, id, session, &to, "The Jellyfin link was changed").await
        }
        Ok(to) => redirect(&to),
        Err(e) => refused(ctx, &e, "").await,
    }
}

/// `POST /ui/users/{id}/remove`: remove the user, their entries and their sessions. An admin who
/// removes themselves is signed out.
async fn post_remove(ctx: &Ctx, id: &str, headers: &HeaderMap) -> Response<Body> {
    match users::remove_user(&ctx.app.store, id, ctx.now).await {
        Ok(removed) => {
            info!(
                "Removed user {id}; {} title(s) started leaving, {} not in the library are no longer fetched",
                removed.leaving.len(),
                removed.not_in_library.len()
            );
            if id == ctx.user.id {
                let mut resp = redirect("/ui/signin");
                clear_session_cookie(&mut resp, headers);
                return resp;
            }
            redirect(&Done::Removed.to(id))
        }
        Err(e) => refused(ctx, &e, "").await,
    }
}

/// `POST /ui/users/direct-add`: the user who receives titles added to the library directly. The
/// form's `user` must name an existing user whose record can be read; one whose record cannot is
/// refused with 500, logged at warn by its id alone, and nothing is written. The page says whether
/// that changed who receives them, from who received them before, read through calls that report
/// their failure; when one fails, the page says nothing of the change.
async fn post_direct_add(ctx: &Ctx, form: &Form) -> Response<Body> {
    let store = &ctx.app.store;
    let id = form.get("user").unwrap_or_default();
    if !is_user_id(id) {
        return refused(ctx, &UserError::NotFound, "").await;
    }
    match store.try_get_user(id.to_string()).await {
        Ok(Some(_)) => {}
        Ok(None) => return refused(ctx, &UserError::NotFound, "").await,
        Err(e) => {
            warn!("The record of user {id} could not be read, so titles added at the debrid service were not given to them: {e}");
            return refused(ctx, &UserError::Unreadable, "").await;
        }
    }
    let before = match (
        store.try_all_users().await,
        store.try_ui_setting(DIRECT_ADD_USER).await,
    ) {
        (Ok(users), Ok(setting)) => {
            Some(designated_among(&users, setting.as_deref()).map(|u| u.id.clone()))
        }
        _ => None,
    };
    let to = match before {
        Some(before) if before.as_deref() == Some(id) => Done::DirectKept.to(id),
        Some(_) => Done::Direct.to(id),
        None => USERS.to_string(),
    };
    match store.set_ui_setting(DIRECT_ADD_USER, id.to_string()).await {
        Ok(()) => redirect(&to),
        Err(e) => refused(ctx, &UserError::from(e), "").await,
    }
}

// ── the pages ────────────────────────────────────────────────────────────────

/// "1 title", "3 titles".
fn titles(n: usize) -> String {
    format!("{n} title{}", if n == 1 { "" } else { "s" })
}

/// What the page says after a change, from the query its redirect carried: any change but a link
/// made (`did=<what>&user=<id>`, said by [`Done::notice`]); a link
/// (`linked=<id>&finished=<n>&leaving=<m>`, said by [`link_notice`] with the leaving date the
/// removal delay gives from now), which says that it was done; or a user added whose watch state
/// could not be read (`unread=<id>`), which is plain. Each is drawn only when the store agrees with
/// it as the page is drawn: the last two name a user who exists and has a Jellyfin link, and
/// [`Done::notice`] asks what each of its own needs. So a URL made by hand cannot report a change
/// that is not so. A `user` that is not shaped as a user id, a `did` the page does not know, and
/// anything else, say nothing.
async fn notice(ctx: &Ctx, query: Option<&str>) -> Option<Notice> {
    let query = Form::parse(query?.as_bytes()).ok()?;
    if let Some(code) = query.get("did") {
        let done = Done::from_code(code)?;
        let id = query.get("user").filter(|id| is_user_id(id))?;
        return done.notice(ctx, id).await;
    }
    let linked_user = |field: &str| {
        let id = query
            .get(field)
            .filter(|id| is_user_id(id))
            .map(str::to_string);
        async move {
            let user = ctx.app.store.get_user(id?).await?;
            user.jellyfin_user_id.is_some().then_some(user.name)
        }
    };
    if query.get("linked").is_some() {
        let finished: usize = query.get("finished")?.parse().ok()?;
        let leaving: usize = query.get("leaving")?.parse().ok()?;
        let name = linked_user("linked").await?;
        let on = ctx
            .now
            .saturating_add(ctx.config.watchlist.removal_delay_secs);
        return Some(Notice::worked(link_notice(
            &name,
            finished,
            leaving.min(finished),
            on,
        )));
    }
    let name = linked_user("unread").await?;
    Some(Notice::plain(format!(
        "{name} was added, but Jellyfin could not be read just now. Their watch state is read at \
         the next sync."
    )))
}

/// What the page says after a link of `name`: how many titles on their list came off as already
/// finished (`finished`), and how many of those leave the library on `on` (`leaving`). With none
/// finished it says only that the link is made, and with none leaving it leaves out the date.
fn link_notice(name: &str, finished: usize, leaving: usize, on: u64) -> String {
    let linked = format!("{name} is linked to Jellyfin.");
    let came_off = match finished {
        0 => return linked,
        1 => "1 title on their list was already finished and has come off it.".to_string(),
        n => format!("{n} titles on their list were already finished and have come off it."),
    };
    let date = short_date(on);
    let leaves = match (finished, leaving) {
        (_, 0) => return format!("{linked} {came_off}"),
        (1, _) => format!("It is on no other list and leaves the library on {date}."),
        (_, 1) => format!("1 of them is on no other list and leaves the library on {date}."),
        (_, m) => format!("{m} of them are on no other list and leave the library on {date}."),
    };
    format!("{linked} {came_off} {leaves}")
}

/// The users page. `notice` says what the last change did, and `problem` why it was refused with
/// the name typed into the add form.
async fn list_page(
    ctx: &Ctx,
    status: StatusCode,
    notice: Option<Notice>,
    problem: Option<(&str, &str)>,
) -> Response<Body> {
    let store = &ctx.app.store;
    let mut users = store.all_users().await;
    users.sort_by(|a, b| {
        (a.created_at, a.name.to_lowercase(), &a.id).cmp(&(
            b.created_at,
            b.name.to_lowercase(),
            &b.id,
        ))
    });
    let sizes: Option<HashMap<String, usize>> = match store.list_snapshot().await {
        Ok(lists) => {
            let mut sizes = HashMap::new();
            for e in lists.entries {
                *sizes.entry(e.user_id).or_default() += 1;
            }
            Some(sizes)
        }
        Err(e) => {
            warn!("The users page could not read the watchlists: {e}");
            None
        }
    };
    let jellyfin = jellyfin_users(ctx.app.jellyfin_client.get().as_deref()).await;
    let configured = !matches!(jellyfin, JellyfinUsers::NotConfigured);
    // The webhook section, shown only with Jellyfin, holding the stored secret if there is one.
    let webhook = if configured {
        Some(
            store
                .ui_setting(WEBHOOK_SECRET)
                .await
                .filter(|s| !s.is_empty()),
        )
    } else {
        None
    };
    let setting = store.ui_setting(DIRECT_ADD_USER).await;
    let designated = designated_among(&users, setting.as_deref());
    let (problem, typed) = problem.map_or((None, ""), |(text, name)| (Some(text), name));
    page(
        status,
        layout(
            "Users",
            Some(&ctx.user),
            Nav::Users,
            html! {
                div.users {
                    h1 { "Users" }
                    @if let Some(notice) = &notice {
                        (notice)
                    }
                    @if let Some(problem) = problem {
                        p.problem role="alert" { (problem) }
                    }
                    @if matches!(jellyfin, JellyfinUsers::Unreadable) {
                        p.problem { (JELLYFIN_UNREADABLE) }
                    }
                    // Under 48 rem the table is a block for each user (`stack`), each cell under the
                    // name of its column, so that no form hides past the edge of the screen.
                    div.scroll {
                        table.list.stack {
                            thead {
                                tr {
                                    th { "Name" }
                                    th { "Role" }
                                    th { "Own password" }
                                    @if configured { th { "Jellyfin account" } }
                                    th { "Watchlist" }
                                    th {}
                                }
                            }
                            tbody {
                                @for u in &users {
                                    @let size = sizes.as_ref().map(|s| s.get(&u.id).copied().unwrap_or(0));
                                    (user_row(u, &ctx.user, size, &jellyfin))
                                }
                            }
                        }
                    }
                    h2 { "Add a user" }
                    // Where a Jellyfin account can be chosen, adding a user reads Jellyfin's
                    // accounts and the new user's watch state (finding 6).
                    form.fields method="post" action="/ui/users/add"
                        data-busy=[matches!(jellyfin, JellyfinUsers::Listed(_)).then_some("Adding…")] {
                        label for="name" { "Name" }
                        input #name type="text" name="name" value=(typed) maxlength="40" required;
                        label for="role" { "Role" }
                        select #role name="role" {
                            option value="user" { "User" }
                            option value="admin" { "Admin" }
                        }
                        label for="password" { (password_label(&jellyfin)) }
                        input #password type="password" name="password"
                            minlength=(MIN_PASSWORD_CHARS) autocomplete="new-password";
                        @if !matches!(jellyfin, JellyfinUsers::Unreadable) {
                            (jellyfin_field(&jellyfin, None))
                        }
                        button type="submit" { "Add user" }
                    }
                    h2 { "Titles added at the debrid service" }
                    p {
                        "When someone adds a title at the debrid service and it is on no list, "
                        "DMM puts it on one user's list. "
                        @match designated {
                            Some(u) => { "These titles go on " (u.name) "'s list." }
                            None => { "There is no admin, so these titles go on no list." }
                        }
                    }
                    form.row method="post" action="/ui/users/direct-add" {
                        label for="direct" { "Give them to" }
                        select #direct name="user" {
                            @for u in &users {
                                @if designated.is_some_and(|d| d.id == u.id) {
                                    option value=(u.id) selected { (u.name) }
                                } @else {
                                    option value=(u.id) { (u.name) }
                                }
                            }
                        }
                        button type="submit" { "Save" }
                    }
                    @if let Some(secret) = &webhook {
                        (webhook_section(ctx.origin.as_deref(), secret.as_deref()))
                    }
                }
            },
        ),
    )
}

/// The Jellyfin webhook: the full URL Jellyfin's Webhook plugin sends its events to, built from
/// the scheme and host of this request (`origin`) and the stored `secret`, with the notification
/// types to tick. The page is the admin's and is never stored by the browser
/// (`Cache-Control: no-store`). With no secret, which first-start setup stores and only a failed
/// or empty read leaves out, it says why the webhook has no address and what the admin can do.
fn webhook_section(origin: Option<&str>, secret: Option<&str>) -> Markup {
    html! {
        h2 { "Jellyfin webhook" }
        @match secret {
            Some(secret) => {
                p {
                    "Jellyfin's Webhook plugin can tell DMM at once when someone plays or marks a "
                    "title, instead of waiting for the next read of Jellyfin. In the plugin, add "
                    "a Generic destination with this URL, and tick the notification types "
                    "Playback Stop and User Data Saved."
                }
                p { code.webhook { (origin.unwrap_or_default()) (WEBHOOK_PATH) (secret) } }
                p.hint {
                    "This address must be one Jellyfin can reach DMM by, with a host name DMM "
                    "accepts: an IP address, a single-label name, or a name listed in "
                    "UI_ALLOWED_HOSTS."
                }
            }
            // The store logs a row it cannot read or decode at error, and nothing on these pages
            // writes the secret again.
            None => p {
                "The webhook has no address, because the secret that first-start setup stored "
                "for it could not be read. Reload this page to read it again. If a reload does "
                "not help, the secret is missing or damaged, and no page here can make a new one; "
                "a damaged one leaves an error in the log. Without the webhook, DMM learns what "
                "was watched at each read of Jellyfin."
            }
        }
    }
}

/// One user's row: their name, role, password and link, each with the form that changes it, the
/// size of their watchlist, and the way to remove them. Each cell but the name and the way to
/// remove names its column (`data-label`), which a narrow screen shows above it.
fn user_row(
    u: &UserRecord,
    me: &UserRecord,
    size: Option<usize>,
    jellyfin: &JellyfinUsers,
) -> Markup {
    let base = format!("{USERS}/{}", u.id);
    html! {
        tr {
            td {
                (u.name)
                @if u.id == me.id { " " span.dim { "(you)" } }
            }
            td data-label="Role" {
                form.row method="post" action=(format!("{base}/role")) {
                    select name="role" aria-label=(format!("Role of {}", u.name)) {
                        option value="user" selected[u.role == Role::User] { "User" }
                        option value="admin" selected[u.role == Role::Admin] { "Admin" }
                    }
                    button type="submit" { "Change" }
                }
            }
            td data-label="Own password" {
                @if u.password_hash.is_some() { "Has one" } @else { span.dim { "None" } }
                form.row method="post" action=(format!("{base}/password")) {
                    input type="password" name="password" minlength=(MIN_PASSWORD_CHARS)
                        autocomplete="new-password" required
                        aria-label=(format!("New password for {}", u.name));
                    button type="submit" { "Set password" }
                }
                @if u.password_hash.is_some() && u.jellyfin_user_id.is_some() {
                    form.row method="post" action=(format!("{base}/password")) {
                        input type="hidden" name="clear" value="1";
                        button type="submit" { "Clear password" }
                    }
                }
            }
            @if !matches!(jellyfin, JellyfinUsers::NotConfigured) {
                td data-label="Jellyfin account" {
                    @match (&u.jellyfin_user_id, &u.jellyfin_username) {
                        (Some(_), Some(name)) => (name),
                        (Some(id), None) => (id),
                        (None, _) => span.dim { "Not linked" },
                    }
                    @if let JellyfinUsers::Listed(list) = jellyfin {
                        (link_form(u, &base, list))
                    }
                }
            }
            td data-label="Watchlist" {
                @match size {
                    Some(0) => span.dim { "No titles" },
                    Some(n) => (titles(n)),
                    None => span.dim { "Not read" },
                }
            }
            td { a href=(format!("{base}/remove")) { "Remove" } }
        }
    }
}

/// The form that links `u` to one of the Jellyfin accounts in `list`, or unlinks them. A link to an
/// account the list no longer has stays chosen, so sending the form unchanged does not unlink.
fn link_form(u: &UserRecord, base: &str, list: &[crate::jellyfin_client::JellyfinUser]) -> Markup {
    let current = u.jellyfin_user_id.as_deref();
    let listed = current.is_some_and(|id| list.iter().any(|j| j.id == id));
    html! {
        // A link reads the account's watch state from Jellyfin (finding 6); "Saving…" is true also
        // of "Not linked", which reads nothing.
        form.row method="post" action=(format!("{base}/link")) data-busy="Saving…" {
            select name="jellyfin" aria-label=(format!("Jellyfin account of {}", u.name)) {
                option value="" { "Not linked" }
                @if let (Some(id), false) = (current, listed) {
                    option value=(id) selected {
                        (u.jellyfin_username.as_deref().unwrap_or(id))
                    }
                }
                @for j in list {
                    @if current == Some(j.id.as_str()) {
                        option value=(j.id) selected { (j.name) }
                    } @else {
                        option value=(j.id) { (j.name) }
                    }
                }
            }
            button type="submit" { "Link" }
        }
    }
}

/// What the remove page says will leave: `leaving` titles in the library, and `unfetched` on no
/// other list that the library does not hold yet.
fn leaving_text(leaving: usize, unfetched: usize) -> String {
    let leaving = match leaving {
        0 => "No title will start leaving.".to_string(),
        1 => "1 title is on no other list and will start leaving.".to_string(),
        n => format!("{n} titles are on no other list and will start leaving."),
    };
    match unfetched {
        0 => leaving,
        1 => format!("{leaving} 1 more is not in the library yet and will no longer be fetched."),
        n => {
            format!("{leaving} {n} more are not in the library yet and will no longer be fetched.")
        }
    }
}

/// `GET /ui/users/{id}/remove`: what removing the user does, and the button that does it. The
/// counts come from the selection the removal uses (`Store::titles_leaving_if_removed`): the
/// titles in the library that start leaving, and the listed ones it does not hold, which are no
/// longer fetched. When the lists cannot be read the page offers a retry instead of a count.
async fn remove_page(ctx: &Ctx, id: &str) -> Response<Body> {
    let store = &ctx.app.store;
    let users = store.all_users().await;
    let Some(user) = users.iter().find(|u| u.id == id) else {
        // `all_users` skips a row that does not decode, so a user it does not give may be one
        // whose row is there and cannot be read, which is not a user who is gone (fix round 1,
        // P-M8).
        if let Err(e) = store.try_get_user(id.to_string()).await {
            warn!("The record of user {id} could not be read for its remove page: {e}");
            return message(
                StatusCode::INTERNAL_SERVER_ERROR,
                Some(&ctx.user),
                "User not read",
                html! { "That user's record could not be read. " a href=(USERS) { (BACK_TO_USERS) } },
            );
        }
        return message(
            StatusCode::NOT_FOUND,
            Some(&ctx.user),
            "User not found",
            html! { (user_error_message(&UserError::NotFound)) " " a href=(USERS) { (BACK_TO_USERS) } },
        );
    };
    let here = format!("{USERS}/{id}/remove");
    let preview = match store.titles_leaving_if_removed(id.to_string()).await {
        Ok(preview) => preview,
        Err(e) => {
            warn!("The remove page could not read the watchlists: {e}");
            return message(
                StatusCode::SERVICE_UNAVAILABLE,
                Some(&ctx.user),
                "Watchlists not read",
                html! {
                    "The watchlists could not be read, so what would leave the library is not "
                    "known. Nothing has been changed. " a href=(here) { "Try again" }
                },
            );
        }
    };
    let setting = store.ui_setting(DIRECT_ADD_USER).await;
    let receives = designated_among(&users, setting.as_deref()).is_some_and(|d| d.id == user.id);
    let others: Vec<UserRecord> = users.iter().filter(|u| u.id != user.id).cloned().collect();
    let next = designated_among(&others, setting.as_deref());
    page(
        StatusCode::OK,
        layout(
            "Remove a user",
            Some(&ctx.user),
            Nav::Users,
            html! {
                div.users {
                    h1 { "Remove " (user.name) }
                    p {
                        "Their watchlist and what they have watched are removed with them, and they "
                        "are signed out."
                    }
                    p { (leaving_text(preview.leaving.len(), preview.not_in_library.len())) }
                    @if receives {
                        p {
                            (user.name) " receives the titles added at the debrid service. "
                            @match next {
                                Some(n) => { "Once " (user.name) " is removed, " (n.name) " receives them." }
                                None => { "Once " (user.name) " is removed, nobody receives them." }
                            }
                        }
                    }
                    div.actions {
                        form.inline method="post" action=(here) {
                            button.deletes type="submit" { "Remove " (user.name) }
                        }
                        a href=(USERS) { "Keep " (user.name) }
                    }
                }
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{link_notice, user_row, JellyfinUsers};
    use crate::store::Store;
    use crate::test_loopback::{serve_fn, Reply};
    use crate::ui::html::wording::assert_wording;
    use crate::ui::test_support::*;
    use crate::ui::UiService;
    use crate::users::{Role, UserRecord};
    use crate::vfs::MediaType;
    use crate::watchlist::{new_entry, EntryOrigin, ListChange, DIRECT_ADD_USER};
    use hyper::StatusCode;

    /// A UI after setup over an empty library with one user, Alex: an admin with the password
    /// "password1" and no Jellyfin link, signed in with `token`.
    struct Fixture {
        ui: UiService,
        store: Store,
        app: crate::app_state::AppState,
        alex: UserRecord,
        token: String,
    }

    /// [`Fixture`], with a Jellyfin client for `jellyfin` (a base URL) when given.
    async fn fixture(jellyfin: Option<&str>) -> Fixture {
        let f = before_setup(jellyfin).await;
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

    /// Put each of `titles` on `user`'s list, as added in the UI.
    async fn list(store: &Store, user: &UserRecord, titles: &[(MediaType, u64)]) {
        let changes = titles
            .iter()
            .map(|(media_type, id)| {
                ListChange::Add(new_entry(
                    &user.id,
                    media_type.clone(),
                    *id,
                    EntryOrigin::Ui,
                    10,
                    false,
                ))
            })
            .collect();
        store.apply_list_changes(changes, 10).await.unwrap();
    }

    impl Fixture {
        async fn get(&self, path: &str) -> (StatusCode, String) {
            let resp = self.ui.handle(signed(get(path), &self.token)).await;
            (resp.status(), body_text(resp).await)
        }

        async fn post(&self, path: &str, form: &str) -> hyper::Response<dav_server::body::Body> {
            self.ui.handle(signed(post(path, form), &self.token)).await
        }
    }

    /// Finding 37 of the follow-up: the add form calls the password optional with a Jellyfin
    /// account only while a Jellyfin account can be chosen; without Jellyfin, where the form says
    /// each user needs a password, and while Jellyfin cannot be read, where it says a user then
    /// needs one (fix round 1, P-M2), the field is "Password".
    #[tokio::test]
    async fn the_add_form_calls_the_password_optional_only_with_jellyfin() {
        use crate::ui::pages::JELLYFIN_UNREADABLE;
        let jellyfin = fake_jellyfin(false).await;
        let unreadable = serve_fn(|_| Reply::json(404, "{}")).await;
        for (with, label, says) in [
            (
                Some(jellyfin.base.as_str()),
                "Password (optional with a Jellyfin account)",
                None,
            ),
            (
                Some(unreadable.base.as_str()),
                "Password",
                Some(JELLYFIN_UNREADABLE),
            ),
            (
                None,
                "Password",
                Some("Jellyfin is not set up, so each user needs a password."),
            ),
        ] {
            let f = fixture(with).await;
            let (status, body) = f.get("/ui/users").await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                body.contains(&format!(r#"<label for="password">{label}</label>"#)),
                "{body}"
            );
            for sentence in [
                JELLYFIN_UNREADABLE,
                "Jellyfin is not set up, so each user needs a password.",
            ] {
                assert_eq!(body.contains(sentence), says == Some(sentence), "{body}");
            }
            crate::ui::html::wording::assert_wording(&body);
        }
    }

    /// Finding 6: where Jellyfin lists its accounts, adding a user reads them and the new user's
    /// watch state, and "Link" reads an account's, so those forms carry the words their buttons
    /// show while they wait; "Link" says "Saving…", which is true also of a choice of "Not linked",
    /// which reads nothing (round 1, W-M4). Without Jellyfin, or while its list cannot be read, the add form
    /// offers no account and waits on nothing; no other form of the page waits, the remove page's
    /// neither.
    #[tokio::test]
    async fn the_forms_that_wait_on_jellyfin_say_so_and_no_other_does() {
        let listed = serve_fn(|req| {
            if req
                .lines()
                .next()
                .unwrap_or_default()
                .starts_with("GET /Users ")
            {
                return Reply::json(200, r#"[{"Name":"jo","Id":"jf-jo"}]"#);
            }
            Reply::json(404, "{}")
        })
        .await;
        let unreadable = serve_fn(|_| Reply::json(404, "{}")).await;
        for (jellyfin, waits) in [
            (Some(listed.base.as_str()), true),
            (Some(unreadable.base.as_str()), false),
            (None, false),
        ] {
            let f = fixture(jellyfin).await;
            let jo = person(&f.store, "Jo", Role::User).await;
            let (_, body) = f.get("/ui/users").await;
            let words = busy_words(&body);
            let links = words.iter().filter(|(a, _)| a.ends_with("/link")).count();
            assert_eq!(links, if waits { 2 } else { 0 }, "{body}");
            for (action, said) in words {
                let want = match action.as_str() {
                    "/ui/users/add" if waits => Some("Adding…"),
                    a if a.ends_with("/link") => Some("Saving…"),
                    _ => None,
                };
                assert_eq!(said.as_deref(), want, "{action} with {jellyfin:?}");
            }
            assert_wording(&body);
            let (_, body) = f.get(&format!("/ui/users/{}/remove", jo.id)).await;
            for (action, said) in busy_words(&body) {
                assert_eq!(said, None, "{action}");
            }
        }
    }

    #[tokio::test]
    async fn a_user_who_is_not_an_admin_gets_403_on_every_users_route() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        let (alex, jo_id) = (f.alex.id.clone(), jo.id.clone());
        let before = (
            f.store.all_users().await,
            f.store.ui_setting(DIRECT_ADD_USER).await,
        );
        for req in [
            get("/ui/users"),
            post("/ui/users/add", "name=Kim&role=admin&password=password1"),
            get(&format!("/ui/users/{alex}/remove")),
            post(&format!("/ui/users/{alex}/remove"), ""),
            post(&format!("/ui/users/{alex}/password"), "password=taken-over"),
            post(&format!("/ui/users/{jo_id}/role"), "role=admin"),
            post(&format!("/ui/users/{alex}/link"), "jellyfin="),
            post("/ui/users/direct-add", &format!("user={jo_id}")),
        ] {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = f.ui.handle(signed(req, &jo_token)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{what}");
            // The refusal leads to the user's own watchlist (finding 16).
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"Only an admin can manage users. <a href="/ui/watchlist">Go to your watchlist.</a>"#
                ),
                "{what}: {body}"
            );
            assert_wording(&body);
        }
        assert_eq!(
            (
                f.store.all_users().await,
                f.store.ui_setting(DIRECT_ADD_USER).await
            ),
            before
        );
        // Without a session, a GET goes to sign-in and a POST answers 401, as on every page.
        let resp = f.ui.handle(get("/ui/users")).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Fusers");
        let resp =
            f.ui.handle(post(&format!("/ui/users/{jo_id}/role"), "role=admin"))
                .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(f.store.get_user(jo_id).await.unwrap().role, Role::User);
    }

    // Security point: the role is checked from the user record read for each request.
    #[tokio::test]
    async fn an_admin_who_is_demoted_loses_the_users_page_at_once() {
        let f = fixture(None).await;
        let kim = person(&f.store, "Kim", Role::Admin).await;
        let kim_token = session(&f.store, &kim).await;
        let resp = f.ui.handle(signed(get("/ui/users"), &kim_token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = f
            .post(&format!("/ui/users/{}/role", kim.id), "role=user")
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=role&user={}", kim.id)
        );
        let resp = f.ui.handle(signed(get("/ui/users"), &kim_token)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// An admin who demotes themselves has lost this page, and goes to their own watchlist, where
    /// signing in lands (finding 16).
    #[tokio::test]
    async fn an_admin_who_demotes_themselves_goes_to_their_watchlist() {
        let f = fixture(None).await;
        person(&f.store, "Kim", Role::Admin).await;
        let resp = f
            .post(&format!("/ui/users/{}/role", f.alex.id), "role=user")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/watchlist?did=demoted");
        assert_eq!(
            f.store.get_user(f.alex.id.clone()).await.unwrap().role,
            Role::User
        );
    }

    #[tokio::test]
    async fn adding_a_user_shows_them_in_the_table() {
        let f = fixture(None).await;
        let resp = f
            .post("/ui/users/add", "name=Jo&role=user&password=password2")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let jo = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Jo")
            .expect("Jo was added");
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=user-added&user={}", jo.id)
        );
        assert_eq!(jo.role, Role::User);
        assert!(crate::auth::verify_password(
            "password2",
            jo.password_hash.as_deref().unwrap()
        ));
        let (status, body) = f.get("/ui/users").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<td>Jo</td>"), "{body}");
        assert!(
            body.contains(&format!("action=\"/ui/users/{}/role\"", jo.id)),
            "{body}"
        );
        assert!(body.contains("No titles"), "{body}");
        assert!(!body.contains("password2"));
        // The page's buttons are all plain: its rows', "Add user" and "Save" (finding 13).
        assert!(body.contains(">Add user</button>"), "{body}");
        assert_eq!(filled_buttons(&body), Vec::<String>::new(), "{body}");
        // The add form asks for a new password, and so does each row's.
        assert!(
            body.matches("type=\"password\" name=\"password\"").count()
                == body.matches("autocomplete=\"new-password\"").count()
                && body.contains("autocomplete=\"new-password\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_rule_that_fails_shows_its_message_and_changes_nothing() {
        let f = fixture(None).await;
        person(&f.store, "Jo", Role::User).await;
        let before = f.store.all_users().await;
        let resp = f
            .post("/ui/users/add", "name=jo&role=admin&password=secret-three")
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(body.contains("That name is already in use."), "{body}");
        assert!(
            body.contains("value=\"jo\""),
            "the name typed is kept: {body}"
        );
        assert!(!body.contains("secret-three"));
        assert_eq!(f.store.all_users().await, before);
        // The other forms show their rule's message the same way, and change nothing.
        let alex = &f.alex.id;
        for (path, form, text) in [
            (
                format!("/ui/users/{alex}/role"),
                "role=user",
                "The last admin cannot be removed or demoted.",
            ),
            (
                format!("/ui/users/{alex}/password"),
                "password=short",
                "A password needs at least 8 characters.",
            ),
            (
                format!("/ui/users/{alex}/password"),
                "clear=1",
                "At least one admin must keep a password of their own.",
            ),
            (
                format!("/ui/users/{alex}/remove"),
                "",
                "The last admin cannot be removed or demoted.",
            ),
        ] {
            let resp = f.post(&path, form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path} {form}");
            let body = body_text(resp).await;
            assert!(body.contains(text), "{path} {form}: {body}");
            assert!(!body.contains("short\""), "{body}");
            assert_eq!(f.store.all_users().await, before, "{path} {form}");
        }
    }

    #[tokio::test]
    async fn the_remove_page_says_how_many_titles_will_start_leaving() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let titles = [
            (MediaType::Movie, 1),
            (MediaType::Movie, 2),
            (MediaType::Show, 3),
            (MediaType::Movie, 4),
        ];
        for (media_type, id) in &titles {
            crate::ui::model::test_support::hold(&f.store, media_type.clone(), *id).await;
        }
        list(&f.store, &jo, &titles).await;
        list(&f.store, &f.alex, &[(MediaType::Movie, 4)]).await;
        let (status, body) = f.get(&format!("/ui/users/{}/remove", jo.id)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("3 titles are on no other list and will start leaving."),
            "{body}"
        );
        assert!(
            body.contains(&format!("action=\"/ui/users/{}/remove\"", jo.id)),
            "{body}"
        );
        // The confirming button deletes, so it is the page's one filled button, in the problem
        // colour (finding 13).
        assert!(
            body.contains(r#"<button class="deletes" type="submit">Remove Jo</button>"#),
            "{body}"
        );
        assert_eq!(filled_buttons(&body), ["Remove Jo"], "{body}");
        assert_eq!(
            f.store.all_list_entries().await.len(),
            5,
            "the page changes nothing"
        );
        assert!(f.store.get_user(jo.id).await.is_some());
    }

    /// Only a title in the library can start leaving. A title on Jo's list alone that the library
    /// does not hold yet is counted apart: it is no longer fetched once Jo is removed.
    #[tokio::test]
    async fn the_remove_page_counts_only_titles_in_the_library_as_leaving() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        for (media_type, id) in [(MediaType::Movie, 1), (MediaType::Movie, 2)] {
            crate::ui::model::test_support::hold(&f.store, media_type, id).await;
        }
        let titles = [
            (MediaType::Movie, 1),
            (MediaType::Movie, 2),
            (MediaType::Show, 3),
            (MediaType::Movie, 4),
            (MediaType::Movie, 5),
        ];
        list(&f.store, &jo, &titles).await;
        list(&f.store, &f.alex, &[(MediaType::Movie, 5)]).await;
        let (status, body) = f.get(&format!("/ui/users/{}/remove", jo.id)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("2 titles are on no other list and will start leaving."),
            "{body}"
        );
        assert!(
            body.contains("2 more are not in the library yet and will no longer be fetched."),
            "{body}"
        );
        // With one title not in the library, and none at all.
        let kim = person(&f.store, "Kim", Role::User).await;
        list(&f.store, &kim, &[(MediaType::Movie, 6)]).await;
        let (_, body) = f.get(&format!("/ui/users/{}/remove", kim.id)).await;
        assert!(body.contains("<p>No title will start leaving."), "{body}");
        assert!(
            body.contains("1 more is not in the library yet and will no longer be fetched."),
            "{body}"
        );
        let (_, body) = f.get(&format!("/ui/users/{}/remove", f.alex.id)).await;
        assert!(!body.contains("not in the library yet"), "{body}");
    }

    // Notes ruling 7
    #[tokio::test]
    async fn the_remove_page_says_when_nothing_leaves_and_who_receives_direct_adds_next() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        list(&f.store, &jo, &[(MediaType::Movie, 4)]).await;
        list(&f.store, &f.alex, &[(MediaType::Movie, 4)]).await;
        f.store
            .set_ui_setting(DIRECT_ADD_USER, jo.id.clone())
            .await
            .unwrap();
        let (_, body) = f.get(&format!("/ui/users/{}/remove", jo.id)).await;
        assert!(
            body.contains("<p>No title will start leaving.</p>"),
            "{body}"
        );
        assert!(!body.contains("0 titles"), "{body}");
        assert!(
            body.contains("Jo receives the titles added at the debrid service."),
            "{body}"
        );
        assert_wording(&body);
        assert!(
            body.contains("Once Jo is removed, Alex receives them."),
            "{body}"
        );
        // Alex does not receive them while the setting names Jo.
        let (_, body) = f.get(&format!("/ui/users/{}/remove", f.alex.id)).await;
        assert!(!body.contains("receives the titles"), "{body}");
    }

    // Notes ruling 7
    #[tokio::test]
    async fn when_the_lists_cannot_be_read_the_remove_page_offers_a_retry_and_no_count() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        f.store.make_watchlist_table_unreadable();
        let path = format!("/ui/users/{}/remove", jo.id);
        let (status, body) = f.get(&path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains(&format!("href=\"{path}\">Try again</a>")),
            "{body}"
        );
        assert!(!body.contains("will start leaving"), "{body}");
        assert!(!body.contains(&format!("action=\"{path}\"")), "{body}");
    }

    /// Fix round 1, P-M8: the remove page of a user whose row is there and cannot be read answers
    /// 500 and says the record could not be read, logged at warn by the user's id alone, and
    /// offers no button; a user who is not there keeps the 404 and "That user no longer exists."
    #[tokio::test]
    async fn the_remove_page_of_a_user_whose_record_cannot_be_read_answers_500() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        f.store.put_raw_user_row(&jo.id, b"not a user");
        let path = format!("/ui/users/{}/remove", jo.id);
        let ((status, body), logs) =
            crate::test_log::capture_async(tracing::Level::WARN, f.get(&path)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let read = crate::ui::html::wording::readable(&body);
        assert!(
            read.contains("That user's record could not be read."),
            "{body}"
        );
        assert!(!read.contains("no longer exists"), "{body}");
        assert!(!body.contains(&format!("action=\"{path}\"")), "{body}");
        assert!(logs.contains(&jo.id), "{logs}");
        assert!(!logs.contains("not a user"), "{logs}");
        crate::ui::html::wording::assert_wording(&body);

        let (status, body) = f.get("/ui/users/ffffffffffffffff/remove").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("That user no longer exists."), "{body}");
    }

    #[tokio::test]
    async fn removing_a_user_removes_their_entries_and_signs_them_out() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        list(
            &f.store,
            &jo,
            &[(MediaType::Movie, 1), (MediaType::Movie, 2)],
        )
        .await;
        list(&f.store, &f.alex, &[(MediaType::Movie, 2)]).await;
        let jo_token = session(&f.store, &jo).await;
        let resp = f.ui.handle(signed(get("/ui/library"), &jo_token)).await;
        assert_eq!(resp.status(), StatusCode::OK, "Jo is signed in");

        let resp = f.post(&format!("/ui/users/{}/remove", jo.id), "").await;

        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=user-removed&user={}", jo.id)
        );
        assert!(f.store.get_user(jo.id.clone()).await.is_none());
        let left: Vec<String> = f
            .store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| e.user_id)
            .collect();
        assert_eq!(left, vec![f.alex.id.clone()]);
        let leaving: Vec<_> = f
            .store
            .all_leaving()
            .await
            .into_iter()
            .map(|(media_type, id, _)| (media_type, id))
            .collect();
        assert_eq!(leaving, vec![(MediaType::Movie, 1)]);
        assert!(f.store.get_session(jo_token.clone()).await.is_none());
        let resp = f.ui.handle(signed(get("/ui/library"), &jo_token)).await;
        assert_eq!(location(&resp), "/ui/signin?next=%2Fui%2Flibrary");
        let (status, body) = f.get("/ui/users").await;
        assert_eq!(status, StatusCode::OK, "the admin is still signed in");
        assert!(!body.contains("<td>Jo</td>"), "{body}");
    }

    // Notes ruling 8
    #[tokio::test]
    async fn an_admin_who_removes_themselves_is_signed_out() {
        let f = fixture(None).await;
        let kim = person(&f.store, "Kim", Role::Admin).await;
        let kim_token = session(&f.store, &kim).await;
        let resp =
            f.ui.handle(signed(
                post(&format!("/ui/users/{}/remove", kim.id), ""),
                &kim_token,
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/signin");
        let cookie = resp.headers()["set-cookie"].to_str().unwrap();
        assert!(
            cookie.starts_with("dmm_session=;") && cookie.contains("Max-Age=0"),
            "{cookie}"
        );
        assert!(f.store.get_user(kim.id).await.is_none());
        assert!(f.store.get_session(kim_token).await.is_none());
        // The last admin with a password cannot go, and stays signed in.
        let resp = f.post(&format!("/ui/users/{}/remove", f.alex.id), "").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(resp.headers().get("set-cookie").is_none());
        assert!(f.store.get_user(f.alex.id.clone()).await.is_some());
    }

    // Notes ruling 6
    #[tokio::test]
    async fn setting_or_clearing_a_password_ends_that_users_other_sessions() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_sessions = [session(&f.store, &jo).await, session(&f.store, &jo).await];
        let alex_other = session(&f.store, &f.alex).await;

        let resp = f
            .post(
                &format!("/ui/users/{}/password", jo.id),
                "password=new-password1",
            )
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=password&user={}", jo.id)
        );
        for token in &jo_sessions {
            assert!(f.store.get_session(token.clone()).await.is_none());
        }
        let hash = f.store.get_user(jo.id.clone()).await.unwrap().password_hash;
        assert!(crate::auth::verify_password(
            "new-password1",
            &hash.unwrap()
        ));
        // An admin who sets their own keeps the session that sent the form, and no other.
        let resp = f
            .post(
                &format!("/ui/users/{}/password", f.alex.id),
                "password=new-password2",
            )
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=password&user={}", f.alex.id)
        );
        assert!(f.store.get_session(f.token.clone()).await.is_some());
        assert!(f.store.get_session(alex_other).await.is_none());
        // Clearing a password ends the sessions too.
        let resp = f
            .post(&format!("/ui/users/{}/link", jo.id), "jellyfin=jf-jo")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let jo_token = session(&f.store, &jo).await;
        let resp = f
            .post(&format!("/ui/users/{}/password", jo.id), "clear=1")
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=password-cleared&user={}", jo.id)
        );
        assert_eq!(
            f.store.get_user(jo.id.clone()).await.unwrap().password_hash,
            None
        );
        assert!(f.store.get_session(jo_token).await.is_none());
    }

    #[tokio::test]
    async fn linking_shows_the_accounts_jellyfin_returns_and_sets_tracking_since() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let (_, body) = f.get("/ui/users").await;
        assert!(
            body.contains("<option value=\"jf-jo\">jo</option>"),
            "{body}"
        );
        assert!(
            body.contains("<option value=\"jf-sam\">sam</option>"),
            "{body}"
        );
        let link = format!("/ui/users/{}/link", jo.id);
        assert!(body.contains(&format!("action=\"{link}\"")), "{body}");

        // An id Jellyfin did not list is refused.
        let resp = f.post(&link, "jellyfin=jf-evil").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(f.store.get_user(jo.id.clone()).await.unwrap(), jo);

        // The stored name is the list's, whatever the form says.
        let before = crate::now_unix_secs();
        let resp = f.post(&link, "jellyfin=jf-jo&jellyfin_name=mallory").await;
        let after = crate::now_unix_secs();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let linked = f.store.get_user(jo.id.clone()).await.unwrap();
        assert_eq!(linked.jellyfin_user_id.as_deref(), Some("jf-jo"));
        assert_eq!(linked.jellyfin_username.as_deref(), Some("jo"));
        let since = linked.tracking_since.unwrap();
        assert!((before..=after).contains(&since), "{since}");
        let (_, body) = f.get(location(&resp)).await;
        assert!(body.contains("Jo is linked to Jellyfin."), "{body}");
        // Nothing came off, so the notice says no more than that.
        assert!(!body.contains("already finished"), "{body}");

        // An empty choice unlinks.
        let resp = f.post(&link, "jellyfin=").await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=unlinked&user={}", jo.id)
        );
        let unlinked = f.store.get_user(jo.id).await.unwrap();
        assert_eq!(unlinked.jellyfin_user_id, None);
        assert_eq!(unlinked.tracking_since, Some(since));
    }

    /// Choosing the account a user is already linked to takes no reading and ends no session, but
    /// when Jellyfin's name for that account has changed, the stored name follows it, under the
    /// name rules: a name another user has is refused and nothing changes.
    #[tokio::test]
    async fn choosing_the_same_account_again_refreshes_a_name_jellyfin_changed() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        // Jo is linked to jf-jo under the name Jellyfin used to give it.
        let jo = person(&f.store, "Jo", Role::User).await;
        let mut stale = jo.clone();
        stale.jellyfin_user_id = Some("jf-jo".into());
        stale.jellyfin_username = Some("joanna".into());
        stale.tracking_since = Some(5);
        f.store.put_user(stale.clone()).await.unwrap();
        let jo_session = session(&f.store, &stale).await;
        let reads = || {
            jellyfin
                .heads()
                .iter()
                .filter(|h| h.contains("userId="))
                .count()
        };
        let reads_before = reads();

        let resp = f
            .post(&format!("/ui/users/{}/link", jo.id), "jellyfin=jf-jo")
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=link-same&user={}", jo.id)
        );
        let refreshed = f.store.get_user(jo.id.clone()).await.unwrap();
        assert_eq!(refreshed.jellyfin_username.as_deref(), Some("jo"));
        assert_eq!(
            UserRecord {
                jellyfin_username: Some("joanna".into()),
                ..refreshed
            },
            stale,
            "nothing else changes"
        );
        assert_eq!(reads(), reads_before, "no reading is taken");
        assert!(f.store.get_session(jo_session).await.is_some());

        // Kim is linked to jf-sam as "kimmy", and Jellyfin now calls that account "sam", which is
        // another user's name.
        let kim = person(&f.store, "Kim", Role::User).await;
        person(&f.store, "Sam", Role::User).await;
        let mut kimmy = kim.clone();
        kimmy.jellyfin_user_id = Some("jf-sam".into());
        kimmy.jellyfin_username = Some("kimmy".into());
        f.store.put_user(kimmy.clone()).await.unwrap();
        let resp = f
            .post(&format!("/ui/users/{}/link", kim.id), "jellyfin=jf-sam")
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(body.contains("That name is already in use."), "{body}");
        assert_eq!(f.store.get_user(kim.id).await.unwrap(), kimmy);
    }

    /// After a link the page says how many titles on the list came off as already finished, and
    /// how many of those leave the library and when.
    #[tokio::test]
    async fn after_a_link_the_page_says_which_finished_titles_came_off_and_when_they_leave() {
        // On the fake Jellyfin, jf-sam has played movie 1.
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let kim = person(&f.store, "Kim", Role::User).await;
        crate::setup::test_support::own(&f.store, MediaType::Movie, 1).await;
        list(
            &f.store,
            &kim,
            &[(MediaType::Movie, 1), (MediaType::Movie, 2)],
        )
        .await;
        let resp = f
            .post(&format!("/ui/users/{}/link", kim.id), "jellyfin=jf-sam")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let entries = f.store.all_list_entries().await;
        assert_eq!(
            entries.iter().map(|e| e.tmdb_id).collect::<Vec<_>>(),
            vec![2]
        );
        let leaving = f.store.all_leaving().await;
        assert_eq!(leaving.len(), 1);
        let on = crate::ui::model::short_date(leaving[0].2 + 604_800);
        let (_, body) = f.get(location(&resp)).await;
        // The link was made, so the notice is in the good colour (finding 19).
        assert!(
            body.contains(&format!(
                "<p class=\"notice good\" role=\"status\">Kim is linked to Jellyfin. 1 title on \
                 their list was already finished and has come off it. It is on no other list and \
                 leaves the library on {on}."
            )),
            "{body}"
        );
    }

    /// The notice's sentences, for one title and for several.
    #[test]
    fn the_link_notice_counts_the_titles_that_came_off_and_those_that_leave() {
        let on = 1_795_000_000;
        let date = crate::ui::model::short_date(on);
        assert_eq!(link_notice("Kim", 0, 0, on), "Kim is linked to Jellyfin.");
        assert_eq!(
            link_notice("Kim", 1, 0, on),
            "Kim is linked to Jellyfin. 1 title on their list was already finished and has come \
             off it."
        );
        assert_eq!(
            link_notice("Kim", 3, 2, on),
            format!(
                "Kim is linked to Jellyfin. 3 titles on their list were already finished and \
                 have come off it. 2 of them are on no other list and leave the library on {date}."
            )
        );
        assert_eq!(
            link_notice("Kim", 3, 1, on),
            format!(
                "Kim is linked to Jellyfin. 3 titles on their list were already finished and \
                 have come off it. 1 of them is on no other list and leaves the library on {date}."
            )
        );
    }

    // Notes ruling 5
    #[tokio::test]
    async fn a_link_jellyfin_cannot_read_is_not_made_and_says_so() {
        let jellyfin = fake_jellyfin(true).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let resp = f
            .post(&format!("/ui/users/{}/link", jo.id), "jellyfin=jf-jo")
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(
            body.contains("Jellyfin could not be read, so the link was not made. Try again."),
            "{body}"
        );
        assert_eq!(f.store.get_user(jo.id.clone()).await.unwrap(), jo);
    }

    // Notes ruling 5b
    #[tokio::test]
    async fn adding_a_linked_user_reads_their_watch_state_once() {
        // On the fake Jellyfin, jf-sam has played movie 1.
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let resp = f
            .post("/ui/users/add", "name=Kim&role=user&jellyfin=jf-sam")
            .await;
        let kim_id = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Kim")
            .map(|u| u.id)
            .expect("Kim was added");
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=user-added&user={kim_id}")
        );
        let kim = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Kim")
            .unwrap();
        assert_eq!(kim.jellyfin_username.as_deref(), Some("sam"));
        let watch = f
            .store
            .get_watch(kim.id, MediaType::Movie, 1)
            .await
            .unwrap();
        assert_eq!(watch.watched(None), vec![(0, 0)]);
        let item_reads = jellyfin
            .heads()
            .iter()
            .filter(|h| h.contains("userId=jf-sam"))
            .count();
        assert_eq!(item_reads, 1);

        // When that read fails, the user stays and the page says when it is read.
        let jellyfin = fake_jellyfin(true).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let resp = f
            .post("/ui/users/add", "name=Kim&role=user&jellyfin=jf-sam")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let kim = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Kim");
        assert!(kim.is_some(), "the user stays");
        let (_, body) = f.get(location(&resp)).await;
        // Something was not done, so the notice is plain, not in the good colour (finding 19).
        assert!(
            body.contains(
                "<p class=\"notice\" role=\"status\">Kim was added, but Jellyfin could not be read \
                 just now. Their watch state is read at the next sync."
            ),
            "{body}"
        );
    }

    // Fix round 1, finding 2
    #[tokio::test]
    async fn linking_a_user_to_the_jellyfin_account_they_have_changes_nothing() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let link = format!("/ui/users/{}/link", jo.id);
        let resp = f.post(&link, "jellyfin=jf-jo").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let linked = f.store.get_user(jo.id.clone()).await.unwrap();
        let jo_token = session(&f.store, &jo).await;
        // The account list is read to compare its name (B2), but no reading is taken.
        let readings = || {
            jellyfin
                .heads()
                .iter()
                .filter(|h| h.contains("userId="))
                .count()
        };
        let asked = readings();

        let resp = f.post(&link, "jellyfin=jf-jo").await;

        assert_eq!(
            location(&resp),
            format!("/ui/users?did=link-same&user={}", jo.id)
        );
        assert_eq!(readings(), asked, "no reading is taken again");
        assert_eq!(f.store.get_user(jo.id.clone()).await.unwrap(), linked);
        assert!(f.store.get_session(jo_token.clone()).await.is_some());
        // "Not linked" sent for a user who has no link changes nothing either.
        let kim = person(&f.store, "Kim", Role::User).await;
        let kim_token = session(&f.store, &kim).await;
        let resp = f
            .post(&format!("/ui/users/{}/link", kim.id), "jellyfin=")
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=link-same&user={}", kim.id)
        );
        assert_eq!(f.store.get_user(kim.id.clone()).await.unwrap(), kim);
        assert!(f.store.get_session(kim_token).await.is_some());
    }

    // Fix round 1, finding 6
    #[tokio::test]
    async fn removing_or_changing_a_users_jellyfin_link_ends_their_other_sessions() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let link = format!("/ui/users/{}/link", jo.id);
        let before_any = session(&f.store, &jo).await;
        let resp = f.post(&link, "jellyfin=jf-jo").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(
            f.store.get_session(before_any.clone()).await.is_some(),
            "a first link ends no session"
        );

        // Moved to another account.
        let resp = f.post(&link, "jellyfin=jf-sam").await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let moved = f.store.get_user(jo.id.clone()).await.unwrap();
        assert_eq!(moved.jellyfin_user_id.as_deref(), Some("jf-sam"));
        assert!(f.store.get_session(before_any).await.is_none());

        // Removed.
        let after_move = session(&f.store, &jo).await;
        let resp = f.post(&link, "jellyfin=").await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=unlinked&user={}", jo.id)
        );
        assert_eq!(
            f.store.get_user(jo.id).await.unwrap().jellyfin_user_id,
            None
        );
        assert!(f.store.get_session(after_move).await.is_none());
        assert!(f.store.get_session(f.token.clone()).await.is_some());

        // An admin who removes their own link keeps the session that sent the form.
        let resp = f
            .post(&format!("/ui/users/{}/link", f.alex.id), "jellyfin=jf-sam")
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let alex_other = session(&f.store, &f.alex).await;
        let resp = f
            .post(&format!("/ui/users/{}/link", f.alex.id), "jellyfin=")
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=unlinked&user={}", f.alex.id)
        );
        assert!(f.store.get_session(alex_other).await.is_none());
        assert!(f.store.get_session(f.token.clone()).await.is_some());
    }

    // Fix round 1, finding 4
    #[tokio::test]
    async fn a_notice_shows_only_for_a_user_who_exists_and_has_a_jellyfin_link() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        for query in [
            format!("linked={}&finished=2&leaving=1", jo.id),
            format!("unread={}", jo.id),
            "linked=ffffffffffffffff&finished=1&leaving=1".to_string(),
            "unread=ffffffffffffffff".to_string(),
        ] {
            let (status, body) = f.get(&format!("/ui/users?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert!(!body.contains("class=\"notice"), "{query}: {body}");
            assert!(
                !body.contains("is linked to Jellyfin") && !body.contains("was added"),
                "{query}: {body}"
            );
        }
    }

    /// The one notice of `body`, as `(good, words)`: whether it is in the good colour, and what it
    /// says. Fails when the page has no notice or more than one.
    fn the_notice(body: &str) -> (bool, String) {
        let notices: Vec<&str> = body.split(r#"<p class="notice"#).skip(1).collect();
        assert_eq!(notices.len(), 1, "{body}");
        let notice = notices[0];
        let good = notice.starts_with(" good\"");
        let words = notice.split_once(r#"role="status">"#).unwrap().1;
        (good, words.split_once("</p>").unwrap().0.to_string())
    }

    /// Follow the redirect `resp` answers with, and return where it led and the page there.
    async fn follow(
        f: &Fixture,
        resp: hyper::Response<dav_server::body::Body>,
    ) -> (String, String) {
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let to = location(&resp).to_string();
        let (status, body) = f.get(&to).await;
        assert_eq!(status, StatusCode::OK, "{to}");
        assert_wording(&body);
        (to, body)
    }

    /// Finding 32: every change the users page makes comes back with one notice, which names the
    /// user by a lookup of the id its address carries: in the good colour when what was asked was
    /// done, and plain when nothing changed.
    #[tokio::test]
    async fn every_change_of_the_users_page_comes_back_with_one_notice() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let id = jo.id.clone();
        let (role, password) = (
            format!("/ui/users/{id}/role"),
            format!("/ui/users/{id}/password"),
        );
        for (path, form, did, good, words) in [
            (
                role.as_str(),
                "role=user".to_string(),
                "role-same",
                false,
                "Jo's role was not changed.",
            ),
            (
                role.as_str(),
                "role=admin".to_string(),
                "role",
                true,
                "Jo is now an admin.",
            ),
            (
                role.as_str(),
                "role=user".to_string(),
                "role",
                true,
                "Jo is now a user.",
            ),
            (
                password.as_str(),
                "password=password9".to_string(),
                "password",
                true,
                "Jo's password is set.",
            ),
            (
                "/ui/users/direct-add",
                format!("user={id}"),
                "direct",
                true,
                "Titles added at the debrid service now go on Jo's list.",
            ),
            (
                "/ui/users/direct-add",
                format!("user={id}"),
                "direct-same",
                false,
                "Nothing was changed: titles added at the debrid service still go on Jo's list.",
            ),
        ] {
            let (to, body) = follow(&f, f.post(path, &form).await).await;
            assert_eq!(
                to,
                format!("/ui/users?did={did}&user={id}"),
                "{path} {form}"
            );
            assert_eq!(
                the_notice(&body),
                (good, words.to_string()),
                "{path} {form}"
            );
        }

        let (to, body) = follow(
            &f,
            f.post("/ui/users/add", "name=Kim&role=user&password=password2")
                .await,
        )
        .await;
        let kim = f
            .store
            .all_users()
            .await
            .into_iter()
            .find(|u| u.name == "Kim")
            .unwrap();
        assert_eq!(to, format!("/ui/users?did=user-added&user={}", kim.id));
        assert_eq!(the_notice(&body), (true, "Kim is added.".to_string()));

        // Removing a user names nobody, since the user is gone by the time the page is drawn.
        let (to, body) = follow(
            &f,
            f.post(&format!("/ui/users/{}/remove", kim.id), "").await,
        )
        .await;
        assert_eq!(to, format!("/ui/users?did=user-removed&user={}", kim.id));
        assert_eq!(
            the_notice(&body),
            (
                true,
                "The user is removed, with their watchlist.".to_string()
            )
        );
    }

    /// Finding 42 of the follow-up leaves the users page as it was: it draws no card, its way back
    /// names none, and its notice stands under its heading.
    #[tokio::test]
    async fn the_users_pages_notice_stands_under_its_heading_and_its_way_back_names_no_card() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let (to, body) = follow(
            &f,
            f.post(&format!("/ui/users/{}/role", jo.id), "role=admin")
                .await,
        )
        .await;
        assert!(!to.contains('#'), "{to}");
        assert!(
            body.contains(
                r#"<h1>Users</h1><p class="notice good" role="status">Jo is now an admin.</p>"#
            ),
            "{body}"
        );
        assert!(!body.contains(r#"id="card-"#), "{body}");
    }

    /// Finding 32, with Jellyfin: a link taken away, a link sent as it was, and a password cleared.
    #[tokio::test]
    async fn a_change_of_a_jellyfin_link_or_a_cleared_password_comes_back_with_one_notice() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let id = jo.id.clone();
        let link = format!("/ui/users/{id}/link");
        let (to, body) = follow(&f, f.post(&link, "jellyfin=").await).await;
        assert_eq!(to, format!("/ui/users?did=link-same&user={id}"));
        assert_eq!(
            the_notice(&body),
            (false, "Jo's Jellyfin account was not changed.".to_string())
        );

        let resp = f.post(&link, "jellyfin=jf-jo").await;
        assert!(location(&resp).starts_with(&format!("/ui/users?linked={id}&")));
        let (to, body) = follow(&f, f.post(&link, "jellyfin=jf-jo").await).await;
        assert_eq!(to, format!("/ui/users?did=link-same&user={id}"));
        assert_eq!(
            the_notice(&body),
            (false, "Jo's Jellyfin account was not changed.".to_string())
        );

        let (to, body) = follow(&f, f.post(&link, "jellyfin=").await).await;
        assert_eq!(to, format!("/ui/users?did=unlinked&user={id}"));
        assert_eq!(
            the_notice(&body),
            (
                true,
                "Jo is no longer linked to a Jellyfin account.".to_string()
            )
        );

        // Linked again, Jo can do without a password of their own.
        f.post(&link, "jellyfin=jf-jo").await;
        let (to, body) = follow(
            &f,
            f.post(&format!("/ui/users/{id}/password"), "clear=1").await,
        )
        .await;
        assert_eq!(to, format!("/ui/users?did=password-cleared&user={id}"));
        assert_eq!(
            the_notice(&body),
            (
                true,
                "Jo's password is cleared, so they sign in with their Jellyfin password."
                    .to_string()
            )
        );
    }

    /// Fix round 2: "Change" decides between "is now" and "was not changed" from the role
    /// `users::set_role` replaced, read under the lock it sets the role under. When that read
    /// fails, here on a user's row that does not decode, nothing is set, and the page says why
    /// with no notice. The owner's older point of 6 December 2026: a row that is there and cannot
    /// be read is not a user who is gone, so the page answers 500 and says the record could not be
    /// read.
    #[tokio::test]
    async fn a_role_change_whose_user_could_not_be_read_sets_nothing_and_draws_no_notice() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        f.store.put_raw_user_row(&jo.id, b"not a user");
        let resp = f
            .post(&format!("/ui/users/{}/role", jo.id), "role=admin")
            .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_text(resp).await;
        assert!(
            crate::ui::html::wording::readable(&body)
                .contains("That user's record could not be read, so nothing was changed."),
            "{body}"
        );
        assert!(!body.contains(r#"<p class="notice"#), "{body}");
        assert!(f.store.try_get_user(jo.id.clone()).await.is_err());
    }

    /// The owner's older point of 6 December 2026: every change the users page makes to a user
    /// whose row is there and cannot be read is refused with 500 and a sentence that says so, and
    /// writes nothing: the row is still the one that does not decode. The failure is logged at warn
    /// with the user's id and nothing else of the row. A user who is not there keeps "That user no
    /// longer exists." and its 400.
    #[tokio::test]
    async fn every_change_to_a_user_whose_record_cannot_be_read_is_refused_with_500() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let unreadable = "That user's record could not be read, so nothing was changed.";
        let changes = |id: &str| {
            [
                (format!("/ui/users/{id}/role"), "role=admin".to_string()),
                (
                    format!("/ui/users/{id}/password"),
                    "password=password9".to_string(),
                ),
                (format!("/ui/users/{id}/link"), "jellyfin=".to_string()),
                (format!("/ui/users/{id}/remove"), String::new()),
                ("/ui/users/direct-add".to_string(), format!("user={id}")),
            ]
        };
        for (path, form) in changes(&jo.id) {
            f.store.put_raw_user_row(&jo.id, b"not a user");
            let (resp, logs) =
                crate::test_log::capture_async(tracing::Level::WARN, f.post(&path, &form)).await;
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            let body = body_text(resp).await;
            assert!(
                crate::ui::html::wording::readable(&body).contains(unreadable),
                "{path}: {body}"
            );
            assert!(!body.contains(r#"<p class="notice"#), "{path}: {body}");
            assert!(
                f.store.try_get_user(jo.id.clone()).await.is_err(),
                "{path}: the row was written"
            );
            assert!(logs.contains(&jo.id), "{path}: {logs}");
            assert!(!logs.contains("not a user"), "{path}: {logs}");
            crate::ui::html::wording::assert_wording(&body);
        }
        assert_ne!(
            f.store.try_ui_setting(DIRECT_ADD_USER).await.unwrap(),
            Some(jo.id.clone())
        );

        // A user who is not there is refused as before.
        let gone = "0123456789abcdef";
        for (path, form) in changes(gone) {
            let resp = f.post(&path, &form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let body = body_text(resp).await;
            assert!(
                crate::ui::html::wording::readable(&body).contains("That user no longer exists."),
                "{path}: {body}"
            );
        }
    }

    /// Fix round 1, N-M3: "Give them to" decides between a change and none from who received the
    /// titles before, read through calls that report their failure; when that read fails, here on
    /// a stored choice that does not decode, the change is made and the way back carries no
    /// notice.
    #[tokio::test]
    async fn a_direct_add_whose_choice_before_could_not_be_read_comes_back_with_no_notice() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        f.store
            .put_raw_ui_setting_row(DIRECT_ADD_USER, b"not a user id");
        let resp = f
            .post("/ui/users/direct-add", &format!("user={}", jo.id))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/users");
        assert_eq!(
            f.store.try_ui_setting(DIRECT_ADD_USER).await.unwrap(),
            Some(jo.id.clone())
        );
    }

    /// Fix round 1, N-I1: the page draws a notice only when the store agrees with it as the page is
    /// drawn, so an address made by hand cannot report a change that is not so: a password set
    /// needs one, a password cleared none, a link taken away no link, "Give them to" that user to
    /// receive the titles, a removal no user with the id, and every other notice the user. A
    /// `user` that is not shaped as a user id is not looked up, and the list pages' codes, and the
    /// page's own from before fix round 1 (`added`, `removed`), say nothing here. Fix round 2: Lee
    /// has only a Jellyfin link, so "password is set" is not drawn for him, and "cleared" is.
    #[tokio::test]
    async fn a_notice_draws_only_when_the_store_agrees_with_it() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let kim = person(&f.store, "Kim", Role::User).await;
        let (jo_id, kim_id) = (jo.id.clone(), kim.id.clone());
        let resp = f
            .post(&format!("/ui/users/{kim_id}/link"), "jellyfin=jf-sam")
            .await;
        assert!(location(&resp).starts_with(&format!("/ui/users?linked={kim_id}&")));
        let lee = person(&f.store, "Lee", Role::User).await;
        let mut lee = f.store.get_user(lee.id).await.unwrap();
        lee.password_hash = None;
        lee.jellyfin_user_id = Some("jf-lee".into());
        lee.jellyfin_username = Some("lee".into());
        let lee_id = lee.id.clone();
        f.store.put_user(lee).await.unwrap();
        let none = "ffffffffffffffff";
        // Jo has a password and no link, Kim a password and a link, Lee only a link, and Alex
        // receives the titles.
        let drawn = [
            (
                format!("did=password-cleared&user={lee_id}"),
                "Lee's password is cleared, so they sign in with their Jellyfin password.",
            ),
            (
                format!("did=password&user={jo_id}"),
                "Jo's password is set.",
            ),
            (
                format!("did=unlinked&user={jo_id}"),
                "Jo is no longer linked to a Jellyfin account.",
            ),
            (format!("did=role&user={jo_id}"), "Jo is now a user."),
            (
                format!("did=role-same&user={jo_id}"),
                "Jo's role was not changed.",
            ),
            (
                format!("did=link-same&user={kim_id}"),
                "Kim's Jellyfin account was not changed.",
            ),
            (format!("did=user-added&user={jo_id}"), "Jo is added."),
            (
                format!("did=user-removed&user={none}"),
                "The user is removed, with their watchlist.",
            ),
            (
                format!("did=direct-same&user={}", f.alex.id),
                "Nothing was changed: titles added at the debrid service still go on Alex's list.",
            ),
        ];
        for (query, words) in &drawn {
            let (status, body) = f.get(&format!("/ui/users?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(the_notice(&body).1, *words, "{query}");
            assert_wording(&body);
        }
        for query in [
            format!("did=password&user={lee_id}"),
            format!("did=password-cleared&user={jo_id}"),
            format!("did=unlinked&user={kim_id}"),
            format!("did=direct&user={jo_id}"),
            format!("did=direct-same&user={jo_id}"),
            format!("did=user-removed&user={jo_id}"),
            "did=user-removed".to_string(),
            format!("did=user-added&user={none}"),
            format!("did=role&user={none}"),
            format!("did=role-same&user={none}"),
            format!("did=password&user={none}"),
            format!("did=link-same&user={none}"),
            "did=password&user=not-an-id".to_string(),
            format!("did=added&user={jo_id}"),
            format!("did=removed&user={none}"),
            "did=gone".to_string(),
            "did=".to_string(),
            format!("did=Role&user={jo_id}"),
        ] {
            let (_, body) = f.get(&format!("/ui/users?{query}")).await;
            assert!(!body.contains(r#"<p class="notice"#), "{query}: {body}");
        }
    }

    /// Finding 32: an admin who makes themselves a user goes to their own watchlist, which says so;
    /// a watchlist asked to say it to an admin says nothing.
    #[tokio::test]
    async fn an_admin_who_makes_themselves_a_user_is_told_on_their_watchlist() {
        let f = fixture(None).await;
        person(&f.store, "Kim", Role::Admin).await;
        let (_, body) = f.get("/ui/watchlist?did=demoted").await;
        assert!(!body.contains(r#"<p class="notice"#), "{body}");
        let (to, body) = follow(
            &f,
            f.post(&format!("/ui/users/{}/role", f.alex.id), "role=user")
                .await,
        )
        .await;
        assert_eq!(to, "/ui/watchlist?did=demoted");
        assert_eq!(the_notice(&body), (true, "You are now a user.".to_string()));
    }

    /// Whether a user has a password of their own reads "Has one" or "None", so the status cannot
    /// be taken for the "Set password" button beside it.
    #[test]
    fn the_password_column_says_has_one_or_none() {
        let mut u = UserRecord {
            id: "a1a1a1a1a1a1a1a1".into(),
            name: "Jo".into(),
            role: Role::User,
            password_hash: Some("hash".into()),
            jellyfin_user_id: Some("jf-jo".into()),
            jellyfin_username: Some("jo".into()),
            created_at: 1,
            tracking_since: None,
            credentials_version: 0,
        };
        let cell = |u: &UserRecord| {
            let row = user_row(u, u, Some(0), &JellyfinUsers::NotConfigured).into_string();
            let at = row
                .find(r#"action="/ui/users/a1a1a1a1a1a1a1a1/password""#)
                .unwrap();
            let start = row[..at].rfind("<td").unwrap();
            row[start..at].to_string()
        };
        assert_eq!(
            cell(&u),
            r#"<td data-label="Own password">Has one<form class="row" method="post" "#
        );
        // A user with a password of their own and a Jellyfin link can have the password cleared:
        // a row form of its own, with one plain button, that sends `clear`.
        let clear = r#"<form class="row" method="post" action="/ui/users/a1a1a1a1a1a1a1a1/password"><input type="hidden" name="clear" value="1"><button type="submit">Clear password</button></form></td>"#;
        let row = user_row(&u, &u, Some(0), &JellyfinUsers::NotConfigured).into_string();
        assert!(row.contains(clear), "{row}");
        let mut unlinked = u.clone();
        unlinked.jellyfin_user_id = None;
        let row =
            user_row(&unlinked, &unlinked, Some(0), &JellyfinUsers::NotConfigured).into_string();
        assert!(!row.contains("Clear password"), "{row}");
        u.password_hash = None;
        assert_eq!(
            cell(&u),
            r#"<td data-label="Own password"><span class="dim">None</span><form class="row" method="post" "#
        );
    }

    /// Finding 11: under 48 rem the users table is a block for each user (`stack`), in which each
    /// cell but the name and the way to remove names its column, so that each form is labelled
    /// where the table's head is not shown.
    #[tokio::test]
    async fn the_users_table_stacks_into_a_labelled_block_for_each_user() {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        person(&f.store, "Jo", Role::User).await;
        let (_, body) = f.get("/ui/users").await;
        assert!(
            body.contains(r#"<div class="scroll"><table class="list stack"><thead>"#),
            "{body}"
        );
        for label in ["Role", "Own password", "Jellyfin account", "Watchlist"] {
            assert_eq!(
                body.matches(&format!(r#"<td data-label="{label}">"#))
                    .count(),
                2,
                "{label}: {body}"
            );
        }
        assert_eq!(body.matches("<tr><td>").count(), 2, "the names: {body}");
        assert_eq!(body.matches("<td><a href=").count(), 2, "Remove: {body}");
    }

    /// A form that cannot be read says so and leads back to the users page.
    #[tokio::test]
    async fn a_form_that_cannot_be_read_says_so_and_leads_back_to_the_users() {
        let f = fixture(None).await;
        let resp = f.post("/ui/users/add", "name=%FF").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            body.contains(
                r#"The form sent could not be read. <a href="/ui/users">Back to the users.</a>"#
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_jellyfin_column_is_absent_without_jellyfin() {
        let f = fixture(None).await;
        person(&f.store, "Jo", Role::User).await;
        let (_, body) = f.get("/ui/users").await;
        assert!(body.contains("<th>Own password</th>"), "{body}");
        assert!(!body.contains("<th>Jellyfin account</th>"), "{body}");
        assert_wording(&body);
        assert!(!body.contains("/link\""), "{body}");
        assert!(!body.contains("name=\"jellyfin\""), "{body}");

        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        person(&f.store, "Jo", Role::User).await;
        let (_, body) = f.get("/ui/users").await;
        assert!(body.contains("<th>Jellyfin account</th>"), "{body}");
        assert!(body.contains("/link\""), "{body}");
    }

    // Notes ruling 4
    #[tokio::test]
    async fn when_jellyfins_user_list_cannot_be_read_the_page_says_so_and_offers_no_link() {
        let jellyfin = serve_fn(|_| Reply::json(404, "{}")).await;
        let f = fixture(Some(&jellyfin.base)).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let (status, body) = f.get("/ui/users").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Jellyfin could not be read"), "{body}");
        assert!(body.contains("<th>Jellyfin account</th>"), "{body}");
        assert!(!body.contains("/link\""), "{body}");
        assert!(!body.contains("name=\"jellyfin\""), "{body}");
        let resp = f
            .post(&format!("/ui/users/{}/link", jo.id), "jellyfin=jf-jo")
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(f.store.get_user(jo.id.clone()).await.unwrap(), jo);
    }

    #[tokio::test]
    async fn the_designated_user_can_be_changed() {
        let f = fixture(None).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let (_, body) = f.get("/ui/users").await;
        assert!(
            body.contains("<h2>Titles added at the debrid service</h2>"),
            "{body}"
        );
        assert!(
            body.contains(
                "When someone adds a title at the debrid service and it is on no list, DMM puts \
                 it on one user's list. These titles go on Alex's list."
            ),
            "{body}"
        );
        let resp = f
            .post("/ui/users/direct-add", &format!("user={}", jo.id))
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/users?did=direct&user={}", jo.id)
        );
        assert_eq!(
            f.store.ui_setting(DIRECT_ADD_USER).await,
            Some(jo.id.clone())
        );
        let (_, body) = f.get("/ui/users").await;
        assert!(body.contains("These titles go on Jo's list."), "{body}");
        assert!(
            body.contains(&format!("<option value=\"{}\" selected>Jo</option>", jo.id)),
            "{body}"
        );
        // An id that names no user changes nothing.
        for id in ["ffffffffffffffff", "not-a-user"] {
            let resp = f.post("/ui/users/direct-add", &format!("user={id}")).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{id}");
            assert!(body_text(resp)
                .await
                .contains("That user no longer exists."));
            assert_eq!(
                f.store.ui_setting(DIRECT_ADD_USER).await,
                Some(jo.id.clone())
            );
        }
    }

    // Notes ruling 3
    #[tokio::test]
    async fn a_path_whose_user_id_is_not_sixteen_lowercase_hex_characters_is_not_found() {
        let f = fixture(None).await;
        let upper = f.alex.id.to_uppercase();
        for path in [
            format!("/ui/users/{upper}/remove"),
            "/ui/users/0123/remove".to_string(),
            "/ui/users/0123456789abcdefg/remove".to_string(),
            "/ui/users/../remove".to_string(),
            format!("/ui/users/{}/nothing", f.alex.id),
            "/ui/users/".to_string(),
        ] {
            let (status, _) = f.get(&path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
        let resp = f
            .post(&format!("/ui/users/{upper}/role"), "role=user")
            .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        // A well-formed id that names no user.
        let (status, body) = f.get("/ui/users/ffffffffffffffff/remove").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("That user no longer exists."), "{body}");
    }

    // ── the Jellyfin webhook ──────────────────────────────────────────────────

    const SECRET: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

    /// [`fixture`] with Jellyfin, and the webhook secret `SECRET` stored when `secret` is set.
    async fn webhook_fixture(secret: bool) -> (Fixture, crate::test_loopback::Loopback) {
        let jellyfin = fake_jellyfin(false).await;
        let f = fixture(Some(&jellyfin.base)).await;
        if secret {
            f.store
                .set_ui_setting(crate::jellyfin_sync::WEBHOOK_SECRET, SECRET.into())
                .await
                .unwrap();
        }
        (f, jellyfin)
    }

    // Task 22 notes, ruling 8
    #[tokio::test]
    async fn the_users_page_shows_the_admin_the_webhook_url_and_the_notifications_to_tick() {
        let (f, _jellyfin) = webhook_fixture(true).await;
        let req = with_header(get("/ui/users"), "host", "mediabox:8080");
        let resp = f.ui.handle(signed(req, &f.token)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["cache-control"], "no-store");
        let body = body_text(resp).await;
        assert!(
            body.contains(&format!(
                "http://mediabox:8080/ui/api/jellyfin/webhook/{SECRET}"
            )),
            "{body}"
        );
        for text in [
            "Generic destination",
            "User Data Saved",
            "Playback Stop",
            "Jellyfin's Webhook plugin can tell DMM at once when someone plays or marks a title",
            "This address must be one Jellyfin can reach DMM by, with a host name DMM accepts: \
             an IP address, a single-label name, or a name listed in UI_ALLOWED_HOSTS.",
        ] {
            assert!(body.contains(text), "{text}: {body}");
        }
        assert_wording(&body);
        // Behind a TLS proxy, the URL is the https one the browser used.
        let req = with_header(get("/ui/users"), "host", "media.lan");
        let req = with_header(req, "x-forwarded-proto", "https");
        let body = body_text(f.ui.handle(signed(req, &f.token)).await).await;
        assert!(
            body.contains(&format!(
                "https://media.lan/ui/api/jellyfin/webhook/{SECRET}"
            )),
            "{body}"
        );
    }

    // Task 22 notes, ruling 8
    #[tokio::test]
    async fn without_a_secret_the_users_page_says_why_the_webhook_has_no_address_and_what_to_do() {
        let (f, _jellyfin) = webhook_fixture(false).await;
        let (status, body) = f.get("/ui/users").await;
        assert_eq!(status, StatusCode::OK);
        // It says why there is no address, what the admin can do, and what is left when a reload
        // does not help: a damaged secret is logged by the store, and nothing makes a new one.
        assert!(
            body.contains(
                "<p>The webhook has no address, because the secret that first-start setup stored \
                 for it could not be read. Reload this page to read it again. If a reload does \
                 not help, the secret is missing or damaged, and no page here can make a new one; \
                 a damaged one leaves an error in the log. Without the webhook, DMM learns what \
                 was watched at each read of Jellyfin.</p>"
            ),
            "{body}"
        );
        assert!(!body.contains("/ui/api/jellyfin/webhook/"), "{body}");
        assert_wording(&body);
        // A damaged secret, which a reload cannot mend, reads as none.
        f.store
            .put_raw_ui_setting_row(crate::jellyfin_sync::WEBHOOK_SECRET, b"not json");
        let (_, body) = f.get("/ui/users").await;
        assert!(body.contains("If a reload does not help"), "{body}");
        assert!(!body.contains("/ui/api/jellyfin/webhook/"), "{body}");
        // Without Jellyfin there is no webhook to set up, and the page does not mention one.
        let f = fixture(None).await;
        f.store
            .set_ui_setting(crate::jellyfin_sync::WEBHOOK_SECRET, SECRET.into())
            .await
            .unwrap();
        let (_, body) = f.get("/ui/users").await;
        assert!(!body.contains("webhook"), "{body}");
        assert!(!body.contains(SECRET), "{body}");
    }

    // Task 22 notes, "Tests the brief does not list"
    #[tokio::test]
    async fn a_user_who_is_not_an_admin_does_not_see_the_webhook_url() {
        let (f, _jellyfin) = webhook_fixture(true).await;
        let jo = person(&f.store, "Jo", Role::User).await;
        let jo_token = session(&f.store, &jo).await;
        for path in ["/ui/users", "/ui/library", "/ui/watchlist", "/ui/search"] {
            let resp = f.ui.handle(signed(get(path), &jo_token)).await;
            let status = resp.status();
            let body = body_text(resp).await;
            assert!(!body.contains(SECRET), "{path} ({status}): {body}");
            assert!(!body.contains("/ui/api/jellyfin/webhook"), "{path}: {body}");
        }
        let resp = f.ui.handle(signed(get("/ui/users"), &jo_token)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn names_reach_the_users_page_as_text_and_it_speaks_of_the_library() {
        let f = fixture(None).await;
        let odd = person(&f.store, "<b>Jo</b>", Role::User).await;
        for path in [
            "/ui/users".to_string(),
            format!("/ui/users/{}/remove", odd.id),
        ] {
            let (_, body) = f.get(&path).await;
            assert!(
                body.contains("&lt;b&gt;Jo&lt;/b&gt;") && !body.contains("<b>Jo</b>"),
                "{path}: {body}"
            );
            // "Debrid" only in "the debrid service", where titles are added outside DMM.
            let lower = body.to_lowercase().replace("the debrid service", "");
            for word in ["torrent", "debrid", "cached"] {
                assert!(!lower.contains(word), "{word}: {body}");
            }
            assert_wording(&body);
        }
    }

    /// Rule 44 through this page: Jo's watch state was read from another server than the one the
    /// settings record names, and linking her here notes her marks as still to be written there:
    /// the server's report that her film is unplayed does not clear the mark, and the next run of
    /// the writing sends it with its date. Kim's state is in step with this server, and linking her
    /// again to the account she had there notes nothing and gets nothing written.
    #[tokio::test]
    async fn a_link_on_another_server_gets_the_writing_and_a_link_again_on_the_same_gets_none() {
        const SERVER: &str = "bbbb0000bbbb0000bbbb0000bbbb0000";
        const JO: &str = "10000000000000000000000000000001";
        const KIM: &str = "10000000000000000000000000000002";
        let film = |played: bool| {
            serde_json::json!({
                "Id": "f0000000000000000000000000000001", "Type": "Movie",
                "ProviderIds": {"Tmdb": "45745"},
                "UserData": {"Played": played, "PlaybackPositionTicks": 0}
            })
        };
        let jellyfin = serve_fn(move |req| {
            let line = req.lines().next().unwrap_or_default();
            if line.starts_with("GET /Users ") {
                return Reply::json(
                    200,
                    format!(r#"[{{"Name":"jo","Id":"{JO}"}},{{"Name":"kim","Id":"{KIM}"}}]"#),
                );
            }
            if line.starts_with("POST ") {
                return Reply::json(200, "{}");
            }
            let items = if line.contains("includeItemTypes=Series") {
                vec![]
            } else if line.contains(&format!("userId={KIM}")) {
                vec![film(true)]
            } else {
                vec![film(false)]
            };
            let body = serde_json::json!({"Items": items, "TotalRecordCount": items.len()});
            Reply::json(200, body.to_string())
        })
        .await;
        let f = fixture(Some(&jellyfin.base)).await;
        let mut record = crate::settings::Settings::default();
        record.identity.jellyfin_server = Some(SERVER.into());
        crate::settings::save(&f.store, &record).await.unwrap();
        let jo = person(&f.store, "Jo", Role::User).await;
        let mut kim = person(&f.store, "Kim", Role::User).await;
        kim.jellyfin_user_id = Some(KIM.into());
        kim.jellyfin_username = Some("kim".into());
        f.store.put_user(kim.clone()).await.unwrap();
        let played = |at| crate::watch_state::WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: 45745,
            item: crate::watch_state::ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(at),
            },
        };
        f.store
            .merge_reading(
                jo.id.clone(),
                Some("aaaa0000aaaa0000aaaa0000aaaa0000".into()),
                vec![played(500)],
            )
            .await
            .unwrap();
        f.store
            .merge_reading(kim.id.clone(), Some(SERVER.into()), vec![played(600)])
            .await
            .unwrap();

        let resp = f
            .post(
                &format!("/ui/users/{}/link", jo.id),
                &format!("jellyfin={JO}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        for form in ["jellyfin=".to_string(), format!("jellyfin={KIM}")] {
            let resp = f.post(&format!("/ui/users/{}/link", kim.id), &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{form}");
        }
        let state = |id: String| async {
            let w = f
                .store
                .get_watch(id, MediaType::Movie, 45745)
                .await
                .unwrap();
            (w.items[0].played, w.is_unwritten(0, 0))
        };
        assert_eq!(
            state(jo.id.clone()).await,
            (true, true),
            "Jo's mark stays, to be written"
        );
        assert_eq!(state(kim.id.clone()).await, (true, false));

        let client = f.app.jellyfin_client.get().unwrap();
        let held = f.app.jellyfin_gate.run().await;
        let run = crate::jellyfin_sync::sync_all(&f.store, &client, &held, 9000).await;
        drop(held);
        assert_eq!(run.written, 1);
        let writes: Vec<String> = jellyfin
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !r.starts_with("GET "))
            .cloned()
            .collect();
        assert_eq!(writes.len(), 1, "{writes:#?}");
        assert!(writes[0].starts_with(&format!(
            "POST /UserItems/f0000000000000000000000000000001/UserData?userId={JO} "
        )));
        let body: serde_json::Value =
            serde_json::from_str(writes[0].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"Played": true, "LastPlayedDate": "1970-01-01T00:08:20Z"})
        );
        assert_eq!(state(jo.id).await, (true, false));
    }

    /// Decision 3 on this page: on a deployment that never moved, adding a linked user and linking
    /// one whose stored marks have no server recorded send Jellyfin nothing but GET requests, and
    /// note no mark as unwritten; nor does the next run of the sync, which would write any.
    #[tokio::test]
    async fn an_add_and_a_link_on_a_deployment_that_never_moved_send_only_get_requests() {
        const SERVER: &str = "aaaa0000aaaa0000aaaa0000aaaa0000";
        const JO: &str = "10000000000000000000000000000001";
        const KIM: &str = "10000000000000000000000000000002";
        let jellyfin = serve_fn(move |req| {
            let line = req.lines().next().unwrap_or_default();
            if line.starts_with("GET /Users ") {
                return Reply::json(
                    200,
                    format!(r#"[{{"Name":"jo","Id":"{JO}"}},{{"Name":"kim","Id":"{KIM}"}}]"#),
                );
            }
            if line.starts_with("POST ") {
                return Reply::json(200, "{}");
            }
            let items = if line.contains("includeItemTypes=Series") {
                vec![]
            } else {
                vec![serde_json::json!({
                    "Id": "f0000000000000000000000000000001", "Type": "Movie",
                    "ProviderIds": {"Tmdb": "45745"},
                    "UserData": {"Played": false, "PlaybackPositionTicks": 0}
                })]
            };
            let body = serde_json::json!({"Items": items, "TotalRecordCount": items.len()});
            Reply::json(200, body.to_string())
        })
        .await;
        let f = fixture(Some(&jellyfin.base)).await;
        let mut record = crate::settings::Settings::default();
        record.identity.jellyfin_server = Some(SERVER.into());
        crate::settings::save(&f.store, &record).await.unwrap();
        let kim = person(&f.store, "Kim", Role::User).await;
        let played = |tmdb_id| crate::watch_state::WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id,
            item: crate::watch_state::ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(600),
            },
        };
        f.store
            .merge_watch(kim.id.clone(), vec![played(45745), played(7)])
            .await
            .unwrap();

        let resp = f
            .post(
                "/ui/users/add",
                &format!("name=Jo&role=user&password=password1&jellyfin={JO}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let resp = f
            .post(
                &format!("/ui/users/{}/link", kim.id),
                &format!("jellyfin={KIM}"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let client = f.app.jellyfin_client.get().unwrap();
        let held = f.app.jellyfin_gate.run().await;
        let run = crate::jellyfin_sync::sync_all(&f.store, &client, &held, 9000).await;
        drop(held);

        assert_eq!(run.written, 0);
        let requests = jellyfin.requests.lock().unwrap().clone();
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:#?}"
        );
        let rows = f.store.all_watch().await;
        assert!(!rows.is_empty());
        for (user, _, id, w) in rows {
            assert!(w.unwritten.is_empty(), "{user} {id}");
        }
    }
}
