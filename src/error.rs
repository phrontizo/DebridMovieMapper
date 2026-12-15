use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("HTTP request error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Database error: {0}")]
    Db(#[from] redb::Error),

    #[error("Repair failed: {0}")]
    Repair(String),

    #[error("Invalid configuration: {0}")]
    Config(String),

    #[error("Background task failed: {0}")]
    Task(String),

    #[error("Debrid resource temporarily unavailable")]
    Unavailable,

    #[error("Upstream API rate limit exceeded")]
    RateLimited,

    /// An upstream API gave a successful answer the caller can't use because it is incoherent
    /// (e.g. a page body that is not the JSON the caller expects, or a listing whose count changed
    /// during the read). Surfaced as an error so a caller never acts on a silently
    /// truncated/partial read. An error status is an [`AppError::UpstreamStatus`].
    #[error("Unexpected upstream response: {0}")]
    Upstream(String),

    /// An upstream API answered a request with an error status that the client does not retry, or
    /// that it retried until its budget was spent (a Jellyfin read or sign-in). `what` names the
    /// request, never its address or anything sent with it.
    #[error("Unexpected upstream response: {what}: status {status}")]
    UpstreamStatus {
        what: String,
        status: reqwest::StatusCode,
    },

    /// A connection test could not read what it needed from the service
    /// (`Connections::library_in`).
    #[error("{0}")]
    Connection(#[from] ConnectionFailure),

    /// The settings record could not be read from the database, or could not be written to it
    /// (`settings::load_or_seed`). The message is a whole sentence that says which, and what the
    /// operator can do; it never holds the record's contents.
    #[error("{0}")]
    SettingsRecord(String),

    /// A move to another debrid account (`account_move::start`) or Jellyfin server
    /// (`jellyfin_move::move_to_server`) found its gate busy: the runs in flight did not end within
    /// `account_move::SWITCH_BOUND`, so nothing was changed. Every caller matches it and says which
    /// move it was in words of its own.
    #[error(
        "the runs in flight did not end in time, so the move was not made and nothing changed"
    )]
    LibraryBusy,

    /// A search of a show's releases (`releases::search`) named no episode. A show's releases are
    /// searched one episode at a time, so nothing was searched.
    #[error("a show's releases are searched one episode at a time, and no episode was named")]
    NoEpisode,
}

/// Why a connection test failed (`Connections::test_debrid`, `Connections::test_tmdb`,
/// `connections::test_jellyfin` and `Connections::library_in`), as the Settings page tells the
/// admin. It holds nothing the service answered, so it can carry no token, key, address or account
/// detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConnectionFailure {
    /// The service answered and turned the request down: a status from 400 to 499 other than 408
    /// and 429 (a token, key or address it does not accept), or a blank value or one no request
    /// can be built from.
    #[error("the service refused the token, key or address")]
    Refused,
    /// No answer came within the test's time, the request could not be sent, or the service
    /// answered with trouble of its own: a 408, a 429, a 5xx, or an answer that could not be read.
    #[error("the service could not be reached")]
    Unreachable,
}

impl ConnectionFailure {
    /// The failure an answer of `status` stands for, `None` being no answer at all.
    pub fn of_status(status: Option<reqwest::StatusCode>) -> Self {
        use reqwest::StatusCode;
        match status {
            Some(StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS) => Self::Unreachable,
            Some(status) if status.is_client_error() => Self::Refused,
            _ => Self::Unreachable,
        }
    }

    /// The failure `e`, the error of a connection test's request, stands for: by the status it
    /// carries (`AppError::Http`, `AppError::UpstreamStatus`), the failure an
    /// `AppError::Connection` holds, and `Unreachable` for any other.
    pub fn of_error(e: &AppError) -> Self {
        match e {
            AppError::Http(e) => Self::of_status(e.status()),
            AppError::UpstreamStatus { status, .. } => Self::of_status(Some(*status)),
            AppError::Connection(failure) => *failure,
            _ => Self::Unreachable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_variant_displays() {
        let e = AppError::Unavailable;
        assert_eq!(e.to_string(), "Debrid resource temporarily unavailable");
    }

    #[test]
    fn rate_limited_variant_displays() {
        // This variant is the "transient throttle, not an auth failure" signal.
        let e = AppError::RateLimited;
        assert_eq!(e.to_string(), "Upstream API rate limit exceeded");
    }

    #[test]
    fn string_variants_display_with_their_payload() {
        // The hand-written `#[error(...)]` format strings must interpolate the payload, since these
        // messages reach logs and the UI; a regression here would hide the cause.
        assert_eq!(
            AppError::Repair("no candidate".into()).to_string(),
            "Repair failed: no candidate"
        );
        assert_eq!(
            AppError::Config("both tokens set".into()).to_string(),
            "Invalid configuration: both tokens set"
        );
        assert_eq!(
            AppError::Task("scheduler panicked".into()).to_string(),
            "Background task failed: scheduler panicked"
        );
        assert_eq!(
            AppError::Upstream("page count changed".into()).to_string(),
            "Unexpected upstream response: page count changed"
        );
    }

    /// A connection test tells the admin "refused" for an answer that turns the value down, and
    /// "could not be reached" for anything else: no answer, a request that took too long (408),
    /// throttling (429), the service's own trouble.
    #[test]
    fn a_client_error_other_than_408_and_429_is_a_refusal_and_everything_else_is_unreachable() {
        use reqwest::StatusCode;
        for refused in [400, 401, 403, 404, 422] {
            let status = StatusCode::from_u16(refused).unwrap();
            assert_eq!(
                ConnectionFailure::of_status(Some(status)),
                ConnectionFailure::Refused,
                "{status}"
            );
        }
        // A 408 says the request took too long, which says nothing against the value sent.
        for unreachable in [408, 429, 500, 502, 503, 504] {
            let status = StatusCode::from_u16(unreachable).unwrap();
            assert_eq!(
                ConnectionFailure::of_status(Some(status)),
                ConnectionFailure::Unreachable,
                "{status}"
            );
        }
        assert_eq!(
            ConnectionFailure::of_status(None),
            ConnectionFailure::Unreachable
        );

        let refused = crate::provider::synthetic_status_error(StatusCode::UNAUTHORIZED, b"no");
        assert_eq!(
            ConnectionFailure::of_error(&AppError::Http(refused)),
            ConnectionFailure::Refused
        );
        let status = AppError::UpstreamStatus {
            what: "Jellyfin user list".into(),
            status: StatusCode::FORBIDDEN,
        };
        assert_eq!(
            ConnectionFailure::of_error(&status),
            ConnectionFailure::Refused
        );
        assert_eq!(
            status.to_string(),
            "Unexpected upstream response: Jellyfin user list: status 403 Forbidden",
            "the text the Jellyfin client's errors have always had"
        );
        for other in [
            AppError::Upstream("unreadable".into()),
            AppError::Unavailable,
            AppError::Config("no".into()),
        ] {
            assert_eq!(
                ConnectionFailure::of_error(&other),
                ConnectionFailure::Unreachable,
                "{other}"
            );
        }
        assert_eq!(
            ConnectionFailure::of_error(&AppError::Connection(ConnectionFailure::Refused)),
            ConnectionFailure::Refused
        );
    }

    #[test]
    fn db_error_converts_via_from_and_displays() {
        // The `#[from] redb::Error` conversion is what lets `store.rs` use `?` on redb errors; verify
        // a redb error maps to the `Db` variant and its Display carries the source message.
        let redb_err = redb::Error::from(redb::TableError::TableDoesNotExist("missing".into()));
        let app: AppError = redb_err.into();
        assert!(matches!(app, AppError::Db(_)));
        assert!(app.to_string().starts_with("Database error: "), "got {app}");
    }
}
