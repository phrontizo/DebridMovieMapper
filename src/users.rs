//! User and session records, and the rules for adding, removing, linking and changing users.
//!
//! The `Store` persists the records; the functions here check the rules first.
//! A password, a hash or a token never appears in an error or a log line.

use crate::auth::{hash_password, random_hex, MIN_PASSWORD_CHARS};
use crate::error::AppError;
use crate::jellyfin_client::{JellyfinClient, JellyfinUser};
use crate::jellyfin_sync::{stored_state_of, updates_for};
use crate::store::Store;
use crate::vfs::MediaType;
use crate::watch_state::TitleWatch;
use crate::watchlist::{self, ListChange};
use tracing::warn;

// `Role`, `UserRecord` and `SessionRecord` are stored as JSON rows (the `users` and `sessions`
// tables). A new enum variant, or a new field without `#[serde(default)]`, needs a schema version
// step (`store::SCHEMA_VERSION`): an earlier build cannot read a row holding a variant it does not
// know, and the build that adds a required field cannot read the rows written before it.

/// What a user may do in the web UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Role {
    Admin,
    User,
}

/// A person with an account in the web UI (the `users` table value; key = `id`).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UserRecord {
    /// 16 hex characters, generated.
    pub id: String,
    pub name: String,
    pub role: Role,
    /// Argon2id PHC string.
    pub password_hash: Option<String>,
    pub jellyfin_user_id: Option<String>,
    pub jellyfin_username: Option<String>,
    pub created_at: u64,
    /// When watch tracking began for this user.
    pub tracking_since: Option<u64>,
    /// Raised by every change of the user's credentials: a password set or cleared, a Jellyfin
    /// link removed or moved to another account. A session carries the version it was opened
    /// under, and one that no longer matches is no session. 0 for a record from a build that did
    /// not store it.
    #[serde(default)]
    pub credentials_version: u64,
}

// Manual `Debug` redacting the password hash, set or not, so a stray `{user:?}` never leaks it
// (and never reveals whether one exists), as `TraktTokens` does for its tokens.
impl std::fmt::Debug for UserRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("role", &self.role)
            .field("password_hash", &"<redacted>")
            .field("jellyfin_user_id", &self.jellyfin_user_id)
            .field("jellyfin_username", &self.jellyfin_username)
            .field("created_at", &self.created_at)
            .field("tracking_since", &self.tracking_since)
            .field("credentials_version", &self.credentials_version)
            .finish()
    }
}

/// A logged-in browser session (the `sessions` table value; key = the session token).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionRecord {
    pub user_id: String,
    pub expires_at: u64,
    /// The user's `credentials_version` when the session was opened: sign-in copies it from the
    /// user record it verified the password against. 0 for a session from a build that did not
    /// store it.
    #[serde(default)]
    pub credentials_version: u64,
}

/// Why a user change was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum UserError {
    NameInvalid,
    NameTaken,
    PasswordTooShort,
    /// The user would have neither a password nor a Jellyfin link.
    NeedsCredential,
    JellyfinAccountTaken,
    /// The change would leave no admin.
    LastAdmin,
    /// The change would leave no admin with a local password.
    AdminNeedsLocalPassword,
    NotFound,
    /// The user's row is there and could not be read (it does not decode, or the read failed), so
    /// nothing was changed. Not taken for a user who is gone.
    Unreadable,
    /// Jellyfin could not be read for a link's first reading, so the link was not made.
    JellyfinUnreadable,
    /// The user was changed by another request while a link read Jellyfin, so the link was not
    /// made.
    ChangedMeanwhile,
    /// The store failed; carries the store error's text only.
    Store(String),
}

impl From<AppError> for UserError {
    fn from(e: AppError) -> Self {
        UserError::Store(e.to_string())
    }
}

pub struct NewUser {
    pub name: String,
    pub role: Role,
    pub password: Option<String>,
    /// The Jellyfin user id and username.
    pub jellyfin: Option<(String, String)>,
}

// User changes read, check and write; this keeps two of them from interleaving.
static USER_CHANGES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The lock every user change here holds, for a change made elsewhere that must not interleave
/// with one. A list add holds it while it reads the user's watch state and writes the entry, so a
/// Jellyfin link ([`link_jellyfin_with_reading`]), which judges the entries and writes the reading
/// under it, falls wholly before or wholly after the add. No holder makes a Jellyfin request while
/// it holds the lock.
pub(crate) async fn user_changes_guard() -> tokio::sync::MutexGuard<'static, ()> {
    USER_CHANGES.lock().await
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Whether some admin other than `except` has a local password.
fn another_admin_has_password(users: &[UserRecord], except: &str) -> bool {
    users
        .iter()
        .any(|u| u.id != except && u.role == Role::Admin && u.password_hash.is_some())
}

fn check_password_length(password: &str) -> Result<(), UserError> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(UserError::PasswordTooShort);
    }
    Ok(())
}

/// Hashing is slow, so it runs off the async worker threads.
async fn hash_off_thread(password: String) -> Result<String, UserError> {
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|_| UserError::Store("password hashing did not finish".into()))?
        .map_err(UserError::from)
}

/// The user `id`, for a change to them: [`UserError::NotFound`] when there is no such row, and
/// [`UserError::Unreadable`] when the row is there and cannot be read, which is logged at warn by
/// the user's id alone (`Store::try_get_user` names nothing else of the row). The list routes read
/// the user an admin names through it too.
pub(crate) async fn find(store: &Store, id: &str) -> Result<UserRecord, UserError> {
    match store.try_get_user(id.to_string()).await {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(UserError::NotFound),
        Err(e) => {
            warn!("The record of user {id} could not be read, so it was not changed: {e}");
            Err(UserError::Unreadable)
        }
    }
}

/// Each user as `validate_new` compares them: the name and the link as (Jellyfin id, Jellyfin user
/// name). `except` is left out.
fn names_and_links(users: &[UserRecord], except: &str) -> Vec<(String, Option<(String, String)>)> {
    users
        .iter()
        .filter(|u| u.id != except)
        .map(|u| {
            let link = match (&u.jellyfin_user_id, &u.jellyfin_username) {
                (Some(id), Some(name)) => Some((id.clone(), name.clone())),
                (Some(id), None) => Some((id.clone(), String::new())),
                (None, _) => None,
            };
            (u.name.clone(), link)
        })
        .collect()
}

/// The rules of add_user as a pure check against the users that already exist: each is its name
/// and its link as (Jellyfin id, Jellyfin user name).
///
/// In order: the name is 1 to 40 characters once trimmed; there is a password or a link; a
/// password has at least [`MIN_PASSWORD_CHARS`] characters. Then, against every existing user:
/// the name is not their name; the name is not their Jellyfin user name, and the new link's user
/// name is not their name (`NameTaken`, because sign-in looks a typed name up as a name first and
/// as a Jellyfin user name second); the new link's id and user name are not linked to them
/// (`JellyfinAccountTaken`). Names compare without regard to case or surrounding spaces. A user's
/// own name may be their own Jellyfin user name.
pub fn validate_new(
    existing: &[(String, Option<(String, String)>)],
    new: &NewUser,
) -> Result<(), UserError> {
    let name = new.name.trim();
    if name.is_empty() || name.chars().count() > 40 {
        return Err(UserError::NameInvalid);
    }
    if new.password.is_none() && new.jellyfin.is_none() {
        return Err(UserError::NeedsCredential);
    }
    if let Some(pw) = &new.password {
        check_password_length(pw)?;
    }
    if existing.iter().any(|(other, _)| same_name(other, name)) {
        return Err(UserError::NameTaken);
    }
    let new_link_name = new.jellyfin.as_ref().map(|(_, n)| n.as_str());
    for (other, link) in existing {
        let their_link_name = link.as_ref().map(|(_, n)| n.as_str());
        if their_link_name.is_some_and(|n| same_name(n, name))
            || new_link_name.is_some_and(|n| same_name(n, other))
        {
            return Err(UserError::NameTaken);
        }
    }
    if let Some((new_id, new_name)) = &new.jellyfin {
        let taken = existing
            .iter()
            .filter_map(|(_, link)| link.as_ref())
            .any(|(id, n)| id == new_id || (!n.trim().is_empty() && same_name(n, new_name)));
        if taken {
            return Err(UserError::JellyfinAccountTaken);
        }
    }
    Ok(())
}

pub async fn add_user(store: &Store, new: NewUser, now: u64) -> Result<UserRecord, UserError> {
    let _guard = USER_CHANGES.lock().await;
    let users = store.all_users().await;
    validate_new(&names_and_links(&users, ""), &new)?;
    let name = new.name.trim().to_string();
    if new.role == Role::Admin && new.password.is_none() && !another_admin_has_password(&users, "")
    {
        return Err(UserError::AdminNeedsLocalPassword);
    }
    let password_hash = match new.password {
        Some(pw) => Some(hash_off_thread(pw).await?),
        None => None,
    };
    let (jellyfin_user_id, jellyfin_username) = match new.jellyfin {
        Some((i, n)) => (Some(i), Some(n)),
        None => (None, None),
    };
    let user = UserRecord {
        id: random_hex(8),
        name,
        role: new.role,
        password_hash,
        tracking_since: jellyfin_user_id.as_ref().map(|_| now),
        jellyfin_user_id,
        jellyfin_username,
        created_at: now,
        credentials_version: 0,
    };
    store.put_user(user.clone()).await?;
    Ok(user)
}

/// Remove a user; returns the titles in the library that started leaving and the listed ones the
/// library does not hold, which are no longer fetched (see `Store::remove_user`).
pub async fn remove_user(
    store: &Store,
    id: &str,
    now: u64,
) -> Result<crate::store::RemovalPreview, UserError> {
    let _guard = USER_CHANGES.lock().await;
    let user = find(store, id).await?;
    if user.role == Role::Admin && user.password_hash.is_some() {
        let users = store.all_users().await;
        if !another_admin_has_password(&users, id) {
            return Err(last_admin_refusal(&users, id));
        }
    }
    Ok(store.remove_user(id.to_string(), now).await?)
}

/// Why removing or demoting admin `id`, the last admin with a local password, is refused: they
/// are the last admin, or other admins exist but none of them has a password of their own.
fn last_admin_refusal(users: &[UserRecord], id: &str) -> UserError {
    if users.iter().any(|u| u.id != id && u.role == Role::Admin) {
        UserError::AdminNeedsLocalPassword
    } else {
        UserError::LastAdmin
    }
}

/// Set a password, or clear it with `None` (the user then needs a Jellyfin link).
pub async fn set_password(
    store: &Store,
    id: &str,
    password: Option<&str>,
) -> Result<(), UserError> {
    if let Some(pw) = password {
        check_password_length(pw)?;
    }
    let _guard = USER_CHANGES.lock().await;
    let mut user = find(store, id).await?;
    match password {
        Some(pw) => user.password_hash = Some(hash_off_thread(pw.to_string()).await?),
        None => {
            if user.role == Role::Admin && !another_admin_has_password(&store.all_users().await, id)
            {
                return Err(UserError::AdminNeedsLocalPassword);
            }
            if user.jellyfin_user_id.is_none() {
                return Err(UserError::NeedsCredential);
            }
            user.password_hash = None;
        }
    }
    raise_credentials_version(&mut user);
    store.put_user(user).await?;
    Ok(())
}

/// Give the user `id` the role `role`, and give back the role it replaced, read under the lock the
/// role is set under, so a caller can tell a change from none. Demoting the last admin with a
/// password is refused.
pub async fn set_role(store: &Store, id: &str, role: Role) -> Result<Role, UserError> {
    let _guard = USER_CHANGES.lock().await;
    let mut user = find(store, id).await?;
    if user.role == Role::Admin && role == Role::User && user.password_hash.is_some() {
        let users = store.all_users().await;
        if !another_admin_has_password(&users, id) {
            return Err(last_admin_refusal(&users, id));
        }
    }
    let replaced = std::mem::replace(&mut user.role, role);
    store.put_user(user).await?;
    Ok(replaced)
}

/// The checks a link makes: the user as they would be with `link`, against everyone else.
async fn check_link(
    store: &Store,
    user: &UserRecord,
    link: &(String, String),
) -> Result<(), UserError> {
    let linked = NewUser {
        name: user.name.clone(),
        role: user.role,
        password: None,
        jellyfin: Some(link.clone()),
    };
    validate_new(
        &names_and_links(&store.all_users().await, &user.id),
        &linked,
    )
}

/// Link or unlink a Jellyfin account. Linking starts watch tracking at `now` if it had not started.
/// It takes no reading; [`link_jellyfin_with_reading`] links a user with the account's reading.
pub async fn link_jellyfin(
    store: &Store,
    id: &str,
    jellyfin: Option<(String, String)>,
    now: u64,
) -> Result<(), UserError> {
    let _guard = USER_CHANGES.lock().await;
    let mut user = find(store, id).await?;
    match jellyfin {
        Some((jf_id, jf_name)) => {
            check_link(store, &user, &(jf_id.clone(), jf_name.clone())).await?;
            if link_moves(&user, Some(&jf_id)) {
                raise_credentials_version(&mut user);
            }
            user.jellyfin_user_id = Some(jf_id);
            user.jellyfin_username = Some(jf_name);
            user.tracking_since.get_or_insert(now);
        }
        None => {
            if user.password_hash.is_none() {
                return Err(UserError::NeedsCredential);
            }
            if link_moves(&user, None) {
                raise_credentials_version(&mut user);
            }
            user.jellyfin_user_id = None;
            user.jellyfin_username = None;
        }
    }
    store.put_user(user).await?;
    Ok(())
}

/// `RESET_PASSWORD_USER` and `RESET_PASSWORD`, applied at start-up after the store opens and
/// before the UI answers: a way back from a lost admin password. `name` is looked up as sign-in
/// looks a typed name up (`auth::find_user`), and must be an admin's. The password is set with
/// [`set_password`], so the length rule holds, it is hashed as any other, and the credentials
/// version rises, which ends that admin's sessions; their session rows are then removed.
///
/// Every outcome is logged at warn and none stops the service: the success (set again on every
/// start while the settings are there), a name no user has (with the admins' names), a user who
/// is not an admin, a password that is too short, a store failure, and setup not yet finished
/// (there are no users then). Nothing here logs the password, or `name` as it was given: with the
/// two settings swapped `name` is the password, so a line that names a user gives the stored name.
pub async fn reset_password_from_settings(store: &Store, name: &str, password: &str) {
    if store.setup_finished_at().await.is_none() {
        warn!(
            "RESET_PASSWORD_USER and RESET_PASSWORD are set, but first-start setup is not \
             finished, so there are no users yet; no password was changed"
        );
        return;
    }
    let users = store.all_users().await;
    let mut admins: Vec<&str> = users
        .iter()
        .filter(|u| u.role == Role::Admin)
        .map(|u| u.name.as_str())
        .collect();
    admins.sort_unstable_by_key(|n| n.to_lowercase());
    let admins = if admins.is_empty() {
        "There is no admin.".to_string()
    } else {
        format!("The admins are {}.", admins.join(", "))
    };
    let Some(user) = crate::auth::find_user(users.clone(), name) else {
        // `name` stays out of the line: with the two settings swapped it is the new password.
        warn!(
            "RESET_PASSWORD_USER does not name a user, so nobody's password was changed. Its \
             value is not logged, in case it holds a password. {admins}"
        );
        return;
    };
    if user.role != Role::Admin {
        warn!(
            "{} is not an admin, and RESET_PASSWORD sets only an admin's password, so nothing was \
             changed. {admins}",
            user.name
        );
        return;
    }
    match set_password(store, &user.id, Some(password)).await {
        Ok(()) => {
            if let Err(e) = store.remove_sessions_of(user.id.clone(), None).await {
                warn!(
                    "The session rows of admin {} were not removed after RESET_PASSWORD, though \
                     those sessions no longer sign in: {e}",
                    user.name
                );
            }
            warn!(
                "The password of admin {} was set from RESET_PASSWORD. Remove RESET_PASSWORD_USER \
                 and RESET_PASSWORD from the environment and restart.",
                user.name
            );
        }
        Err(UserError::PasswordTooShort) => warn!(
            "RESET_PASSWORD has fewer than {MIN_PASSWORD_CHARS} characters, so the password of \
             admin {} was not changed",
            user.name
        ),
        Err(e) => warn!(
            "The password of admin {} could not be set from RESET_PASSWORD: {e:?}",
            user.name
        ),
    }
}

/// Count one more change of `user`'s credentials, which ends every session opened before it
/// (`UserRecord::credentials_version`).
fn raise_credentials_version(user: &mut UserRecord) {
    user.credentials_version = user.credentials_version.saturating_add(1);
}

/// Whether linking `user` to `to` (none to unlink) removes their Jellyfin link or moves it to
/// another account: a change of credentials. A first link is not one, and neither is the account
/// they already have.
fn link_moves(user: &UserRecord, to: Option<&str>) -> bool {
    user.jellyfin_user_id
        .as_deref()
        .is_some_and(|current| to.is_none_or(|to| !crate::jellyfin_client::same_id(current, to)))
}

/// Store `link`'s Jellyfin user name for a user already linked to that account, when Jellyfin's
/// name for it has changed: sign-in through Jellyfin looks the stored name up. It holds the lock
/// every user change holds and makes the checks a link makes (`check_link`), so the new name may not
/// be another user's name. It takes no reading, leaves `tracking_since` as it is and ends no
/// session. A user no longer linked to that account, or whose stored name already matches, changes
/// nothing. Returns whether it wrote.
pub async fn refresh_jellyfin_name(
    store: &Store,
    id: &str,
    link: (String, String),
) -> Result<bool, UserError> {
    let _guard = USER_CHANGES.lock().await;
    let mut user = find(store, id).await?;
    if user.jellyfin_user_id.as_deref() != Some(link.0.as_str())
        || user.jellyfin_username.as_deref() == Some(link.1.as_str())
    {
        return Ok(false);
    }
    check_link(store, &user, &link).await?;
    user.jellyfin_username = Some(link.1);
    store.put_user(user).await?;
    Ok(true)
}

/// Who a move to another Jellyfin server links again and who it leaves unlinked (rule 37), by
/// their names in the service, each list sorted without regard to case; the user records as the
/// move writes them (`Store::begin_server_move`): every user who had a link, with it made again or
/// removed; and the credentials version each of those records had as it was read, by user id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relinked {
    pub linked: Vec<String>,
    pub unlinked: Vec<String>,
    pub(crate) records: Vec<UserRecord>,
    pub(crate) before: std::collections::HashMap<String, u64>,
}

/// Rule 37: make each user's Jellyfin link again on the new server, whose accounts are
/// `jellyfin_users`, by the Jellyfin user name the user record holds, the names compared as user
/// names are (without regard to case or surrounding spaces). A user whose name exactly one account
/// answers to, and whom no other user's name leads to that account, is linked to it under the name
/// the new server gives it, and tracked from `now`, as a link through the users page is. Any other
/// user who had a link, one with no user name stored included, is left unlinked, for an admin to
/// link on the users page; so two users never end up linked to one account. Either way the link
/// moved or went, so the credentials version rises and the user's sessions end. A user with no link
/// is not touched. It reads the users and writes nothing: the move writes the records it returns in
/// its own transaction, holding the lock every user change holds. A read that fails is the error.
pub async fn relink_by_name(
    store: &Store,
    jellyfin_users: &[JellyfinUser],
    now: u64,
) -> Result<Relinked, AppError> {
    let users = store.try_all_users().await?;
    let account_of = |user: &UserRecord| -> Option<&JellyfinUser> {
        let name = user
            .jellyfin_username
            .as_deref()
            .filter(|n| !n.trim().is_empty())?;
        let mut answering = jellyfin_users.iter().filter(|a| same_name(&a.name, name));
        let one = answering.next()?;
        answering.next().is_none().then_some(one)
    };
    let chosen: Vec<(&UserRecord, Option<&JellyfinUser>)> = users
        .iter()
        .filter(|u| u.jellyfin_user_id.is_some())
        .map(|u| (u, account_of(u)))
        .collect();
    let mut chosen_by = std::collections::HashMap::<&str, usize>::new();
    for account in chosen.iter().filter_map(|(_, a)| *a) {
        *chosen_by.entry(account.id.as_str()).or_default() += 1;
    }
    let mut relinked = Relinked {
        linked: Vec::new(),
        unlinked: Vec::new(),
        records: Vec::new(),
        before: std::collections::HashMap::new(),
    };
    for (user, account) in chosen {
        relinked
            .before
            .insert(user.id.clone(), user.credentials_version);
        let mut record = user.clone();
        match account.filter(|a| chosen_by[a.id.as_str()] == 1) {
            Some(account) => {
                if link_moves(&record, Some(&account.id)) {
                    raise_credentials_version(&mut record);
                }
                record.jellyfin_user_id = Some(account.id.clone());
                record.jellyfin_username = Some(account.name.clone());
                record.tracking_since = Some(now);
                relinked.linked.push(record.name.clone());
            }
            None => {
                raise_credentials_version(&mut record);
                record.jellyfin_user_id = None;
                record.jellyfin_username = None;
                relinked.unlinked.push(record.name.clone());
            }
        }
        relinked.records.push(record);
    }
    relinked.linked.sort_by_key(|n| n.to_lowercase());
    relinked.unlinked.sort_by_key(|n| n.to_lowercase());
    Ok(relinked)
}

/// What a link's reading did: how many watch items it wrote, how many entries on the user's list
/// came off because the reading showed their titles finished, and how many of those titles then
/// started leaving the library because nobody else lists them.
#[derive(Debug, PartialEq, Eq)]
pub struct LinkReading {
    pub items: usize,
    pub finished: usize,
    pub leaving: usize,
}

/// Whether `watch`, the state the user will have once a link's reading is stored, shows the title
/// finished for an entry with no `counts_from`: [`watchlist::probably_finished`], which is
/// `movie_finished` with no time for a movie, whenever the play was made, and
/// `show_probably_finished` with the title record for a show. A show the estimate cannot judge is
/// left to the episode monitor. The "Finished titles" screen judges by it too
/// (`watchlist::offered_as_finished`).
pub(crate) fn finished_by_history(
    watch: Option<&TitleWatch>,
    media_type: &MediaType,
    record: Option<&crate::titles::TitleRecord>,
) -> bool {
    watchlist::probably_finished(watch, media_type, record)
}

/// Link a user to a Jellyfin account, taking the account's reading of their watch state as part
/// of the link. The reading is the truth: an entry on the user's list whose title it shows
/// finished comes off as finished.
///
/// In order:
/// 1. The user is read, and the checks [`link_jellyfin`] makes for a link are made, holding no
///    lock. A user with no row is [`UserError::NotFound`], and one whose row is there and cannot
///    be read is [`UserError::Unreadable`] (`find`). When the read or a check fails, Jellyfin is
///    not asked and nothing is written.
/// 2. Jellyfin's items for the account, holding no lock, so a slow Jellyfin holds up no other user
///    change, list add or sync. When the read fails it returns [`UserError::JellyfinUnreadable`] and
///    writes nothing.
/// 3. Then, holding the lock every user change holds, the user is read again: one removed
///    meanwhile is [`UserError::NotFound`], one whose row can no longer be read
///    [`UserError::Unreadable`], and one changed meanwhile [`UserError::ChangedMeanwhile`], and the
///    checks of step 1 are made again. Each writes nothing.
/// 4. The items become updates against the user's stored state
///    ([`crate::jellyfin_sync::updates_for`]). A report with no date of a state the store does
///    not hold for that item is stored with no time, one of the stored state keeps the stored
///    time, and any time at or after `now` is lowered to `now - 1`.
/// 5. Every entry of the user with no `counts_from` that is not kept forever is judged against
///    the state the user will then have ([`finished_by_history`]); one whose title it shows
///    finished leaves through a `ListChange::RemoveFinished`. An entry with a `counts_from` is left
///    to the normal rules, which count only the plays since then. When the stored watch state of
///    an entry the reading does not cover cannot be read ([`Store::try_get_watch`]), it fails and
///    writes nothing.
/// 6. One store transaction ([`Store::commit_link`]) writes the removals with their left records
///    and leaving times, the watch state, and the user record with the link and
///    `tracking_since = now`, so nothing in the reading counts as the user starting a title. A
///    failed write leaves all of them as they were.
pub async fn link_jellyfin_with_reading(
    store: &Store,
    jellyfin: &JellyfinClient,
    id: &str,
    link: (String, String),
    now: u64,
) -> Result<LinkReading, UserError> {
    let first = find(store, id).await?;
    check_link(store, &first, &link).await?;
    let items = match jellyfin.user_items(&link.0).await {
        Ok(items) => items,
        Err(e) => {
            warn!("Jellyfin could not be read to link user {id}, so they were not linked: {e}");
            return Err(UserError::JellyfinUnreadable);
        }
    };

    let _guard = USER_CHANGES.lock().await;
    let user = find(store, id).await?;
    if user != first {
        return Err(UserError::ChangedMeanwhile);
    }
    check_link(store, &user, &link).await?;

    let before_link = now.saturating_sub(1);
    let mount = jellyfin.mount_path();
    // The server the reading is from: the user's stored state is reckoned against it (rule 44).
    let server = crate::settings::load(store)
        .await?
        .and_then(|s| s.identity.jellyfin_server);
    // The stored state of each title the reading covers, and that state once the updates apply.
    let stored = stored_state_of(store, &user.id, &items, mount).await;
    let mut updates = updates_for(&items, mount, &stored, None);
    let mut after = stored;
    if let Some(server) = &server {
        for watch in after.values_mut() {
            watch.reckon_against(server);
        }
    }
    for u in &mut updates {
        if u.item.last_played_at.is_some_and(|at| at >= now) {
            u.item.last_played_at = Some(before_link);
        }
        after
            .entry((u.media_type.clone(), u.tmdb_id))
            .or_default()
            .take_report(u.item.clone());
    }

    let lists = store.list_snapshot().await?;
    let mut removals = Vec::new();
    for entry in lists
        .entries
        .iter()
        .filter(|e| e.user_id == user.id && e.counts_from.is_none() && !e.keep_forever)
    {
        let title = (entry.media_type.clone(), entry.tmdb_id);
        // An unread state taken for none would make a finished title look unwatched.
        let watch = match after.get(&title) {
            Some(w) => Some(w.clone()),
            None => {
                store
                    .try_get_watch(user.id.clone(), title.0.clone(), title.1)
                    .await?
            }
        };
        let record = match title.0 {
            MediaType::Show => store.get_title(MediaType::Show, title.1).await,
            MediaType::Movie => None,
        };
        if finished_by_history(watch.as_ref(), &title.0, record.as_ref()) {
            removals.push(ListChange::RemoveFinished {
                user_id: user.id.clone(),
                media_type: title.0,
                tmdb_id: title.1,
                added_at: entry.added_at,
                counts_from: None,
            });
        }
    }

    let items = updates.len();
    let mut linked = user.clone();
    let (jellyfin_id, jellyfin_name) = link;
    if link_moves(&linked, Some(&jellyfin_id)) {
        raise_credentials_version(&mut linked);
    }
    linked.jellyfin_user_id = Some(jellyfin_id);
    linked.jellyfin_username = Some(jellyfin_name);
    linked.tracking_since = Some(now);
    let commit = crate::store::LinkCommit {
        expected: user,
        user: linked,
        removals,
        updates,
        server,
        now,
    };
    match store.commit_link(commit).await? {
        Some(done) => Ok(LinkReading {
            items,
            finished: done.finished,
            leaving: done.leaving,
        }),
        None => Err(UserError::ChangedMeanwhile),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn user(hash: Option<&str>) -> UserRecord {
        UserRecord {
            id: "a1b2c3d4e5f60718".into(),
            name: "Sam".into(),
            role: Role::User,
            password_hash: hash.map(str::to_string),
            jellyfin_user_id: None,
            jellyfin_username: None,
            created_at: 1,
            tracking_since: None,
            credentials_version: 0,
        }
    }

    #[test]
    fn debug_redacts_the_password_hash_whether_or_not_one_is_set() {
        let with = format!("{:?}", user(Some("$argon2id$secret")));
        let without = format!("{:?}", user(None));
        assert!(!with.contains("argon2id") && !with.contains("secret"));
        assert!(with.contains("<redacted>") && without.contains("<redacted>"));
    }

    fn new_user(name: &str, pw: Option<&str>) -> NewUser {
        NewUser {
            name: name.into(),
            role: Role::User,
            password: pw.map(Into::into),
            jellyfin: None,
        }
    }

    fn new_admin(name: &str, pw: Option<&str>, jf: Option<(&str, &str)>) -> NewUser {
        NewUser {
            name: name.into(),
            role: Role::Admin,
            password: pw.map(Into::into),
            jellyfin: jf.map(|(i, n)| (i.into(), n.into())),
        }
    }

    #[tokio::test]
    async fn the_rules_for_adding_a_user() {
        let st = Store::in_memory();
        let new = new_user;
        assert_eq!(
            add_user(&st, new("  ", Some("password1")), 1)
                .await
                .unwrap_err(),
            UserError::NameInvalid
        );
        assert_eq!(
            add_user(&st, new("Sam", None), 1).await.unwrap_err(),
            UserError::NeedsCredential
        );
        assert_eq!(
            add_user(&st, new("Sam", Some("short")), 1)
                .await
                .unwrap_err(),
            UserError::PasswordTooShort
        );
        let sam = add_user(&st, new("Sam", Some("password1")), 1)
            .await
            .unwrap();
        assert_eq!(sam.id.len(), 16);
        assert!(sam
            .id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        assert_eq!(
            add_user(&st, new("sam", Some("password1")), 1)
                .await
                .unwrap_err(),
            UserError::NameTaken
        );
    }

    #[tokio::test]
    async fn names_are_trimmed_for_comparison_and_limited_to_forty_characters() {
        let st = Store::in_memory();
        let sam = add_user(&st, new_user("  Sam  ", Some("password1")), 1)
            .await
            .unwrap();
        assert_eq!(sam.name, "Sam");
        assert_eq!(
            add_user(&st, new_user(&"x".repeat(41), Some("password1")), 1)
                .await
                .unwrap_err(),
            UserError::NameInvalid
        );
        add_user(&st, new_user(&"x".repeat(40), Some("password1")), 1)
            .await
            .unwrap();
        assert!(verify_stored(&st, &sam.id, "password1").await);
    }

    async fn verify_stored(st: &Store, id: &str, pw: &str) -> bool {
        let hash = st.get_user(id.into()).await.unwrap().password_hash.unwrap();
        crate::auth::verify_password(pw, &hash)
    }

    #[tokio::test]
    async fn a_jellyfin_only_user_has_tracking_from_creation_and_no_hash() {
        let st = Store::in_memory();
        let mut n = new_user("Jo", None);
        n.jellyfin = Some(("jf9".into(), "jo".into()));
        let jo = add_user(&st, n, 7).await.unwrap();
        assert_eq!(jo.password_hash, None);
        assert_eq!(jo.tracking_since, Some(7));
        assert_eq!(jo.jellyfin_user_id.as_deref(), Some("jf9"));
    }

    // ── RESET_PASSWORD_USER and RESET_PASSWORD ───────────────────────────────

    const RESET_PW: &str = "n3w-secret-pass";

    /// A store after setup with two admins, Sam and Kim, each with a password, and a user, Jo.
    async fn reset_store() -> (Store, UserRecord, UserRecord) {
        let st = Store::in_memory();
        crate::tasks::test_support::finish_setup(&st).await;
        let sam = add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        add_user(&st, new_admin("Kim", Some("password2"), None), 1)
            .await
            .unwrap();
        let jo = add_user(&st, new_user("Jo", Some("password3")), 1)
            .await
            .unwrap();
        (st, sam, jo)
    }

    /// What a reset logs at warn, after checking it never holds the new password.
    async fn reset_logs(st: &Store, name: &str, password: &str) -> String {
        let ((), logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            reset_password_from_settings(st, name, password),
        )
        .await;
        assert!(!logs.contains(RESET_PW), "{logs}");
        logs
    }

    #[tokio::test]
    async fn a_reset_sets_the_named_admins_password_and_says_to_remove_the_settings() {
        let (st, sam, _) = reset_store().await;
        let logs = reset_logs(&st, " sam ", RESET_PW).await;
        assert!(
            logs.contains(
                "The password of admin Sam was set from RESET_PASSWORD. Remove RESET_PASSWORD_USER \
                 and RESET_PASSWORD from the environment and restart."
            ),
            "{logs}"
        );
        let reset = st.get_user(sam.id.clone()).await.unwrap();
        assert!(crate::auth::verify_password(
            RESET_PW,
            reset.password_hash.as_deref().unwrap()
        ));
        assert_eq!(reset.credentials_version, sam.credentials_version + 1);
        // Set again on the next start while the settings are there, and said again.
        let logs = reset_logs(&st, "Sam", RESET_PW).await;
        assert!(logs.contains("was set from RESET_PASSWORD"), "{logs}");
    }

    #[tokio::test]
    async fn a_reset_of_a_name_no_admin_has_changes_nobody_and_lists_the_admins() {
        let (st, _, _) = reset_store().await;
        let before = st.all_users().await;
        let logs = reset_logs(&st, "Robin", RESET_PW).await;
        assert!(
            logs.contains("RESET_PASSWORD_USER does not name a user"),
            "{logs}"
        );
        assert!(!logs.contains("Robin"), "{logs}");
        assert!(logs.contains("The admins are Kim, Sam."), "{logs}");
        assert_eq!(st.all_users().await, before);
    }

    /// The two settings swapped: the new password is in `RESET_PASSWORD_USER`. No user has it as
    /// a name, and the warning does not repeat it (`reset_logs` checks that).
    #[tokio::test]
    async fn a_reset_with_the_settings_swapped_does_not_log_the_password() {
        let (st, _, _) = reset_store().await;
        let before = st.all_users().await;
        let logs = reset_logs(&st, RESET_PW, "Sam").await;
        assert!(
            logs.contains("RESET_PASSWORD_USER does not name a user"),
            "{logs}"
        );
        assert!(logs.contains("The admins are Kim, Sam."), "{logs}");
        assert_eq!(st.all_users().await, before);
    }

    #[tokio::test]
    async fn a_reset_of_a_user_who_is_not_an_admin_changes_nothing() {
        let (st, _, _) = reset_store().await;
        let before = st.all_users().await;
        let logs = reset_logs(&st, "Jo", RESET_PW).await;
        assert!(logs.contains("Jo is not an admin"), "{logs}");
        assert_eq!(st.all_users().await, before);
    }

    #[tokio::test]
    async fn a_reset_with_a_short_password_changes_nothing() {
        let (st, _, _) = reset_store().await;
        let before = st.all_users().await;
        let logs = reset_logs(&st, "Sam", "short").await;
        assert!(logs.contains("fewer than 8 characters"), "{logs}");
        assert!(!logs.contains("short"), "{logs}");
        assert_eq!(st.all_users().await, before);
    }

    #[tokio::test]
    async fn a_reset_before_setup_is_finished_changes_nothing() {
        let st = Store::in_memory();
        let logs = reset_logs(&st, "Sam", RESET_PW).await;
        assert!(logs.contains("setup is not finished"), "{logs}");
        assert!(st.all_users().await.is_empty());
    }

    /// A password set or cleared, and a Jellyfin link removed or moved, raise the credentials
    /// version in the same write; a first link, a link to the same account and a role change
    /// leave it.
    #[tokio::test]
    async fn credentials_changes_raise_the_credentials_version() {
        let st = Store::in_memory();
        add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        let jo = add_user(&st, new_user("Jo", Some("password2")), 1)
            .await
            .unwrap();
        let version = || async {
            st.get_user(jo.id.clone())
                .await
                .unwrap()
                .credentials_version
        };
        assert_eq!(version().await, 0);
        link_jellyfin(&st, &jo.id, Some(("jf1".into(), "jo".into())), 2)
            .await
            .unwrap();
        assert_eq!(version().await, 0, "a first link");
        link_jellyfin(&st, &jo.id, Some(("jf1".into(), "jo".into())), 3)
            .await
            .unwrap();
        assert_eq!(version().await, 0, "the same account");
        set_role(&st, &jo.id, Role::Admin).await.unwrap();
        assert_eq!(version().await, 0, "a role change");
        set_password(&st, &jo.id, Some("password3")).await.unwrap();
        assert_eq!(version().await, 1, "a password set");
        set_password(&st, &jo.id, None).await.unwrap();
        assert_eq!(version().await, 2, "a password cleared");
        set_password(&st, &jo.id, Some("password4")).await.unwrap();
        link_jellyfin(&st, &jo.id, Some(("jf2".into(), "jo2".into())), 4)
            .await
            .unwrap();
        assert_eq!(version().await, 4, "a link moved");
        link_jellyfin(&st, &jo.id, None, 5).await.unwrap();
        assert_eq!(version().await, 5, "a link removed");
    }

    #[tokio::test]
    async fn the_last_admin_with_a_local_password_is_protected() {
        let st = Store::in_memory();
        let admin = add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        assert_eq!(
            remove_user(&st, &admin.id, 2).await.unwrap_err(),
            UserError::LastAdmin
        );
        assert_eq!(
            set_role(&st, &admin.id, Role::User).await.unwrap_err(),
            UserError::LastAdmin
        );
        assert_eq!(
            set_password(&st, &admin.id, None).await.unwrap_err(),
            UserError::AdminNeedsLocalPassword
        );
        assert!(st.get_user(admin.id.clone()).await.is_some());
    }

    #[tokio::test]
    async fn a_second_admin_with_only_a_jellyfin_link_is_allowed_while_another_has_a_password() {
        let st = Store::in_memory();
        add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        let jo = add_user(&st, new_admin("Jo", None, Some(("jf1", "jo"))), 1)
            .await
            .unwrap();
        // Jo may go; Sam may not.
        remove_user(&st, &jo.id, 2).await.unwrap();
    }

    #[tokio::test]
    async fn the_first_admin_cannot_have_only_a_jellyfin_link() {
        let st = Store::in_memory();
        let err = add_user(&st, new_admin("Jo", None, Some(("jf1", "jo"))), 1)
            .await
            .unwrap_err();
        assert_eq!(err, UserError::AdminNeedsLocalPassword);
        assert!(st.all_users().await.is_empty());
    }

    #[tokio::test]
    async fn an_admin_without_a_password_does_not_count_as_the_one_who_may_go() {
        let st = Store::in_memory();
        let sam = add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        let tmp = add_user(&st, new_admin("Tmp", Some("password2"), None), 1)
            .await
            .unwrap();
        set_password(&st, &tmp.id, None).await.unwrap_err(); // no jellyfin link either
        link_jellyfin(&st, &tmp.id, Some(("jf2".into(), "tmp".into())), 2)
            .await
            .unwrap();
        set_password(&st, &tmp.id, None).await.unwrap();
        // Another admin exists, but none with a password of their own: the refusal says that.
        assert_eq!(
            remove_user(&st, &sam.id, 3).await.unwrap_err(),
            UserError::AdminNeedsLocalPassword
        );
        assert_eq!(
            set_role(&st, &sam.id, Role::User).await.unwrap_err(),
            UserError::AdminNeedsLocalPassword
        );
        assert!(st.get_user(sam.id.clone()).await.is_some());
        assert_eq!(st.get_user(sam.id.clone()).await.unwrap().role, Role::Admin);
        remove_user(&st, &tmp.id, 3).await.unwrap();
        // Sam is now the only admin: the last admin.
        assert_eq!(
            remove_user(&st, &sam.id, 4).await.unwrap_err(),
            UserError::LastAdmin
        );
    }

    /// Fix round 2 of task 7: `set_role` gives back the role it replaced, read under the lock it
    /// sets the role under, so the users page says "was not changed" only when it was not.
    #[tokio::test]
    async fn set_role_gives_back_the_role_it_replaced() {
        let st = Store::in_memory();
        add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        let jo = add_user(&st, new_user("Jo", Some("password2")), 1)
            .await
            .unwrap();
        assert_eq!(set_role(&st, &jo.id, Role::User).await, Ok(Role::User));
        assert_eq!(set_role(&st, &jo.id, Role::Admin).await, Ok(Role::User));
        assert_eq!(set_role(&st, &jo.id, Role::Admin).await, Ok(Role::Admin));
        assert_eq!(set_role(&st, &jo.id, Role::User).await, Ok(Role::Admin));
    }

    #[tokio::test]
    async fn removing_and_changing_a_missing_user_is_not_found() {
        let st = Store::in_memory();
        assert_eq!(
            remove_user(&st, "nope", 1).await.unwrap_err(),
            UserError::NotFound
        );
        assert_eq!(
            set_role(&st, "nope", Role::Admin).await.unwrap_err(),
            UserError::NotFound
        );
        assert_eq!(
            set_password(&st, "nope", Some("password1"))
                .await
                .unwrap_err(),
            UserError::NotFound
        );
        assert_eq!(
            link_jellyfin(&st, "nope", None, 1).await.unwrap_err(),
            UserError::NotFound
        );
    }

    #[tokio::test]
    async fn setting_a_password_checks_length_and_stores_a_verifiable_hash() {
        let st = Store::in_memory();
        let a = add_user(&st, new_user("A", Some("password1")), 1)
            .await
            .unwrap();
        assert_eq!(
            set_password(&st, &a.id, Some("short")).await.unwrap_err(),
            UserError::PasswordTooShort
        );
        set_password(&st, &a.id, Some("another-one")).await.unwrap();
        assert!(verify_stored(&st, &a.id, "another-one").await);
    }

    #[tokio::test]
    async fn a_user_cannot_lose_both_password_and_jellyfin_link() {
        let st = Store::in_memory();
        let a = add_user(&st, new_user("A", Some("password1")), 1)
            .await
            .unwrap();
        assert_eq!(
            set_password(&st, &a.id, None).await.unwrap_err(),
            UserError::NeedsCredential
        );
        link_jellyfin(&st, &a.id, Some(("jf1".into(), "a".into())), 5)
            .await
            .unwrap();
        set_password(&st, &a.id, None).await.unwrap();
        assert_eq!(
            link_jellyfin(&st, &a.id, None, 6).await.unwrap_err(),
            UserError::NeedsCredential
        );
    }

    #[tokio::test]
    async fn one_jellyfin_account_links_to_one_user_and_linking_starts_tracking() {
        let st = Store::in_memory();
        let a = add_user(&st, new_user("A", Some("password1")), 1)
            .await
            .unwrap();
        let b = add_user(&st, new_user("B", Some("password1")), 1)
            .await
            .unwrap();
        link_jellyfin(&st, &a.id, Some(("jf1".into(), "alice".into())), 50)
            .await
            .unwrap();
        assert_eq!(
            st.get_user(a.id.clone()).await.unwrap().tracking_since,
            Some(50)
        );
        assert_eq!(
            link_jellyfin(&st, &b.id, Some(("jf1".into(), "alice".into())), 60)
                .await
                .unwrap_err(),
            UserError::JellyfinAccountTaken
        );
        // Relinking the same user keeps the first tracking time.
        link_jellyfin(&st, &a.id, Some(("jf1".into(), "alice2".into())), 90)
            .await
            .unwrap();
        let a2 = st.get_user(a.id).await.unwrap();
        assert_eq!(a2.tracking_since, Some(50));
        assert_eq!(a2.jellyfin_username.as_deref(), Some("alice2"));
    }

    fn linked(name: &str, jellyfin: Option<(&str, &str)>) -> (String, Option<(String, String)>) {
        (
            name.to_string(),
            jellyfin.map(|(i, n)| (i.to_string(), n.to_string())),
        )
    }

    fn with_link(mut new: NewUser, id: &str, name: &str) -> NewUser {
        new.jellyfin = Some((id.into(), name.into()));
        new
    }

    #[test]
    fn validate_new_holds_the_rules_of_add_user() {
        let existing = vec![linked("Sam", Some(("jf-sam", "sam")))];
        let check = |new: &NewUser| validate_new(&existing, new);
        assert_eq!(
            check(&new_user(" ", Some("password1"))),
            Err(UserError::NameInvalid)
        );
        assert_eq!(
            check(&new_user(&"x".repeat(41), Some("password1"))),
            Err(UserError::NameInvalid)
        );
        assert_eq!(
            check(&new_user("Jo", None)),
            Err(UserError::NeedsCredential)
        );
        assert_eq!(
            check(&new_user("Jo", Some("short"))),
            Err(UserError::PasswordTooShort)
        );
        assert_eq!(
            check(&new_user(" SAM ", Some("password1"))),
            Err(UserError::NameTaken)
        );
        assert_eq!(
            check(&with_link(new_user("Jo", None), "jf-sam", "other")),
            Err(UserError::JellyfinAccountTaken),
            "the Jellyfin id is linked to Sam"
        );
        assert_eq!(check(&new_user("Jo", Some("password1"))), Ok(()));
        assert_eq!(
            validate_new(&[], &new_user("Jo", Some("password1"))),
            Ok(())
        );
    }

    // Notes ruling 2: sign-in finds a user by name first and by Jellyfin user name second, so one
    // user's name must never be another user's Jellyfin user name.
    #[test]
    fn a_name_cannot_be_another_users_jellyfin_name_nor_a_link_another_users_name() {
        let existing = vec![linked("Sam", Some(("jf-sam", "sammy"))), linked("Jo", None)];
        let check = |new: &NewUser| validate_new(&existing, new);
        assert_eq!(
            check(&new_user(" Sammy ", Some("password1"))),
            Err(UserError::NameTaken),
            "the name is Sam's Jellyfin user name"
        );
        assert_eq!(
            check(&with_link(new_user("Kim", None), "jf-kim", "JO")),
            Err(UserError::NameTaken),
            "the link's user name is Jo's name"
        );
        assert_eq!(
            check(&with_link(new_user("Kim", None), "jf-kim", "kim")),
            Ok(()),
            "a user's own name may be their own Jellyfin user name"
        );
        assert_eq!(
            check(&with_link(new_user("Kim", None), "jf-other", "SAMMY")),
            Err(UserError::JellyfinAccountTaken),
            "the Jellyfin user name is linked to Sam"
        );
    }

    #[tokio::test]
    async fn add_user_refuses_a_name_that_is_another_users_jellyfin_name() {
        let st = Store::in_memory();
        add_user(
            &st,
            new_admin("Sam", Some("password1"), Some(("jf-sam", "sammy"))),
            1,
        )
        .await
        .unwrap();
        assert_eq!(
            add_user(&st, new_user("sammy", Some("password1")), 1)
                .await
                .unwrap_err(),
            UserError::NameTaken
        );
        assert_eq!(st.all_users().await.len(), 1);
    }

    // Notes ruling 2: the same two rules hold when a link is added later.
    #[tokio::test]
    async fn linking_refuses_a_jellyfin_name_that_is_another_users_name_and_the_reverse() {
        let st = Store::in_memory();
        let sam = add_user(&st, new_admin("Sam", Some("password1"), None), 1)
            .await
            .unwrap();
        let jo = add_user(&st, new_user("Jo", Some("password1")), 1)
            .await
            .unwrap();
        assert_eq!(
            link_jellyfin(&st, &jo.id, Some(("jf-x".into(), "SAM".into())), 2)
                .await
                .unwrap_err(),
            UserError::NameTaken,
            "the link's user name is Sam's name"
        );
        assert_eq!(
            st.get_user(jo.id.clone()).await.unwrap().jellyfin_user_id,
            None
        );
        // A link written before the rule existed: Kim's Jellyfin user name is Jo's name.
        let mut kim = user(None);
        kim.id = "00000000000000ff".into();
        kim.name = "Kim".into();
        kim.jellyfin_user_id = Some("jf-kim".into());
        kim.jellyfin_username = Some("jo".into());
        st.put_user(kim).await.unwrap();
        assert_eq!(
            link_jellyfin(&st, &jo.id, Some(("jf-jo".into(), "jo-j".into())), 3)
                .await
                .unwrap_err(),
            UserError::NameTaken,
            "Jo's own name is Kim's Jellyfin user name"
        );
        // Linking to one's own name is fine.
        link_jellyfin(&st, &sam.id, Some(("jf-sam".into(), "sam".into())), 4)
            .await
            .unwrap();
    }

    // ── a link and its first reading (task 17 notes, ruling 5) ───────────────

    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::titles::TitleRecord;
    use crate::tmdb_client::ShowStatus;
    use crate::watchlist::{maintain_lists, EntryOrigin, LeftReason, ListChange, ListEntry};

    /// The time of the link in these tests, in November 2026.
    const LINKED_AT: u64 = 1_795_000_000;
    /// Two years before the link.
    const TWO_YEARS_AGO: &str = "2024-11-20T00:00:00Z";

    /// A fake Jellyfin whose item listing holds `items`, or answers 404 when `fail`. Its series
    /// listing is empty, so an episode maps by its path under `/media`.
    async fn jellyfin(items: Vec<serde_json::Value>, fail: bool) -> Loopback {
        serve_fn(move |req| {
            if fail {
                return Reply::json(404, "{}");
            }
            let target = req.split(' ').nth(1).unwrap_or_default();
            let none = Vec::new();
            let listed = if target.contains("includeItemTypes=Series") {
                &none
            } else {
                &items
            };
            let page = serde_json::json!({"Items": listed, "TotalRecordCount": listed.len()});
            Reply::json(200, page.to_string())
        })
        .await
    }

    fn client(server: &Loopback) -> JellyfinClient {
        JellyfinClient::new(server.base.clone(), "test-key".into(), "/media".into()).unwrap()
    }

    /// A movie played to the end, at `date` when given.
    fn played_movie(id: &str, tmdb: u64, date: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "Id": id, "Type": "Movie", "ProviderIds": {"Tmdb": tmdb.to_string()},
            "UserData": {"Played": true, "PlaybackPositionTicks": 0, "LastPlayedDate": date}
        })
    }

    /// Episode `episode` of season 1 of show `tmdb`, played to the end two years ago.
    fn played_episode(tmdb: u64, episode: u32) -> serde_json::Value {
        serde_json::json!({
            "Id": format!("e{tmdb}.{episode}"), "Type": "Episode",
            "Path": format!("/media/Shows/Show [tmdbid-{tmdb}]/Season 01/Show - S01E{episode:02}.mkv"),
            "UserData": {"Played": true, "PlaybackPositionTicks": 0, "LastPlayedDate": TWO_YEARS_AGO}
        })
    }

    /// A store after setup with Jo, a user made at setup with a password and no Jellyfin link,
    /// whose list holds each of `titles` (added at setup, with no `counts_from`). Each title is in
    /// the library.
    async fn jo_with_entries(titles: &[(MediaType, u64)]) -> (Store, UserRecord) {
        jo_with_entries_in(Store::in_memory(), titles).await
    }

    /// [`jo_with_entries`] in `st`.
    async fn jo_with_entries_in(st: Store, titles: &[(MediaType, u64)]) -> (Store, UserRecord) {
        crate::tasks::test_support::finish_setup(&st).await;
        let jo = add_user(&st, new_user("Jo", Some("password1")), 100)
            .await
            .unwrap();
        let mut changes = Vec::new();
        for (media_type, id) in titles {
            crate::setup::test_support::own(&st, media_type.clone(), *id).await;
            changes.push(ListChange::Add(crate::watchlist::new_entry(
                &jo.id,
                media_type.clone(),
                *id,
                EntryOrigin::Setup,
                200,
                false,
            )));
        }
        st.apply_list_changes(changes, 200).await.unwrap();
        (st, jo)
    }

    fn jo_link() -> (String, String) {
        ("jf-jo".into(), "jo".into())
    }

    /// The entry for a title, as stored.
    async fn entry(st: &Store, media_type: MediaType, id: u64) -> Option<ListEntry> {
        st.all_list_entries()
            .await
            .into_iter()
            .find(|e| e.media_type == media_type && e.tmdb_id == id)
    }

    fn show_record(status: ShowStatus, episode_count: u32) -> TitleRecord {
        TitleRecord {
            title: "Show".into(),
            year: None,
            status: Some(status),
            overview: String::new(),
            poster_path: None,
            imdb_id: None,
            episode_count: Some(episode_count),
            fetched_at: 1,
            ..Default::default()
        }
    }

    /// The left records of `st`, as `(user, type, id, reason, left_at)`.
    async fn left(st: &Store) -> Vec<(String, MediaType, u64, LeftReason, u64)> {
        st.all_left()
            .await
            .into_iter()
            .map(|l| (l.user_id, l.media_type, l.tmdb_id, l.reason, l.left_at))
            .collect()
    }

    /// The history is the truth: a movie on Jo's list that the account played two years ago comes
    /// off at the link as finished, and starts leaving since nobody else lists it.
    #[tokio::test]
    async fn a_link_takes_off_a_listed_movie_the_account_played_two_years_ago() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();

        assert!(entry(&st, MediaType::Movie, 1).await.is_none());
        assert_eq!(
            left(&st).await,
            vec![(
                jo.id.clone(),
                MediaType::Movie,
                1,
                LeftReason::Finished,
                LINKED_AT
            )]
        );
        assert_eq!(
            st.all_leaving().await,
            vec![(MediaType::Movie, 1, LINKED_AT)]
        );
        assert_eq!(
            reading,
            LinkReading {
                items: 1,
                finished: 1,
                leaving: 1
            }
        );
        let linked = st.get_user(jo.id.clone()).await.unwrap();
        assert_eq!(linked.jellyfin_user_id.as_deref(), Some("jf-jo"));
        assert_eq!(linked.jellyfin_username.as_deref(), Some("jo"));
        assert_eq!(linked.tracking_since, Some(LINKED_AT));
    }

    /// A movie another user also lists comes off Jo's list at the link, and does not leave.
    #[tokio::test]
    async fn a_link_takes_off_a_finished_movie_another_user_lists_without_it_leaving() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let kim = add_user(&st, new_user("Kim", Some("password2")), 100)
            .await
            .unwrap();
        st.apply_list_changes(
            vec![ListChange::Add(crate::watchlist::new_entry(
                &kim.id,
                MediaType::Movie,
                1,
                EntryOrigin::Ui,
                200,
                false,
            ))],
            200,
        )
        .await
        .unwrap();
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();

        let listers: Vec<String> = st
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| e.user_id)
            .collect();
        assert_eq!(listers, vec![kim.id.clone()]);
        assert!(st.all_leaving().await.is_empty());
        assert_eq!((reading.finished, reading.leaving), (1, 0));
    }

    /// A movie the account reports played with no date comes off at the link too, and its play
    /// is stored with no time, so it never counts against a `counts_from` or as newly started.
    #[tokio::test]
    async fn a_link_takes_off_a_movie_played_with_no_date_and_stores_the_play_with_no_time() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, None)], false).await;

        link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap();

        assert!(entry(&st, MediaType::Movie, 1).await.is_none());
        assert_eq!(
            st.all_leaving().await,
            vec![(MediaType::Movie, 1, LINKED_AT)]
        );
        let w = st
            .get_watch(jo.id.clone(), MediaType::Movie, 1)
            .await
            .unwrap();
        assert_eq!(w.items[0].last_played_at, None);
        assert_eq!(w.watched(None), vec![(0, 0)]);
    }

    /// An entry kept forever stays on the list whatever the history shows.
    #[tokio::test]
    async fn a_link_leaves_an_entry_kept_forever() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        st.apply_list_changes(
            vec![ListChange::SetKeep {
                user_id: jo.id.clone(),
                media_type: MediaType::Movie,
                tmdb_id: 1,
                keep: true,
            }],
            300,
        )
        .await
        .unwrap();
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();

        assert!(entry(&st, MediaType::Movie, 1).await.unwrap().keep_forever);
        assert!(st.all_left().await.is_empty());
        assert!(st.all_leaving().await.is_empty());
        assert_eq!(reading.finished, 0);
    }

    /// An entry that counts from a time was made on purpose for a title already finished, so the
    /// link leaves it to the normal rules and moves no `counts_from`. With the play dated before
    /// that time it stays, after the link and after the next list maintenance. With the play
    /// dated after it, the link still leaves it, and the next list maintenance takes it off.
    #[tokio::test]
    async fn a_link_leaves_an_entry_that_counts_from_a_time_to_the_normal_rules() {
        // Added again in the UI in September 2026 to watch again.
        let added = 1_790_000_000;
        for (played, comes_off) in [(TWO_YEARS_AGO, false), ("2026-10-01T00:00:00Z", true)] {
            let st = Store::in_memory();
            crate::tasks::test_support::finish_setup(&st).await;
            let jo = add_user(&st, new_user("Jo", Some("password1")), 100)
                .await
                .unwrap();
            crate::setup::test_support::own(&st, MediaType::Movie, 1).await;
            let rewatch = crate::watchlist::new_entry(
                &jo.id,
                MediaType::Movie,
                1,
                EntryOrigin::Ui,
                added,
                true,
            );
            st.apply_list_changes(vec![ListChange::Add(rewatch.clone())], added)
                .await
                .unwrap();
            let server = jellyfin(vec![played_movie("m1", 1, Some(played))], false).await;

            let reading =
                link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                    .await
                    .unwrap();
            assert_eq!(
                entry(&st, MediaType::Movie, 1).await,
                Some(rewatch),
                "{played}"
            );
            assert_eq!(reading.finished, 0, "{played}");

            maintain_lists(&st, LINKED_AT + 60).await.unwrap();
            assert_eq!(
                entry(&st, MediaType::Movie, 1).await.is_none(),
                comes_off,
                "{played}"
            );
        }
    }

    /// A show the estimate judges finished comes off at the link; one the user is partway through,
    /// and one whose title record cannot tell, stay for the episode monitor to judge.
    #[tokio::test]
    async fn a_link_takes_off_a_finished_show_and_leaves_one_partway_through() {
        // Show 5 has ten episodes and Jo has watched one. Show 6 has one, and Jo has watched it.
        // Show 7 has no title record, and Jo has watched an episode of it.
        let shows = [
            (MediaType::Show, 5),
            (MediaType::Show, 6),
            (MediaType::Show, 7),
        ];
        let (st, jo) = jo_with_entries(&shows).await;
        st.put_title(MediaType::Show, 5, show_record(ShowStatus::Ended, 10))
            .await
            .unwrap();
        st.put_title(MediaType::Show, 6, show_record(ShowStatus::Ended, 1))
            .await
            .unwrap();
        let server = jellyfin(
            vec![
                played_episode(5, 1),
                played_episode(6, 1),
                played_episode(7, 1),
            ],
            false,
        )
        .await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();

        assert_eq!((reading.finished, reading.leaving), (1, 1));
        for (id, stays) in [(5, true), (6, false), (7, true)] {
            let stored = entry(&st, MediaType::Show, id).await;
            assert_eq!(stored.is_some(), stays, "show {id}");
            if let Some(e) = stored {
                assert_eq!(e.counts_from, None, "show {id}");
            }
        }
        assert_eq!(
            st.all_leaving().await,
            vec![(MediaType::Show, 6, LINKED_AT)]
        );
    }

    /// Nothing in the history counts as the user starting a title: after the link and a run of
    /// the list rules, Jo has no entry she did not have before, though the account holds a movie
    /// in the library played last month and one half-watched.
    #[tokio::test]
    async fn a_link_puts_no_title_from_the_history_on_the_list_as_newly_started() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        for id in [2, 3] {
            crate::setup::test_support::own(&st, MediaType::Movie, id).await;
        }
        let half_watched = serde_json::json!({
            "Id": "m3", "Type": "Movie", "ProviderIds": {"Tmdb": "3"},
            "UserData": {"Played": false, "PlaybackPositionTicks": 6_000_000_000_u64,
                         "LastPlayedDate": "2026-10-20T00:00:00Z"}
        });
        let server = jellyfin(
            vec![
                played_movie("m2", 2, Some("2026-10-20T00:00:00Z")),
                half_watched,
            ],
            false,
        )
        .await;
        let before = st.all_list_entries().await;

        link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap();
        maintain_lists(&st, LINKED_AT + 60).await.unwrap();

        let jos: Vec<ListEntry> = st
            .all_list_entries()
            .await
            .into_iter()
            .filter(|e| e.user_id == jo.id)
            .collect();
        assert_eq!(jos, before);
    }

    #[tokio::test]
    async fn a_link_whose_jellyfin_read_fails_leaves_the_user_unlinked_and_writes_nothing() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let entries = st.all_list_entries().await;
        let server = jellyfin(vec![], true).await;

        let err = link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap_err();

        assert_eq!(err, UserError::JellyfinUnreadable);
        assert!(!server.heads().is_empty(), "Jellyfin was asked");
        assert_eq!(st.get_user(jo.id.clone()).await.unwrap(), jo);
        assert!(st.all_watch().await.is_empty());
        assert_eq!(st.all_list_entries().await, entries);
    }

    /// The link judges each entry the reading does not cover from the user's stored watch state.
    /// When that state cannot be read, the link fails and writes nothing, since an entry judged as
    /// if the title were unwatched could come off at once.
    #[tokio::test]
    async fn a_link_whose_stored_watch_state_cannot_be_read_writes_nothing() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        st.put_raw_watch_row(&jo.id, MediaType::Movie, 1, b"not a watch state");
        let entries = st.all_list_entries().await;
        let server = jellyfin(vec![played_movie("m2", 2, Some(TWO_YEARS_AGO))], false).await;

        let err = link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap_err();

        assert!(matches!(err, UserError::Store(_)), "{err:?}");
        assert_eq!(st.get_user(jo.id.clone()).await.unwrap(), jo);
        assert_eq!(st.all_list_entries().await, entries);
        assert!(st
            .get_watch(jo.id.clone(), MediaType::Movie, 2)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_link_the_rules_refuse_makes_no_jellyfin_request_and_writes_nothing() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let kims = ("jf-kim".to_string(), "kimmy".to_string());
        let mut kim = new_user("Kim", None);
        kim.jellyfin = Some(kims.clone());
        add_user(&st, kim, 100).await.unwrap();
        let entries = st.all_list_entries().await;
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let err = link_jellyfin_with_reading(&st, &client(&server), &jo.id, kims, LINKED_AT)
            .await
            .unwrap_err();

        assert_eq!(err, UserError::JellyfinAccountTaken);
        assert!(server.heads().is_empty(), "{:?}", server.heads());
        assert_eq!(st.get_user(jo.id.clone()).await.unwrap(), jo);
        assert!(st.all_watch().await.is_empty());
        assert_eq!(st.all_list_entries().await, entries);
        let missing = link_jellyfin_with_reading(
            &st,
            &client(&server),
            "0000000000000000",
            jo_link(),
            LINKED_AT,
        )
        .await
        .unwrap_err();
        assert_eq!(missing, UserError::NotFound);
        assert!(server.heads().is_empty());
    }

    /// Fix round 1, E-M3: a user whose row is there and does not decode is `Unreadable`, not a
    /// user who is gone; the link asks Jellyfin nothing and writes nothing, and the row is still
    /// the one that does not decode.
    #[tokio::test]
    async fn a_link_to_a_user_whose_record_cannot_be_read_is_unreadable_and_asks_jellyfin_nothing()
    {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        st.put_raw_user_row(&jo.id, b"not a user");
        let entries = st.all_list_entries().await;
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let err = link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap_err();

        assert_eq!(err, UserError::Unreadable);
        assert!(server.heads().is_empty(), "{:?}", server.heads());
        assert!(st.try_get_user(jo.id.clone()).await.is_err());
        assert!(st.all_watch().await.is_empty());
        assert_eq!(st.all_list_entries().await, entries);
    }

    /// Everything that the link writes as a snapshot: the entries, the left records, the leaving
    /// times, the watch state and the users.
    async fn link_state(
        st: &Store,
    ) -> (
        Vec<ListEntry>,
        Vec<crate::watchlist::LeftRecord>,
        Vec<(MediaType, u64, u64)>,
        Vec<(String, MediaType, u64, TitleWatch)>,
        Vec<UserRecord>,
    ) {
        (
            st.all_list_entries().await,
            st.all_left().await,
            st.all_leaving().await,
            st.all_watch().await,
            st.all_users().await,
        )
    }

    /// The link writes its removals, the watch state and the user record in one commit. With no
    /// commit allowed it fails and leaves all of them as they were; with one commit allowed it is
    /// made whole: the finished movie off the list with its left record and leaving time, the
    /// reading stored and the user linked.
    #[tokio::test]
    async fn a_link_is_written_whole_or_not_at_all() {
        for commits in [0, 1] {
            let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
            let (st, jo) = jo_with_entries_in(st, &[(MediaType::Movie, 1)]).await;
            let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;
            let before = link_state(&st).await;
            let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
            switch.arm_after(commits, per_commit);

            let result =
                link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                    .await;

            switch.disarm();
            let st = switch.reopen();
            if commits == 0 {
                assert!(matches!(result, Err(UserError::Store(_))), "{result:?}");
                assert_eq!(link_state(&st).await, before);
            } else {
                assert!(result.is_ok(), "{result:?}");
                assert!(entry(&st, MediaType::Movie, 1).await.is_none());
                assert_eq!(st.all_left().await.len(), 1);
                assert_eq!(
                    st.all_leaving().await,
                    vec![(MediaType::Movie, 1, LINKED_AT)]
                );
                assert_eq!(st.all_watch().await.len(), 1);
                let linked = st.get_user(jo.id.clone()).await.unwrap();
                assert_eq!(linked.jellyfin_user_id.as_deref(), Some("jf-jo"));
            }
        }
    }

    /// Hold the user-changes guard, start a link of Jo, wait until it has read Jellyfin (so it
    /// reads holding no lock), apply `meanwhile` to the store, then let the link go on.
    async fn link_while_jo_changes<F, Fut>(
        st: &Store,
        jo: &UserRecord,
        server: &Loopback,
        meanwhile: F,
    ) -> Result<LinkReading, UserError>
    where
        F: FnOnce(Store) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let guard = user_changes_guard().await;
        let link = tokio::spawn({
            let (st, jellyfin, id) = (st.clone(), client(server), jo.id.clone());
            async move { link_jellyfin_with_reading(&st, &jellyfin, &id, jo_link(), LINKED_AT).await }
        });
        let read = async {
            while !server.heads().iter().any(|h| h.contains("userId=jf-jo")) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .expect("the link reads Jellyfin while another user change holds the guard");
        meanwhile(st.clone()).await;
        drop(guard);
        link.await.unwrap()
    }

    /// A user removed while the link read Jellyfin gets nothing written: the link fails, and the
    /// user, their watch state and their left records stay gone.
    #[tokio::test]
    async fn a_user_removed_while_the_link_reads_jellyfin_gets_nothing_written() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let result = link_while_jo_changes(&st, &jo, &server, |st| {
            let id = jo.id.clone();
            async move {
                st.remove_user(id, LINKED_AT - 10).await.unwrap();
            }
        })
        .await;

        assert_eq!(result.unwrap_err(), UserError::NotFound);
        assert!(st.get_user(jo.id.clone()).await.is_none());
        assert!(st.all_watch().await.is_empty());
        assert!(st.all_left().await.is_empty());
        assert_eq!(
            st.all_leaving().await,
            vec![(MediaType::Movie, 1, LINKED_AT - 10)]
        );
    }

    /// A user changed while the link read Jellyfin (here, made an admin) fails the re-check, and
    /// the link writes nothing.
    #[tokio::test]
    async fn a_user_changed_while_the_link_reads_jellyfin_gets_nothing_written() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;
        let mut changed = jo.clone();
        changed.role = Role::Admin;
        let before = {
            st.put_user(changed.clone()).await.unwrap();
            let state = link_state(&st).await;
            st.put_user(jo.clone()).await.unwrap();
            state
        };

        let result = link_while_jo_changes(&st, &jo, &server, |st| async move {
            st.put_user(changed).await.unwrap();
        })
        .await;

        assert_eq!(result.unwrap_err(), UserError::ChangedMeanwhile);
        assert_eq!(link_state(&st).await, before);
    }

    /// A link moved to another account takes off what that account's history shows finished: the
    /// first account has no play of movie 1, so the entry stays; the second reports it played two
    /// years ago, so the second link takes it off.
    #[tokio::test]
    async fn a_link_moved_to_another_account_takes_off_what_its_history_shows_finished() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let first = LINKED_AT - 1_000_000;
        let a = jellyfin(vec![], false).await;
        link_jellyfin_with_reading(&st, &client(&a), &jo.id, ("jf-a".into(), "a".into()), first)
            .await
            .unwrap();
        assert!(entry(&st, MediaType::Movie, 1).await.is_some());
        let version = |st: &Store| {
            let (st, id) = (st.clone(), jo.id.clone());
            async move { st.get_user(id).await.unwrap().credentials_version }
        };
        assert_eq!(version(&st).await, 0, "a first link changes no credentials");

        let b = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;
        let reading = link_jellyfin_with_reading(
            &st,
            &client(&b),
            &jo.id,
            ("jf-b".into(), "b".into()),
            LINKED_AT,
        )
        .await
        .unwrap();
        assert!(entry(&st, MediaType::Movie, 1).await.is_none());
        assert_eq!(reading.finished, 1);
        assert_eq!(
            st.all_leaving().await,
            vec![(MediaType::Movie, 1, LINKED_AT)]
        );
        assert_eq!(version(&st).await, 1, "a link moved ends the old sessions");
    }

    // ── fix round 1, finding 3 ───────────────────────────────────────────────

    #[tokio::test]
    async fn a_new_link_starts_tracking_at_the_link() {
        // Jo was linked to another account before. The new one has a half-watched library movie.
        let (st, jo) = jo_with_entries(&[]).await;
        crate::setup::test_support::own(&st, MediaType::Movie, 3).await;
        let empty = jellyfin(vec![], false).await;
        let first = LINKED_AT - 1_000_000;
        link_jellyfin_with_reading(
            &st,
            &client(&empty),
            &jo.id,
            ("jf-a".into(), "a".into()),
            first,
        )
        .await
        .unwrap();
        let half_watched = serde_json::json!({
            "Id": "m3", "Type": "Movie", "ProviderIds": {"Tmdb": "3"},
            "UserData": {"Played": false, "PlaybackPositionTicks": 6_000_000_000_u64}
        });
        let server = jellyfin(vec![half_watched], false).await;

        link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap();
        maintain_lists(&st, LINKED_AT + 60).await.unwrap();

        let entries = st.all_list_entries().await;
        assert!(entries.is_empty(), "{entries:?}");
        assert_eq!(
            st.get_user(jo.id.clone()).await.unwrap().tracking_since,
            Some(LINKED_AT)
        );
    }

    #[test]
    fn a_user_error_never_shows_more_than_its_own_text() {
        assert_eq!(
            format!("{:?}", UserError::Store("disk full".into())),
            "Store(\"disk full\")"
        );
    }

    // A change made outside this module holds the same lock as the user changes here.
    #[tokio::test]
    async fn a_user_change_waits_while_the_user_changes_guard_is_held() {
        let store = Store::in_memory();
        let guard = user_changes_guard().await;
        let adding = tokio::spawn({
            let store = store.clone();
            async move {
                let new = NewUser {
                    name: "Kim".into(),
                    role: Role::User,
                    password: None,
                    jellyfin: Some(("jf-kim".into(), "kim".into())),
                };
                add_user(&store, new, 5).await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(store.all_users().await.is_empty(), "the add waits");
        drop(guard);
        adding.await.unwrap().unwrap();
        assert_eq!(store.all_users().await.len(), 1);
    }

    // ── a move to another Jellyfin server ────────────────────────────────────

    /// A user named `name`, linked to the old server's account `jf-old-<name>` under the Jellyfin
    /// user name `jellyfin_name` when given, tracked since 1 and at credentials version 2.
    fn on_old_server(id: &str, name: &str, jellyfin_name: Option<&str>) -> UserRecord {
        UserRecord {
            id: id.into(),
            name: name.into(),
            role: Role::User,
            password_hash: Some("$argon2id$hash".into()),
            jellyfin_user_id: jellyfin_name.map(|n| format!("jf-old-{n}")),
            jellyfin_username: jellyfin_name.map(str::to_string),
            created_at: 1,
            tracking_since: Some(1),
            credentials_version: 2,
        }
    }

    fn account(id: &str, name: &str) -> JellyfinUser {
        JellyfinUser {
            id: id.into(),
            name: name.into(),
        }
    }

    /// Rule 37: on a move each link is made again by the Jellyfin user name. A user whose name is
    /// on the new server is linked to that account under the name the new server gives it, tracked
    /// from the move; a user whose name is not, or who had a link with no name, is left unlinked;
    /// either way the link changed, so the credentials version rises. A user with no link is not
    /// touched. The names come back sorted, and nothing is written: the move writes the records in
    /// its own transaction (`Store::begin_server_move`).
    #[tokio::test]
    async fn a_move_links_each_user_again_by_their_jellyfin_user_name() {
        let store = Store::in_memory();
        let mut nameless = on_old_server("u4", "Ash", None);
        nameless.jellyfin_user_id = Some("jf-old-ash".into());
        for u in [
            on_old_server("u1", "Sam", Some("sam")),
            on_old_server("u2", "Kim", Some("kim")),
            on_old_server("u3", "Lee", None),
            nameless,
            on_old_server("u5", "Pat", Some("pat")),
        ] {
            store.put_user(u).await.unwrap();
        }
        let before = store.all_users().await;
        let new_server = [
            account("jf-new-sam", "Sam"),
            account("jf-new-kim", "KIM "),
            account("jf-new-other", "someone"),
        ];

        let relinked = relink_by_name(&store, &new_server, 900).await.unwrap();

        assert_eq!(relinked.linked, ["Kim", "Sam"]);
        assert_eq!(relinked.unlinked, ["Ash", "Pat"]);
        assert_eq!(store.all_users().await, before, "nothing is written");
        let by_id: std::collections::HashMap<&str, &UserRecord> = relinked
            .records
            .iter()
            .map(|u| (u.id.as_str(), u))
            .collect();
        assert_eq!(by_id.len(), 4, "Lee had no link");
        let sam = by_id["u1"];
        assert_eq!(
            (
                sam.jellyfin_user_id.as_deref(),
                sam.jellyfin_username.as_deref()
            ),
            (Some("jf-new-sam"), Some("Sam"))
        );
        assert_eq!(
            (sam.tracking_since, sam.credentials_version),
            (Some(900), 3)
        );
        assert_eq!(by_id["u2"].jellyfin_user_id.as_deref(), Some("jf-new-kim"));
        for gone in ["u4", "u5"] {
            let u = by_id[gone];
            assert_eq!(
                (
                    u.jellyfin_user_id.as_deref(),
                    u.jellyfin_username.as_deref()
                ),
                (None, None)
            );
            assert_eq!((u.tracking_since, u.credentials_version), (Some(1), 3));
        }
    }

    /// Rule 37: two users never end up linked to one account. A name two accounts of the new
    /// server answer to, and an account two users' names lead to, link nobody.
    #[tokio::test]
    async fn a_move_never_links_two_users_to_one_account() {
        let store = Store::in_memory();
        for u in [
            on_old_server("u1", "Sam", Some("sam")),
            on_old_server("u2", "Kim", Some("kim")),
            on_old_server("u3", "Kimberly", Some("KIM")),
            on_old_server("u4", "Pat", Some("pat")),
        ] {
            store.put_user(u).await.unwrap();
        }
        let new_server = [
            account("jf-sam-1", "sam"),
            account("jf-sam-2", " Sam"),
            account("jf-kim", "kim"),
            account("jf-pat", "pat"),
        ];
        let relinked = relink_by_name(&store, &new_server, 900).await.unwrap();
        assert_eq!(relinked.linked, ["Pat"]);
        assert_eq!(relinked.unlinked, ["Kim", "Kimberly", "Sam"]);
        let links: Vec<&str> = relinked
            .records
            .iter()
            .filter_map(|u| u.jellyfin_user_id.as_deref())
            .collect();
        assert_eq!(links, ["jf-pat"]);
    }
}
