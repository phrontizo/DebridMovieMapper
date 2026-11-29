//! User and session records, and the rules for adding, removing, linking and changing users.
//!
//! The `Store` persists the records; the functions here check the rules first.
//! A password, a hash or a token never appears in an error or a log line.

use crate::auth::{hash_password, random_hex, MIN_PASSWORD_CHARS};
use crate::error::AppError;
use crate::jellyfin_client::JellyfinClient;
use crate::jellyfin_sync::{stored_state_of, updates_for};
use crate::store::Store;
use crate::vfs::MediaType;
use crate::watch_state::TitleWatch;
use crate::watchlist::{counts_as_finished, ListChange};
use std::collections::BTreeSet;
use tracing::warn;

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
            .finish()
    }
}

/// A logged-in browser session (the `sessions` table value; key = the session token).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionRecord {
    pub user_id: String,
    pub expires_at: u64,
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
    /// Jellyfin could not be read for a link's first reading, so the link was not made.
    JellyfinUnreadable,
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
/// with one. A list add holds it while it reads the user's watch state and writes the entry, so it
/// cannot fall between a Jellyfin link's reading and the `counts_from` changes the link writes
/// from it ([`link_jellyfin_with_reading`]).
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

async fn find(store: &Store, id: &str) -> Result<UserRecord, UserError> {
    store
        .get_user(id.to_string())
        .await
        .ok_or(UserError::NotFound)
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
            return Err(UserError::LastAdmin);
        }
    }
    Ok(store.remove_user(id.to_string(), now).await?)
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
    store.put_user(user).await?;
    Ok(())
}

pub async fn set_role(store: &Store, id: &str, role: Role) -> Result<(), UserError> {
    let _guard = USER_CHANGES.lock().await;
    let mut user = find(store, id).await?;
    if user.role == Role::Admin
        && role == Role::User
        && user.password_hash.is_some()
        && !another_admin_has_password(&store.all_users().await, id)
    {
        return Err(UserError::LastAdmin);
    }
    user.role = role;
    store.put_user(user).await?;
    Ok(())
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
            user.jellyfin_user_id = Some(jf_id);
            user.jellyfin_username = Some(jf_name);
            user.tracking_since.get_or_insert(now);
        }
        None => {
            if user.password_hash.is_none() {
                return Err(UserError::NeedsCredential);
            }
            user.jellyfin_user_id = None;
            user.jellyfin_username = None;
        }
    }
    store.put_user(user).await?;
    Ok(())
}

/// What a link's reading did: how many watch items it wrote, and how many entries on the user's
/// list it set to count from the link because the reading showed them watched already.
#[derive(Debug, PartialEq, Eq)]
pub struct LinkReading {
    pub items: usize,
    pub already_finished: usize,
}

/// Link a user to a Jellyfin account, taking the account's reading of their watch state as part
/// of the link. Everything that reading reports happened before the link, so none of it takes a
/// title off the user's list, whatever their entries count from.
///
/// In order, holding the lock every user change holds:
/// 1. The checks [`link_jellyfin`] makes for a link. When one fails, Jellyfin is not asked and
///    nothing is written.
/// 2. Jellyfin's items for the account. When the read fails it returns
///    [`UserError::JellyfinUnreadable`] and writes nothing.
/// 3. The items become updates against the user's stored state
///    ([`crate::jellyfin_sync::updates_for`]), an undated one timed at `now - 1`, and any time at
///    or after `now` is lowered to `now - 1`.
/// 4. Every entry of the user is judged against the state the user will then have. One with no
///    `counts_from` counts from `now` when its title counts as already finished
///    ([`counts_as_finished`], with the title record the store holds for a show). One that counts
///    from a time counts from `now` instead when the reading adds anything it would count. When
///    the stored watch state of an entry the reading does not cover cannot be read
///    ([`Store::try_get_watch`]), it fails and writes nothing.
/// 5. The writes: the `counts_from` changes, then the watch state, then the user record with the
///    link and `tracking_since = now`. The list rules can run between any two of them, and in this
///    order they never see a play from the reading that an entry counts.
///
/// A failed write leaves the ones before it. A retry judges the entries again against what the
/// store then holds, and an entry an earlier try moved to its own `now` is moved again when the
/// new reading adds anything after it, so a retry is as safe as a first try.
pub async fn link_jellyfin_with_reading(
    store: &Store,
    jellyfin: &JellyfinClient,
    id: &str,
    link: (String, String),
    now: u64,
) -> Result<LinkReading, UserError> {
    let _guard = USER_CHANGES.lock().await;
    let mut user = find(store, id).await?;
    check_link(store, &user, &link).await?;
    let items = match jellyfin.user_items(&link.0).await {
        Ok(items) => items,
        Err(e) => {
            warn!("Jellyfin could not be read to link user {id}, so they were not linked: {e}");
            return Err(UserError::JellyfinUnreadable);
        }
    };

    let before_link = now.saturating_sub(1);
    let mount = jellyfin.mount_path();
    // The stored state of each title the reading covers, and that state once the updates apply.
    let stored = stored_state_of(store, &user.id, &items, mount).await;
    let mut updates = updates_for(&items, mount, &stored, before_link);
    let mut after = stored.clone();
    for u in &mut updates {
        if u.item.last_played_at.is_some_and(|at| at >= now) {
            u.item.last_played_at = Some(before_link);
        }
        after
            .entry((u.media_type.clone(), u.tmdb_id))
            .or_default()
            .apply(u.item.clone());
    }

    let lists = store.list_snapshot().await?;
    let mut changes = Vec::new();
    for entry in lists.entries.iter().filter(|e| e.user_id == user.id) {
        let title = (entry.media_type.clone(), entry.tmdb_id);
        let counts_from_now = match entry.counts_from {
            // Judged as setup judges a new entry, by the whole state the user will have.
            None => {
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
                counts_as_finished(watch.as_ref(), &title.0, record.as_ref())
            }
            // Moved to `now` when the reading adds a play the entry would count.
            Some(from) => adds_watched(stored.get(&title), after.get(&title), from),
        };
        if counts_from_now {
            changes.push(ListChange::CountFrom {
                user_id: user.id.clone(),
                media_type: title.0,
                tmdb_id: title.1,
                added_at: entry.added_at,
                was: entry.counts_from,
                counts_from: now,
            });
        }
    }

    let reading = LinkReading {
        items: updates.len(),
        already_finished: changes.len(),
    };
    if !changes.is_empty() {
        store.apply_list_changes(changes, now).await?;
    }
    if !updates.is_empty() {
        store.merge_watch(user.id.clone(), updates).await?;
    }
    let (jellyfin_id, jellyfin_name) = link;
    user.jellyfin_user_id = Some(jellyfin_id);
    user.jellyfin_username = Some(jellyfin_name);
    user.tracking_since = Some(now);
    store.put_user(user).await?;
    Ok(reading)
}

/// Whether `after` holds an item watched from `from` on that `before` does not.
fn adds_watched(before: Option<&TitleWatch>, after: Option<&TitleWatch>, from: u64) -> bool {
    let before: BTreeSet<(u32, u32)> = before
        .map(|w| w.watched(Some(from)))
        .unwrap_or_default()
        .into_iter()
        .collect();
    after.is_some_and(|w| {
        w.watched(Some(from))
            .iter()
            .any(|item| !before.contains(item))
    })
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
        assert_eq!(
            remove_user(&st, &sam.id, 3).await.unwrap_err(),
            UserError::LastAdmin
        );
        assert_eq!(
            set_role(&st, &sam.id, Role::User).await.unwrap_err(),
            UserError::LastAdmin
        );
        remove_user(&st, &tmp.id, 3).await.unwrap();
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
    use crate::watchlist::{maintain_lists, EntryOrigin, ListChange, ListEntry};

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
        }
    }

    #[tokio::test]
    async fn linking_a_user_whose_jellyfin_played_a_listed_movie_two_years_ago_keeps_the_entry() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, Some(TWO_YEARS_AGO))], false).await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();
        maintain_lists(&st, LINKED_AT + 60).await.unwrap();

        let kept = entry(&st, MediaType::Movie, 1).await;
        assert!(
            kept.is_some(),
            "the entry stays; leaving: {:?}",
            st.all_leaving().await
        );
        assert_eq!(kept.unwrap().counts_from, Some(LINKED_AT));
        assert!(st.all_leaving().await.is_empty());
        assert_eq!(
            reading,
            LinkReading {
                items: 1,
                already_finished: 1
            }
        );
        let linked = st.get_user(jo.id.clone()).await.unwrap();
        assert_eq!(linked.jellyfin_user_id.as_deref(), Some("jf-jo"));
        assert_eq!(linked.jellyfin_username.as_deref(), Some("jo"));
        assert_eq!(linked.tracking_since, Some(LINKED_AT));
    }

    #[tokio::test]
    async fn linking_a_user_whose_jellyfin_played_a_listed_movie_with_no_date_keeps_the_entry() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, None)], false).await;

        link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap();
        maintain_lists(&st, LINKED_AT + 60).await.unwrap();

        let kept = entry(&st, MediaType::Movie, 1)
            .await
            .expect("the entry stays");
        assert_eq!(kept.counts_from, Some(LINKED_AT));
        assert!(st.all_leaving().await.is_empty());
        let w = st
            .get_watch(jo.id.clone(), MediaType::Movie, 1)
            .await
            .unwrap();
        assert_eq!(
            w.items[0].last_played_at,
            Some(LINKED_AT - 1),
            "the undated play is timed before the link"
        );
    }

    #[tokio::test]
    async fn linking_keeps_no_counts_from_on_a_show_the_user_is_partway_through() {
        // Show 5 has ten episodes and Jo has watched one. Show 6 has one, and Jo has watched it.
        let (st, jo) = jo_with_entries(&[(MediaType::Show, 5), (MediaType::Show, 6)]).await;
        st.put_title(MediaType::Show, 5, show_record(ShowStatus::Ended, 10))
            .await
            .unwrap();
        st.put_title(MediaType::Show, 6, show_record(ShowStatus::Ended, 1))
            .await
            .unwrap();
        let server = jellyfin(vec![played_episode(5, 1), played_episode(6, 1)], false).await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();

        assert_eq!(reading.already_finished, 1);
        assert_eq!(
            entry(&st, MediaType::Show, 5).await.unwrap().counts_from,
            None
        );
        assert_eq!(
            entry(&st, MediaType::Show, 6).await.unwrap().counts_from,
            Some(LINKED_AT),
            "a show Jo has finished counts from the link"
        );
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

    // ── fix round 1, finding 1: whatever the entry counts from ───────────────

    /// The entry for movie 1 is there and nothing is leaving, after a run of the list rules.
    async fn assert_movie_1_kept(st: &Store, now: u64) {
        maintain_lists(st, now + 60).await.unwrap();
        let kept = entry(st, MediaType::Movie, 1).await;
        assert!(
            kept.is_some(),
            "the entry stays; leaving: {:?}",
            st.all_leaving().await
        );
        assert!(st.all_leaving().await.is_empty());
    }

    #[tokio::test]
    async fn a_link_tried_again_after_a_failed_write_keeps_the_entry() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        let (st, jo) = jo_with_entries_in(st, &[(MediaType::Movie, 1)]).await;
        let server = jellyfin(vec![played_movie("m1", 1, None)], false).await;
        // The counts_from change goes through, and the watch state's write fails.
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        switch.arm_after(1, per_commit);
        let err = link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
            .await
            .unwrap_err();
        assert!(matches!(err, UserError::Store(_)), "{err:?}");
        switch.disarm();
        let st = switch.reopen();
        assert_eq!(
            entry(&st, MediaType::Movie, 1).await.unwrap().counts_from,
            Some(LINKED_AT)
        );
        assert!(st.all_watch().await.is_empty());

        // The admin tries again a moment later.
        let again = LINKED_AT + 5;
        link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), again)
            .await
            .unwrap();
        assert_movie_1_kept(&st, again).await;
    }

    #[tokio::test]
    async fn a_link_moved_to_another_jellyfin_account_keeps_the_entry() {
        let (st, jo) = jo_with_entries(&[(MediaType::Movie, 1)]).await;
        let first = LINKED_AT - 1_000_000;
        let a = jellyfin(vec![played_movie("m1", 1, None)], false).await;
        link_jellyfin_with_reading(&st, &client(&a), &jo.id, ("jf-a".into(), "a".into()), first)
            .await
            .unwrap();
        assert_eq!(
            entry(&st, MediaType::Movie, 1).await.unwrap().counts_from,
            Some(first)
        );
        // Jo marks it unplayed on that account, and a sync clears it.
        let unplayed = crate::watch_state::WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: 1,
            item: crate::watch_state::ItemWatch {
                season: 0,
                episode: 0,
                played: false,
                position_secs: 0,
                last_played_at: None,
            },
        };
        st.merge_watch(jo.id.clone(), vec![unplayed]).await.unwrap();
        assert!(st.all_watch().await.is_empty());

        // The second account reports it played, with no date.
        let b = jellyfin(vec![played_movie("m1", 1, None)], false).await;
        link_jellyfin_with_reading(
            &st,
            &client(&b),
            &jo.id,
            ("jf-b".into(), "b".into()),
            LINKED_AT,
        )
        .await
        .unwrap();
        assert_movie_1_kept(&st, LINKED_AT).await;
    }

    #[tokio::test]
    async fn a_play_dated_after_an_entrys_counts_from_and_before_the_link_keeps_the_entry() {
        let st = Store::in_memory();
        crate::tasks::test_support::finish_setup(&st).await;
        let jo = add_user(&st, new_user("Jo", Some("password1")), 100)
            .await
            .unwrap();
        crate::setup::test_support::own(&st, MediaType::Movie, 1).await;
        // Added in the UI in September as a re-watch, so it counts from then.
        let added = 1_790_000_000;
        let rewatch =
            crate::watchlist::new_entry(&jo.id, MediaType::Movie, 1, EntryOrigin::Ui, added, true);
        st.apply_list_changes(vec![ListChange::Add(rewatch)], added)
            .await
            .unwrap();
        // Jellyfin has the play, on 1 October.
        let server = jellyfin(
            vec![played_movie("m1", 1, Some("2026-10-01T00:00:00Z"))],
            false,
        )
        .await;

        let reading =
            link_jellyfin_with_reading(&st, &client(&server), &jo.id, jo_link(), LINKED_AT)
                .await
                .unwrap();

        assert_movie_1_kept(&st, LINKED_AT).await;
        assert_eq!(
            entry(&st, MediaType::Movie, 1).await.unwrap().counts_from,
            Some(LINKED_AT)
        );
        assert_eq!(reading.already_finished, 1);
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
}
