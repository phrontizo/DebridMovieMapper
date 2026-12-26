# `mapper.rs`

Library root — module declarations + the crate-canonical `now_unix_secs()` epoch-seconds helper (re-used by `acquire`/`upgrade`/`tasks`)

`short_hash(hash)` gives the first eight characters of a release's info hash, the form every log line names a release by; a hash shorter than that, or one whose eighth byte falls inside a character, comes back whole.
`AcquireOutcome`'s `Display` uses it, so a logged outcome names its release the same way.
The test `log_lines_cut_every_hash_to_eight_characters` reads every logging macro under `src/` and fails, naming the file and line, on a placeholder named after a hash or an argument that mentions a hash without passing it through `short_hash`.
A hash held under a name without "hash" in it escapes that scan.
The other two scans, `every_reading_of_file_names_goes_through_numbering` and `only_points_compares_two_copies`, leave out the tests: an item marked `#[cfg(test)]`, and the file of a module whose `mod` line has that mark (`test_files`).
