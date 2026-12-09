use regex_lite::Regex;

use super::scan::code_only;

const NAMING: [&str; 2] = ["crates/beadroll-store/src/", "crates/beadroll-sync/src/"];
const SYNTHETIC_IO_MESSAGE: &str = "crates/beadroll-store/src/error.rs";

fn pathless(name: &str, text: &str) -> Vec<String> {
    if !NAMING.iter().any(|crate_src| name.starts_with(crate_src)) {
        return Vec::new();
    }
    let code = code_only(text);
    let bare_ref = Regex::new(r"(?s)(?:::\s*bare\b|\bIoError\s*::\s*(?:\*|\{[^}]*\bbare\b))")
        .expect("a valid pattern");
    let struct_literal =
        Regex::new(r"(?s)\bIoError\s*\{[^}]*\bpath\s*:\s*None\b").expect("a valid pattern");

    let mut lines: Vec<usize> = bare_ref
        .find_iter(&code)
        .map(|matched| code[..matched.start()].matches('\n').count() + 1)
        .collect();
    if name != SYNTHETIC_IO_MESSAGE {
        lines.extend(
            struct_literal
                .find_iter(&code)
                .map(|matched| code[..matched.start()].matches('\n').count() + 1),
        );
    }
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
    let text = concat!(
        "use beadroll_git::IoError::{at, bare};\n",
        "fn a() {\n",
        "    // IoError::bare(&e) in a comment and \"IoError::bare\" in a string\n",
        "    let _ = \"IoError::bare\";\n",
        "    file.write_all(data).map_err(|e| IoError::bare(&e))?;\n",
        "    file.write_all(data).map_err(IoError::bare)?;\n",
        "    let _ = IoError :: bare;\n",
        "    let _ = IoError { errno: None, strerror: String::new(), path: None };\n",
        "}\n",
    );
    assert_eq!(
        pathless("crates/beadroll-store/src/journal.rs", text),
        [
            "crates/beadroll-store/src/journal.rs:1",
            "crates/beadroll-store/src/journal.rs:5",
            "crates/beadroll-store/src/journal.rs:6",
            "crates/beadroll-store/src/journal.rs:7",
            "crates/beadroll-store/src/journal.rs:8",
        ]
    );
    assert!(pathless("crates/beadroll-git/src/runner.rs", text).is_empty());
    assert!(pathless("crates/beadroll/src/commands.rs", text).is_empty());
}
