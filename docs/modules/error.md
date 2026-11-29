# `error.rs`

Unified error type (`AppError`) using `thiserror`.
`AppError::SettingsRecord` is a settings record that cannot be read from the database or written to it (`settings.md`); its text is a whole sentence with no prefix, and `main` prints it as it is.
