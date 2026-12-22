/// Seconds since the Unix epoch (saturating to 0 if the system clock is before 1970 — never panics).
/// The single canonical "now" used across the acquisition, upgrade and watchlist timestamp logic.
pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A release's info hash as a log line names it: its first eight characters, which tell releases
/// apart in a log. A hash shorter than eight characters, or one cut inside a multi-byte character,
/// is returned whole.
pub fn short_hash(hash: &str) -> &str {
    hash.get(..8).unwrap_or(hash)
}

pub mod account_move;
pub mod acquire;
pub mod app_state;
pub mod auth;
pub mod cinemeta;
pub mod config;
pub mod connections;
pub mod correcting;
pub mod corrections;
pub mod dav_fs;
pub mod error;
pub mod fetch_pacing;
pub mod identification;
pub mod jellyfin_client;
pub mod jellyfin_move;
pub mod jellyfin_sync;
pub mod keeping;
pub mod language_check;
pub mod languages;
pub mod numbering;
pub mod picking;
pub mod placing;
pub mod points;
pub mod probe;
pub mod provider;
pub mod ratelimit;
pub mod rd_client;
pub mod reacquire;
pub mod read_activity;
pub mod release;
pub mod releases;
pub mod renumber;
pub mod repair;
pub mod scheduler;
pub mod schema_v10;
pub mod scraper;
pub mod selection;
pub mod settings;
pub mod setup;
pub mod store;
pub mod tasks;
#[cfg(test)]
pub(crate) mod test_log;
#[cfg(test)]
pub(crate) mod test_loopback;
pub mod titles;
pub mod tmdb_client;
pub mod torbox_client;
pub mod torrents;
pub mod turned_away;
pub mod ui;
pub mod unfinished;
pub mod upgrade;
pub mod users;
pub mod vfs;
pub mod wanted;
pub mod watch_state;
pub mod watchlist;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_unix_secs_is_recent_and_non_decreasing() {
        let a = now_unix_secs();
        // Sanity floor: well after 2023-11 (1_700_000_000). Catches a zeroed/garbage clock and the
        // saturating-to-0 path firing in normal operation. Also proves it does not panic.
        assert!(a > 1_700_000_000, "epoch seconds look wrong: {a}");
        let b = now_unix_secs();
        assert!(b >= a, "monotonic within a call sequence: {a} then {b}");
    }

    #[test]
    fn short_hash_keeps_the_first_eight_characters() {
        assert_eq!(
            short_hash("abf2c46e0bce83ab23895c1c3a8def560931419f"),
            "abf2c46e"
        );
        assert_eq!(short_hash("abc"), "abc");
        assert_eq!(short_hash(""), "");
        // Byte 8 falls inside "é": the hash is returned whole, not cut mid-character.
        assert_eq!(short_hash("abcdefgé"), "abcdefgé");
    }

    /// A log line names a release by the first eight characters of its info hash, cut by
    /// `short_hash`. The scan reads every logging macro under `src/` and fails on a placeholder
    /// named after a hash (`{hash}`, `{info_hash:?}`) or an argument that mentions a hash and does
    /// not pass through `short_hash`. A hash held under a name without "hash" in it escapes the
    /// scan, so name such a value after what it holds.
    #[test]
    fn log_lines_cut_every_hash_to_eight_characters() {
        let root = env!("CARGO_MANIFEST_DIR");
        let mut dirs = vec![std::path::Path::new(root).join("src")];
        let (mut calls, mut found) = (0, Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                for (line, args) in log_calls(&src) {
                    calls += 1;
                    for arg in args.into_iter().filter(|a| carries_a_full_hash(a)) {
                        let file = path.strip_prefix(root).unwrap().display();
                        found.push(format!("{file}:{line}: {}", arg.trim()));
                    }
                }
            }
        }
        assert!(
            calls > 500,
            "the scan should find the logging macros: {calls}"
        );
        assert!(
            found.is_empty(),
            "{} log arguments carry a full hash; cut each with short_hash:\n{}",
            found.len(),
            found.join("\n")
        );
    }

    /// Every `trace!`, `debug!`, `info!`, `warn!` and `error!` call in `src`, with or without a
    /// `tracing::` path, as its line and its top-level arguments.
    fn log_calls(src: &str) -> Vec<(usize, Vec<&str>)> {
        let mut calls = Vec::new();
        for level in ["trace", "debug", "info", "warn", "error"] {
            for (at, name) in src.match_indices(&format!("{level}!(")) {
                let before = src[..at].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let line = src[..at].matches('\n').count() + 1;
                calls.push((line, arguments(src, at + name.len() - 1)));
            }
        }
        calls
    }

    /// The top-level arguments of the call whose `(` is at `open`. String and character literals
    /// are stepped over, so a comma or bracket inside one neither splits nor closes the call.
    fn arguments(src: &str, open: usize) -> Vec<&str> {
        let bytes = src.as_bytes();
        let (mut depth, mut start, mut i) = (0, open + 1, open);
        let mut args = Vec::new();
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i += 1;
                    while bytes[i] != b'"' {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                }
                b'\'' if bytes[i + 1] == b'\\' => {
                    i += 2;
                    while bytes[i] != b'\'' {
                        i += 1;
                    }
                }
                b'\'' if bytes[i + 2] == b'\'' => i += 2,
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        args.push(&src[start..i]);
                        break;
                    }
                }
                b',' if depth == 1 => {
                    args.push(&src[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        args
    }

    /// Rule 7 of the episode numbering design: every place where a release's file names become
    /// episodes goes through `numbering::read`, so that a check and a placing read one release in
    /// one numbering. The scan reads the code under `src/` outside `vfs.rs`, `numbering.rs` and
    /// the items marked `#[cfg(test)]`, and fails on a call of a reading that bypasses it. The
    /// callers allowed read a name's own codes and fill no slot: the title check matches the
    /// number the name gives, the release list and the upgrade's stream filters tell a pack from
    /// a single, the Jellyfin sync reads the names the tree serves, and the copy page fills in a
    /// form. Each of them must still call one, so the list does not outlive its callers.
    #[test]
    fn every_reading_of_file_names_goes_through_numbering() {
        const READINGS: [&str; 4] = [
            "show_episode_files(",
            "codeless_episode(",
            "codeless_episode_files(",
            "parse_se_all(",
        ];
        const ALLOWED: [(&str, &str); 6] = [
            ("src/acquire.rs", "title_check"),
            ("src/release.rs", "named_seasons"),
            ("src/upgrade.rs", "is_single_episode_stream"),
            ("src/upgrade.rs", "is_pack_stream"),
            ("src/jellyfin_sync.rs", "titles_by_path"),
            ("src/ui/pages/copy.rs", "episode_screen"),
        ];
        let root = env!("CARGO_MANIFEST_DIR");
        let mut dirs = vec![std::path::Path::new(root).join("src")];
        let (mut files, mut allowed, mut found) = (0, Vec::new(), Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let file = path.strip_prefix(root).unwrap().display().to_string();
                if path.extension().is_none_or(|e| e != "rs")
                    || file == "src/vfs.rs"
                    || file == "src/numbering.rs"
                {
                    continue;
                }
                files += 1;
                let code = without_test_items(&std::fs::read_to_string(&path).unwrap());
                for reading in READINGS {
                    for (at, _) in code.match_indices(reading) {
                        let before = code[..at].chars().next_back();
                        let line_start = code[..at].rfind('\n').map_or(0, |i| i + 1);
                        if before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                            || code[line_start..at].contains("//")
                        {
                            continue;
                        }
                        let caller = enclosing_fn(&code[..at]);
                        if ALLOWED.contains(&(file.as_str(), caller)) {
                            allowed.push((file.clone(), caller.to_string()));
                        } else {
                            found.push(format!("{file}: {caller} calls {reading}"));
                        }
                    }
                }
            }
        }
        assert!(files > 50, "the scan should find the sources: {files}");
        let unused: Vec<_> = ALLOWED
            .iter()
            .filter(|(file, caller)| !allowed.iter().any(|(f, c)| f == file && c == caller))
            .collect();
        assert!(
            unused.is_empty(),
            "these callers no longer read names; take them off the list: {unused:?}"
        );
        assert!(
            found.is_empty(),
            "read these names through numbering::read:\n{}",
            found.join("\n")
        );
    }

    /// Two copies are compared in `points.rs` alone, so that every pass orders them alike. The scan
    /// reads the code under `src/` outside that file and the items marked `#[cfg(test)]`, and fails
    /// on a call of a comparison by one of its old names, on a `source_tier` beside a comparison
    /// operator, and on a read of a quality's `score`. `release.rs`, which works the score out, may
    /// read it, and `line.score` is that of a line of the release list.
    #[test]
    fn only_points_compares_two_copies() {
        const COMPARISONS: [&str; 3] = [
            "quality_rank(",
            "is_target_improvement(",
            "effective_score(",
        ];
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        let root = env!("CARGO_MANIFEST_DIR");
        let mut dirs = vec![std::path::Path::new(root).join("src")];
        let (mut files, mut found) = (0, Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let file = path.strip_prefix(root).unwrap().display().to_string();
                if path.extension().is_none_or(|e| e != "rs") || file == "src/points.rs" {
                    continue;
                }
                files += 1;
                let code = without_test_items(&std::fs::read_to_string(&path).unwrap());
                let mut offence = |at: usize| {
                    let line_start = code[..at].rfind('\n').map_or(0, |i| i + 1);
                    if !code[line_start..at].contains("//") {
                        let line = code[line_start..].lines().next().unwrap_or_default();
                        let caller = enclosing_fn(&code[..at]);
                        found.push(format!("{file}: {caller}: {}", line.trim()));
                    }
                };
                for (at, _) in COMPARISONS.iter().flat_map(|c| code.match_indices(c)) {
                    if !code[..at].ends_with(is_name) {
                        offence(at);
                    }
                }
                for (at, name) in code.match_indices(".source_tier") {
                    let after = &code[at + name.len()..];
                    if !after.starts_with(is_name) && is_compared(&code[..at], after) {
                        offence(at);
                    }
                }
                for (at, name) in code.match_indices(".score") {
                    let after = &code[at + name.len()..];
                    if file != "src/release.rs"
                        && !after.starts_with(|c| is_name(c) || c == '(')
                        && !code[..at].ends_with("line")
                    {
                        offence(at);
                    }
                }
            }
        }
        assert!(files > 50, "the scan should find the sources: {files}");
        assert!(
            found.is_empty(),
            "{} comparisons of two copies belong in points.rs:\n{}",
            found.len(),
            found.join("\n")
        );
    }

    /// Whether the field between `before`, which ends with the value it is read from, and `after`
    /// stands beside a comparison operator, alone or as the last of a tuple.
    fn is_compared(before: &str, after: &str) -> bool {
        let after = after.trim_start_matches(|c: char| c == ')' || c.is_whitespace());
        let value = |c: char| c.is_alphanumeric() || "_.&*()".contains(c);
        let before = before.trim_end_matches(value).trim_end();
        ["==", "!=", "<", ">", ".cmp("]
            .iter()
            .any(|op| after.starts_with(op))
            || ["==", "!=", "<=", ">=", " <", " >"]
                .iter()
                .any(|op| before.ends_with(op))
    }

    #[test]
    fn a_field_beside_an_operator_is_compared() {
        for code in [
            "a.source_tier >= b",
            "a.source_tier\n    == b",
            "(a.resolution, a.source_tier) > b",
            "a.source_tier.cmp(&b)",
            "b < a.source_tier;",
            "b.tier_score() >= a.source_tier",
            "b != Some(a.source_tier)",
        ] {
            let (before, after) = code.split_once(".source_tier").unwrap();
            assert!(is_compared(before, after), "{code}");
        }
        for code in [
            "source_tier: a.source_tier,",
            "map(|a| a.source_tier)",
            "Some(a) => a.source_tier,",
            "Source::of_tier(a.source_tier).is_none()",
            "t.min(a.source_tier),",
        ] {
            let (before, after) = code.split_once(".source_tier").unwrap();
            assert!(!is_compared(before, after), "{code}");
        }
    }

    /// The name of the last `fn` that `code` declares.
    fn enclosing_fn(code: &str) -> &str {
        code.rmatch_indices("fn ")
            .find(|(at, _)| {
                code[..*at]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_')
            })
            .map(|(at, _)| {
                let name = &code[at + 3..];
                let end = name
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(name.len());
                &name[..end]
            })
            .unwrap_or_default()
    }

    /// `src` without the items marked `#[cfg(test)]`: each from its attribute to the `;` or the
    /// closing brace that ends it. String, raw string and character literals and line comments are
    /// stepped over, so a brace in one does not count.
    fn without_test_items(src: &str) -> String {
        const MARK: &str = "#[cfg(test)]";
        let bytes = src.as_bytes();
        let mut out = String::new();
        let mut rest = 0;
        while let Some(found) = src[rest..].find(MARK) {
            let start = rest + found;
            out.push_str(&src[rest..start]);
            let mut i = start + MARK.len();
            let mut depth = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'/' if bytes.get(i + 1) == Some(&b'/') => {
                        i += src[i..].find('\n').unwrap_or(src.len() - i);
                    }
                    b'r' if bytes.get(i + 1) == Some(&b'#') && bytes.get(i + 2) == Some(&b'"') => {
                        i += 3 + src[i + 3..].find("\"#").unwrap() + 1;
                    }
                    b'"' => {
                        i += 1;
                        while bytes[i] != b'"' {
                            i += if bytes[i] == b'\\' { 2 } else { 1 };
                        }
                    }
                    b'\'' if bytes.get(i + 1) == Some(&b'\\') => {
                        i += 2;
                        while bytes[i] != b'\'' {
                            i += 1;
                        }
                    }
                    b'\'' if bytes.get(i + 2) == Some(&b'\'') => i += 2,
                    b';' if depth == 0 => break,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            rest = (i + 1).min(src.len());
        }
        out.push_str(&src[rest..]);
        out
    }

    /// Whether a logging macro's argument puts a whole info hash in the line: a format string
    /// with a placeholder named after a hash, or an expression that mentions a hash and does not
    /// cut it with `short_hash`.
    fn carries_a_full_hash(arg: &str) -> bool {
        let arg = arg.trim();
        if arg.starts_with('"') {
            arg.replace("{{", "").split('{').skip(1).any(|placeholder| {
                let name = placeholder.split(['}', ':']).next().unwrap_or_default();
                name.to_ascii_lowercase().contains("hash")
            })
        } else {
            arg.to_ascii_lowercase().contains("hash") && !arg.contains("short_hash(")
        }
    }
}
