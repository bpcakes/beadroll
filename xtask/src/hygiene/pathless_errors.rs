use super::scan::code_only;

const NAMING: [&str; 2] = ["crates/beadroll-store/src/", "crates/beadroll-sync/src/"];

fn pathless(name: &str, text: &str) -> Vec<String> {
    if !NAMING.iter().any(|crate_src| name.starts_with(crate_src)) {
        return Vec::new();
    }
    let code = code_only(text);
    let bare = regex!(r"(?s)(?:::\s*bare\b|\bIoError\s*::\s*(?:\*|\{[^}]*\bbare\b))");
    let missing = regex!(r"(?s)\bIoError\s*\{[^}]*\bpath\s*:\s*None\b");
    let mut lines: Vec<usize> = bare
        .find_iter(&code)
        .chain(
            missing
                .find_iter(&code)
                .filter(|_| name != "crates/beadroll-store/src/error.rs"),
        )
        .map(|m| super::line_number(&code, m.start()))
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
    super::check_rust_sources("name the path with IoError::at:", pathless);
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

#[test]
fn the_error_definition_can_name_an_absent_path_but_cannot_call_bare() {
    let source = "let missing = IoError { path: None };\nlet make = IoError::bare;";
    let definition = "crates/beadroll-store/src/error.rs";
    let caller = "crates/beadroll-sync/src/error.rs";
    assert_eq!(pathless(definition, source), [format!("{definition}:2")]);
    assert_eq!(
        pathless(caller, source),
        [format!("{caller}:1"), format!("{caller}:2")]
    );
}
