# `error.rs`

Unified error type (`AppError`) using `thiserror`.
`AppError::UpstreamStatus { what, status }` is an error status an upstream API answered (a Jellyfin read or sign-in), with the request's name and never its address; its text is "Unexpected upstream response: `what`: status `status`".
`ConnectionFailure` is why a connection test failed, `Refused` or `Unreachable` (`connections.md`): `of_status` makes an answer from 400 to 499 other than 408 and 429 a refusal and everything else, no answer included, unreachable, and `of_error` reads the status an `AppError::Http` or `AppError::UpstreamStatus` carries, or the failure an `AppError::Connection` holds.
It holds nothing the service answered, and `AppError::Connection` carries it for `Connections::library_in`.
`AppError::SettingsRecord` is a settings record that cannot be read from the database or written to it (`settings.md`); its text is a whole sentence with no prefix, and `main` prints it as it is.
`AppError::LibraryBusy` is a move to another debrid account or Jellyfin server that found the runs in flight still going after `account_move::SWITCH_BOUND`, so nothing was changed (`account_move.md`, `jellyfin_move.md`).
Its text, "the runs in flight did not end in time, so the move was not made and nothing changed", is true of both moves; every caller matches the variant and says which move it was in words of its own.
`AppError::NoEpisode` is a search of a show's releases that named no episode (`releases.md`); a show is searched one episode at a time, so nothing was searched.
