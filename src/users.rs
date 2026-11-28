//! User and session records. The `Store` persists them; nothing else lives here yet.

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
