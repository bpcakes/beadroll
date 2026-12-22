const LIBRARIES: [&str; 2] = ["crates/beadroll-store/src/", "crates/beadroll-sync/src/"];

fn unnamed_boards(name: &str, text: &str) -> Vec<String> {
    if !LIBRARIES.iter().any(|library| name.starts_with(library)) {
        return Vec::new();
    }
    let advice = regex!(r"\brun `bead board sync`");
    (advice.find_iter(text))
        .map(|found| super::diagnostic(name, text, found.start(), found.as_str()))
        .collect()
}

#[test]
fn advice_to_sync_names_the_board() {
    super::check_rust_sources(
        "this syncs the default board; use BoardStore::sync_command:",
        unnamed_boards,
    );
}

#[test]
fn advice_without_a_board_is_found() {
    let text = "let a = \"dirty; run `bead board sync` first\";\n\
                let b = format!(\"dirty; run `{}` first\", store.sync_command());\n";
    let store = "crates/beadroll-store/src/boards/preflight.rs";
    assert_eq!(
        unnamed_boards(store, text),
        [format!("{store}:1: run `bead board sync`")]
    );
    assert!(unnamed_boards("crates/beadroll/src/commands/board/onboard.rs", text).is_empty());
}
