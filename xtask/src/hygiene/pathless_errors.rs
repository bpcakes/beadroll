use regex_lite::Regex;

use super::scan::code_only;

const NAMING: [&str; 2] = ["crates/beadroll-store/src/", "crates/beadroll-sync/src/"];

fn pathless(name: &str, text: &str) -> Vec<String> {
    if !NAMING.iter().any(|crate_src| name.starts_with(crate_src)) {
        return Vec::new();
    }
    let code = code_only(text);
    let pattern = if name == "crates/beadroll-store/src/error.rs" {
        r"(?s)(?:::\s*bare\b|\bIoError\s*::\s*(?:\*|\{[^}]*\bbare\b))"
    } else {
        r"(?s)(?:::\s*bare\b|\bIoError\s*::\s*(?:\*|\{[^}]*\bbare\b)|\bIoError\s*\{[^}]*\bpath\s*:\s*None\b)"
    };
    let mut lines: Vec<usize> = Regex::new(pattern)
        .expect("a valid pattern")
        .find_iter(&code)
        .map(|m| code[..m.start()].matches('\n').count() + 1)
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
        .into_iter()
        .map(|line| format!("{name}:{line}"))
        .collect()
}

#[test]
fn the_store_and_sync_name_the_path_of_every_os_error() {
    let found: Vec<String> = (super::rust_sources().iter())
        .flat_map(|(name, text)| pathless(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "name the path with IoError::at:\n{}",
        found.join("\n")
    );
}

#[test]
fn direct_and_function_pointer_pathless_errors_are_found() {
    let text = "use beadroll_git::IoError::{at, bare};\n\
                // IoError::bare(&e) and \"IoError::bare\"\n\
                fn a() { let _ = \"IoError::bare\"; }\n\
                fn b() { f().map_err(|e| IoError::bare(&e)).map_err(IoError::bare); }\n\
                fn c() { let _ = (IoError :: bare, IoError { path: None }); }\n";
    assert_eq!(
        pathless("crates/beadroll-store/src/journal.rs", text),
        [1, 4, 5].map(|n| format!("crates/beadroll-store/src/journal.rs:{n}"))
    );
    assert!(pathless("crates/beadroll-git/src/runner.rs", text).is_empty());
    assert!(pathless("crates/beadroll/src/commands.rs", text).is_empty());
}
