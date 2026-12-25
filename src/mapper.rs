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
            ("src/upgrade/candidates.rs", "is_single_episode_stream"),
            ("src/upgrade/candidates.rs", "is_pack_stream"),
            ("src/jellyfin_sync.rs", "titles_by_path"),
            ("src/ui/pages/copy.rs", "episode_screen"),
        ];
        let root = env!("CARGO_MANIFEST_DIR");
        let mut dirs = vec![std::path::Path::new(root).join("src")];
        let tests = test_files(&dirs[0]);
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
                    || tests.contains(&path)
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
    /// on a call of a comparison by one of its old names, on a `source_tier` or a `resolution`
    /// beside a comparison operator or in the key of an order, and on points of a kind or a total of
    /// them. `release.rs` ranks search results by their totals, `releases.rs` shows the points of
    /// each kind of one, a copy's page those of a file, and a resolution may be held against 0,
    /// which says no name gives it. The scan must find the comparisons of `points.rs`, or it reads
    /// nothing.
    #[test]
    fn only_points_compares_two_copies() {
        let root = env!("CARGO_MANIFEST_DIR");
        let mut dirs = vec![std::path::Path::new(root).join("src")];
        let tests = test_files(&dirs[0]);
        let (mut files, mut found, mut in_points) = (0, Vec::new(), Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let file = path.strip_prefix(root).unwrap().display().to_string();
                if path.extension().is_none_or(|e| e != "rs") || tests.contains(&path) {
                    continue;
                }
                files += 1;
                let offences = comparisons_in(&file, &std::fs::read_to_string(&path).unwrap());
                if file == "src/points.rs" {
                    in_points = offences;
                } else {
                    found.extend(offences);
                }
            }
        }
        assert!(files > 50, "the scan should find the sources: {files}");
        assert!(
            !in_points.is_empty(),
            "the scan should find the comparisons of src/points.rs"
        );
        assert!(
            found.is_empty(),
            "{} comparisons of two copies belong in points.rs:\n{}",
            found.len(),
            found.join("\n")
        );
    }

    /// The lines of `src`, the text of `file`, that compare two copies outside its test items, as
    /// [`only_points_compares_two_copies`] looks for them, each with the function it is in.
    fn comparisons_in(file: &str, src: &str) -> Vec<String> {
        const COMPARISONS: [&str; 3] = [
            "quality_rank(",
            "is_target_improvement(",
            "effective_score(",
        ];
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        let code = without_test_items(src);
        let calls = COMPARISONS
            .iter()
            .flat_map(|name| code.match_indices(name))
            .filter(|(at, _)| !code[..*at].ends_with(is_name));
        let fields = [".source_tier", ".resolution"]
            .iter()
            .flat_map(|name| code.match_indices(name))
            .filter(|(at, name)| {
                let after = &code[at + name.len()..];
                let against_none = [" == 0", " != 0"]
                    .iter()
                    .filter_map(|zero| after.strip_prefix(zero))
                    .any(|rest| !rest.starts_with(is_name));
                let before = &code[..*at];
                let compared = is_compared(before, after) || orders_by_a_key(before);
                !after.starts_with(is_name) && !against_none && compared
            });
        // The points of a kind or of all four, but for the two files that take a search result's and
        // the page that shows a copy's.
        let totals = [
            (".total(", "src/release.rs"),
            (".parts(", "src/releases.rs"),
            ("shown_parts(", "src/ui/pages/copy.rs"),
        ]
        .into_iter()
        .filter(|(_, allowed)| file != *allowed)
        .flat_map(|(name, _)| code.match_indices(name));
        calls
            .chain(fields)
            .chain(totals)
            .filter_map(|(at, _)| {
                let line_start = code[..at].rfind('\n').map_or(0, |i| i + 1);
                let line = code[line_start..].lines().next().unwrap_or_default();
                let caller = enclosing_fn(&code[..at]);
                (!code[line_start..at].contains("//"))
                    .then(|| format!("{file}: {caller}: {}", line.trim()))
            })
            .collect()
    }

    #[test]
    fn a_comparison_of_two_copies_is_found_by_its_fields_or_its_points() {
        let offences = |file: &str, read: &str| {
            let src = format!("fn f() {{\n    {read}\n}}\n");
            comparisons_in(file, &src).len()
        };
        for read in [
            "a.resolution > b.resolution",
            "a.resolution.cmp(&b.resolution)",
            "a.source_tier == 10",
            "copies.max_by_key(|q| q.resolution)",
            "copies.sort_by_key(|q| (q.resolution, q.hash))",
            "copies.min_by_key(|q| { let (_, q) = q; Reverse(q.source_tier) })",
            "a.resolution.partial_cmp(&b.resolution)",
            "a.source_tier.partial_cmp(&b.source_tier)",
            "a.resolution.max(b)",
            "a.source_tier.max(b)",
            "a.resolution.lt(&b)",
            "a.source_tier.lt(&b)",
            "points.total(&a.kinds())",
            "points.parts(&a.kinds())[0].1 > points.parts(&b.kinds())[0].1",
            "points::shown_parts(&a, points).0[0].1 > 0",
            "effective_score(&a)",
        ] {
            assert_ne!(offences("src/upgrade/films.rs", read), 0, "{read}");
        }
        for read in [
            "a.resolution == 0",
            "a.resolution != 0 && known",
            "a.resolution = b.resolution;",
            "// a.resolution > b.resolution",
            "copies.max_by_key(|q| q.bytes).map(|q| q.resolution)",
            "f(copies.sort_by_key(|q| q.hash), a.resolution)",
        ] {
            assert_eq!(offences("src/upgrade/films.rs", read), 0, "{read}");
        }
        for (file, read) in [
            ("src/release.rs", "points.total(&a.kinds())"),
            ("src/releases.rs", "points.parts(&a.kinds())"),
            ("src/ui/pages/copy.rs", "points::shown_parts(&a, points)"),
        ] {
            assert_eq!(offences(file, read), 0, "shown or ranked there: {read}");
        }
    }

    /// Whether `before` ends inside the arguments of a call that orders by a key, such as
    /// `sort_by_key(|q| …`. It goes no further back than the function `before` ends in.
    fn orders_by_a_key(before: &str) -> bool {
        let function = before.rfind("\nfn ").max(before.rfind(" fn ")).unwrap_or(0);
        let mut closed = 0;
        for (at, c) in before[function..].char_indices().rev() {
            match c {
                ')' | ']' | '}' => closed += 1,
                '(' | '[' | '{' if closed > 0 => closed -= 1,
                '(' if before[..function + at].ends_with("_by_key") => return true,
                _ => {}
            }
        }
        false
    }

    /// Whether the field between `before`, which ends with the value it is read from, and `after`
    /// stands beside a comparison operator, alone or as the last of a tuple. A `min` is none: it
    /// caps what a file is served at.
    fn is_compared(before: &str, after: &str) -> bool {
        let after = after.trim_start_matches(|c: char| c == ')' || c.is_whitespace());
        let value = |c: char| c.is_alphanumeric() || "_.&*()".contains(c);
        let before = before.trim_end_matches(value).trim_end();
        const CALLS: [&str; 7] = [
            ".cmp(",
            ".partial_cmp(",
            ".max(",
            ".lt(",
            ".le(",
            ".gt(",
            ".ge(",
        ];
        ["==", "!=", "<", ">"]
            .iter()
            .chain(&CALLS)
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

    /// The files under `src` that hold a module declared in another file and marked `#[cfg(test)]`
    /// there.
    fn test_files(src: &std::path::Path) -> std::collections::HashSet<std::path::PathBuf> {
        let mut dirs = vec![src.to_path_buf()];
        let mut found = std::collections::HashSet::new();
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
                let root = path == src.join("mapper.rs") || path == src.join("main.rs");
                let children = if root || path.ends_with("mod.rs") {
                    dir.clone()
                } else {
                    path.with_extension("")
                };
                for name in test_mods(&std::fs::read_to_string(&path).unwrap()) {
                    found.insert(children.join(name).with_extension("rs"));
                }
            }
        }
        found
    }

    /// The modules that `src` declares under a `#[cfg(test)]` and that have a file of their own.
    fn test_mods(src: &str) -> Vec<&str> {
        src.split("#[cfg(test)]\n")
            .skip(1)
            .filter_map(|after| {
                let line = after.lines().next()?.trim_start();
                let (_, name) = line.split_once("mod ")?;
                name.strip_suffix(';')
            })
            .collect()
    }

    #[test]
    fn a_test_module_with_a_file_of_its_own_is_known_by_its_mark() {
        let src = "mod a;\n#[cfg(test)]\nmod b;\n#[cfg(test)]\npub(crate) mod c;\n\
                   #[cfg(test)]\nmod d {\n}\n#[cfg(test)]\nuse e::F;\nmod g;\n";
        assert_eq!(test_mods(src), ["b", "c"]);
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let tests = test_files(&src);
        for file in ["test_log.rs", "ui/browser.rs", "upgrade/films/tests.rs"] {
            assert!(tests.contains(&src.join(file)), "{file} holds only tests");
        }
        for file in ["upgrade/films.rs", "upgrade/mod.rs", "ui/mod.rs"] {
            assert!(!tests.contains(&src.join(file)), "{file} holds code");
        }
    }

    /// `src` without the items marked `#[cfg(test)]`, each from its mark to its end
    /// ([`end_of_item`]). A mark that a line comment names marks nothing.
    fn without_test_items(src: &str) -> String {
        const MARK: &str = "#[cfg(test)]";
        let mut out = String::new();
        let mut rest = 0;
        while let Some(found) = src[rest..].find(MARK) {
            let start = rest + found;
            let after = start + MARK.len();
            let line_start = src[..start].rfind('\n').map_or(0, |i| i + 1);
            if src[line_start..start].contains("//") {
                out.push_str(&src[rest..after]);
                rest = after;
            } else {
                out.push_str(&src[rest..start]);
                rest = end_of_item(src, after);
            }
        }
        out.push_str(&src[rest..]);
        out
    }

    /// Where the item that starts at `from` in `src` ends. A field of a struct or of a struct
    /// literal ends after its `,`, and anything else after its `;` or after the brace that closes
    /// it. Either ends before a `}` it did not open. What stands inside `(…)`, `[…]`, `{…}`, the
    /// `<…>` of a field, a literal or a line comment ends nothing.
    fn end_of_item(src: &str, from: usize) -> usize {
        let bytes = src.as_bytes();
        let field = is_field(&src[from..]);
        let (mut open, mut angles) = (0, 0);
        let mut i = from;
        while i < bytes.len() {
            let (before, next) = (bytes[i - 1], bytes.get(i + 1).copied().unwrap_or(b'\n'));
            match bytes[i] {
                b'/' if next == b'/' => {
                    i += src[i..].find('\n').unwrap_or(src.len() - i);
                }
                b'r' if matches!(next, b'"' | b'#')
                    && !before.is_ascii_alphanumeric()
                    && before != b'_' =>
                {
                    let hashes = src[i + 1..].bytes().take_while(|b| *b == b'#').count();
                    let text = i + 1 + hashes;
                    if bytes.get(text) == Some(&b'"') {
                        let close = format!("\"{}", "#".repeat(hashes));
                        i = text + 1 + src[text + 1..].find(&close).unwrap() + hashes;
                    }
                }
                b'"' => {
                    i += 1;
                    while bytes[i] != b'"' {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                }
                b'\'' if next == b'\\' => {
                    i += 3;
                    while bytes[i] != b'\'' {
                        i += 1;
                    }
                }
                b'\'' if bytes.get(i + 2) == Some(&b'\'') => i += 2,
                b',' if field && open == 0 && angles == 0 => return i + 1,
                b';' if !field && open == 0 => return i + 1,
                b'(' | b'[' | b'{' => open += 1,
                b'}' if open == 0 => return i,
                b')' | b']' | b'}' => {
                    open -= 1;
                    if !field && open == 0 && bytes[i] == b'}' {
                        return i + 1;
                    }
                }
                // An operator has a space after it (`a < b`), and an arrow is no bracket.
                b'<' if !next.is_ascii_whitespace() && !matches!(next, b'<' | b'=') => angles += 1,
                b'>' if angles > 0 && !matches!(before, b'-' | b'=') => angles -= 1,
                _ => {}
            }
            i += 1;
        }
        src.len()
    }

    /// Whether `item`, which can start with comments, other attributes and a visibility, is a field
    /// of a struct or of a struct literal: a name before a `:`, or a name alone.
    fn is_field(item: &str) -> bool {
        let mut item = item.trim_start();
        loop {
            item = if item.starts_with("//") {
                item.split_once('\n').map_or("", |(_, rest)| rest)
            } else if item.starts_with("#[") {
                after_attribute(item)
            } else {
                break;
            }
            .trim_start();
        }
        if let Some(rest) = item.strip_prefix("pub") {
            item = match rest.strip_prefix('(').and_then(|r| r.split_once(')')) {
                Some((_, rest)) => rest.trim_start(),
                None if rest.starts_with(' ') => rest.trim_start(),
                None => item,
            };
        }
        let name = |c: char| c.is_alphanumeric() || c == '_';
        let after = item.trim_start_matches(name).trim_start();
        item.starts_with(name)
            && (after.starts_with([',', '}'])
                || (after.starts_with(':') && !after.starts_with("::")))
    }

    /// What follows the attribute that `item` starts with, which ends at the `]` that closes it. A
    /// bracket inside a string closes nothing.
    fn after_attribute(item: &str) -> &str {
        let (mut open, mut quoted, mut escaped) = (0, false, false);
        for (at, c) in item.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '[' if !quoted => open += 1,
                ']' if !quoted => {
                    open -= 1;
                    if open == 0 {
                        return &item[at + 1..];
                    }
                }
                _ => {}
            }
        }
        ""
    }

    /// Each source holds one marked item between code that must stay. What is left of it must be the
    /// source without the lines from the mark to the end of the item.
    #[test]
    fn a_test_item_ends_where_the_code_after_it_begins() {
        let fields = [
            "count: usize,",
            "pub(crate) count: usize,",
            "/// A comment, with a comma.\n    #[serde(default)]\n    count: usize,",
            "rows: HashMap<u64, Vec<(u8, u8)>>,",
            "at: (u32, u32),",
            "of: [u8; 4],",
            "call: Box<dyn Fn(u8, u8) -> Result<u8, u8>>,",
            "count: 0,",
            "count,",
            "rows: HashMap::<u64, u8>::new(),",
            "row: Row { a: 1, b: [2, 3] }.with(4, 5),",
            "of: vec![1, 2],",
            "name: \"a, b } c\",",
            "name: \"a \\\", b\",",
            "name: r\"\\\",",
            "name: r#\"a\", b } c\"#,",
            "name: r##\"a\"#, b\"##,",
            "sign: ',',",
            "sign: '}',",
            "sign: '\\'',",
            "name: &'static str,",
            "at: [\n        1, // one, and }\n        2,\n    ],",
        ];
        for field in fields {
            let src = format!("struct S {{\n    a: A,\n    #[cfg(test)]\n    {field}\n    b: B,\n}}\nfn f() {{}}\n");
            let left = "struct S {\n    a: A,\n    \n    b: B,\n}\nfn f() {}\n";
            assert_eq!(without_test_items(&src), left, "{field}");
            // The last field, which may go without its comma.
            let last = field.strip_suffix(',').unwrap();
            for last in [field, last] {
                let src = format!("struct S {{ a: A, #[cfg(test)] {last} }}\nfn f() {{}}\n");
                let left = without_test_items(&src);
                assert_eq!(left.replace(' ', ""), "structS{a:A,}\nfnf(){}\n", "{last}");
            }
        }
        for item in [
            "use a::B;",
            "const A: [u8; 2] = [1, 2];",
            "type A = (B, C);",
            "let f = |a, b| a + b;",
            "self.a.add(1, B::C);",
            "fn a<T, U>(t: T, u: U) -> V\nwhere\n    T: A,\n    U: B,\n{\n    c(t, u);\n}",
            "#[derive(Debug, Clone)]\nstruct A {\n    b: B,\n    c: C,\n}",
            "mod tests {\n    const A: &str = \"} // {\";\n}",
            "#[derive(\n    Debug,\n    Clone,\n)]\nstruct A {\n    b: B,\n    c: C,\n}",
            "#[case(\"a]\", [1, 2],\n    3)]\nfn a() {\n    b(c, d);\n}",
        ] {
            let src = format!("fn f() {{}}\n#[cfg(test)]\n{item}\nfn g() {{}}\n");
            assert_eq!(
                without_test_items(&src),
                "fn f() {}\n\nfn g() {}\n",
                "{item}"
            );
        }
        let named = "/// Not `#[cfg(test)]`, so it stays.\nfn f() {}\n";
        assert_eq!(without_test_items(named), named);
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
