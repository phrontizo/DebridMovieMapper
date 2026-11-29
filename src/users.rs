//! User and session records, and the rules for adding, removing, linking and changing users.
//!
//! The `Store` persists the records; the functions here check the rules first.
//! A password, a hash or a token never appears in an error or a log line.

use crate::auth::{hash_password, random_hex, MIN_PASSWORD_CHARS};
use crate::error::AppError;
use crate::store::Store;
use crate::vfs::MediaType;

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

/// Remove a user; returns the titles that started leaving (see `Store::remove_user`).
pub async fn remove_user(
    store: &Store,
    id: &str,
    now: u64,
) -> Result<Vec<(MediaType, u64)>, UserError> {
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

/// Link or unlink a Jellyfin account. Linking starts watch tracking at `now` if it had not started.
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
            // The user as they would be with the link, checked against everyone else.
            let linked = NewUser {
                name: user.name.clone(),
                role: user.role,
                password: None,
                jellyfin: Some((jf_id.clone(), jf_name.clone())),
            };
            validate_new(&names_and_links(&store.all_users().await, id), &linked)?;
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

    #[test]
    fn a_user_error_never_shows_more_than_its_own_text() {
        assert_eq!(
            format!("{:?}", UserError::Store("disk full".into())),
            "Store(\"disk full\")"
        );
    }
}
