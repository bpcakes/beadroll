use super::product::{is_test_only, product_code};

const BOARDS: [&str; 2] = [
    "crates/beadroll-sync/src/board_sync",
    "crates/beadroll-sync/src/board_tx",
];

fn is_of_boards(name: &str) -> bool {
    let mut rests = BOARDS.iter().filter_map(|module| name.strip_prefix(module));
    rests.any(|rest| rest == ".rs" || rest.starts_with('/'))
}

fn links_named(name: &str, text: &str) -> Vec<String> {
    if !is_of_boards(name) || is_test_only(name) {
        return Vec::new();
    }
    let link = regex!(r"\bLink\b");
    (link.find_iter(&product_code(text)))
        .map(|found| super::diagnostic(name, text, found.start(), found.as_str()))
        .collect()
}

#[test]
fn boards_reach_a_remote_only_through_their_transport() {
    super::check_rust_sources(
        "a board may be on something else than git; open it through a Transport:",
        links_named,
    );
}

#[test]
fn a_link_is_found_in_the_product_code_of_boards_only() {
    let text = "use crate::link::{Git, Link};\n// a Link\nlet by = BoardLink::Issue;\n\
                #[cfg(test)]\nmod tests { use crate::link::Link; }\n";
    for board in ["board_sync/pull.rs", "board_sync.rs", "board_tx.rs"] {
        let board = format!("crates/beadroll-sync/src/{board}");
        assert_eq!(links_named(&board, text), [format!("{board}:1: Link")]);
    }
    for other in ["synchronise.rs", "board_syncing.rs"] {
        let other = format!("crates/beadroll-sync/src/{other}");
        assert!(links_named(&other, text).is_empty());
    }
}
