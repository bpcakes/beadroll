use super::scan::{TokenKind, code_only, scan};

const SYNC_SRC: &str = "crates/beadroll-sync/src/";
const ALLOWED: &str = "crates/beadroll-sync/src/tx/deferred.rs";

fn is_checked(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    name.starts_with(SYNC_SRC)
        && name != ALLOWED
        && !name.ends_with("/tests.rs")
        && !name.ends_with("_tests.rs")
        && !base.starts_with("tests_")
        && !name.contains("/tests/")
}

fn without_inline_test_modules(text: &str) -> String {
    let code = code_only(text);
    let start = regex!(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{");
    let mut out = String::with_capacity(code.len());
    let mut cursor = 0;
    while let Some(found) = start.find(&code[cursor..]) {
        let block_start = cursor + found.start();
        let open = cursor + found.end() - 1;
        out.push_str(&code[cursor..block_start]);
        let end = inline_module_end(text, open);
        for byte in code[block_start..end].bytes() {
            out.push(if byte == b'\n' { '\n' } else { ' ' });
        }
        cursor = end;
    }
    out.push_str(&code[cursor..]);
    out
}

fn inline_module_end(text: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for token in scan(&text[open..]) {
        if token.kind != TokenKind::Code {
            continue;
        }
        for (offset, byte) in text[open + token.range.start..open + token.range.end]
            .bytes()
            .enumerate()
        {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return open + token.range.start + offset + 1;
                    }
                }
                _ => {}
            }
        }
    }
    text.len()
}

fn direct_projection_reads(name: &str, text: &str) -> Vec<String> {
    if !is_checked(name) {
        return Vec::new();
    }
    let scanned = without_inline_test_modules(text);
    let store_import = regex!(
        r"(?s)\buse\s+(?:::)?beadroll_store(?:\s+as\b|::[^;]*(?:\bprojection(?:_sourced)?\b|\bload_board_projection_[a-z_]+\b|\bboards\b|\*|\bself\s+as\b))",
    );
    let core_board_alias = regex!(
        r"(?s)\buse\s+(?:::)?beadroll_core::board\b[^;]*\b(?:BoardProjection|BoardJournal)\s+as\b",
    );
    let qualified = regex!(
        r"\bbeadroll_store::(?:boards::)?(?:projection(?:_sourced)?|load_board_projection_[a-z_]+)\b|\bBoardProjection::decode\b|\bBoardJournal::replay\b|\.replay\s*\(",
    );
    let imports: Vec<_> = store_import
        .find_iter(&scanned)
        .chain(core_board_alias.find_iter(&scanned))
        .collect();
    let direct = qualified.find_iter(&scanned).filter(|matched| {
        !imports
            .iter()
            .any(|span| span.start() <= matched.start() && matched.end() <= span.end())
    });
    let mut found: Vec<_> = imports
        .iter()
        .copied()
        .chain(direct)
        .map(|matched| super::diagnostic(name, text, matched.start(), text[matched.range()].trim()))
        .collect();
    found.sort();
    found.dedup();
    found
}

#[test]
fn sync_loads_projections_only_through_deferred() {
    super::check_rust_sources(
        "load tracker and board projections in beadroll-sync through tx::Deferred:",
        direct_projection_reads,
    );
}

#[test]
fn direct_projection_reads_are_caught_outside_deferred() {
    let bad = "use beadroll_store::{Workspace, projection_sourced};\n\
               use ::beadroll_store::projection;\n\
               use beadroll_store::{self as store};\n\
               use beadroll_store::*;\n\
               #[cfg(test)]\n\
               mod tests;\n\
               fn f(ws: &Workspace, maybe_ws: Option<&Workspace>) {\n\
                   let _ = beadroll_store::projection(ws);\n\
                   let _ = ::beadroll_store::projection_sourced(ws);\n\
                   let _ = maybe_ws.map(beadroll_store::projection);\n\
                   let _ = ::beadroll_store::projection_sourced;\n\
               }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/ownership.rs", bad).len(),
        8
    );
    assert!(direct_projection_reads(ALLOWED, bad).is_empty());
    assert!(direct_projection_reads("crates/beadroll-sync/src/tx/tests.rs", bad).is_empty());
    assert!(direct_projection_reads("crates/beadroll/src/commands/info.rs", bad).is_empty());

    let ok = "use beadroll_store::{Sourced, Workspace};\n\
              // use beadroll_store::projection; and beadroll_store::projection(ws)\n\
              /* use beadroll_store::projection_sourced; beadroll_store::projection_sourced(ws) */\n\
              fn f(ws: &Workspace, deferred: &Deferred) {\n\
                  let _ = \"use beadroll_store::projection; beadroll_store::projection(ws)\";\n\
                  let _ = r#\"beadroll_store::projection_sourced(ws)\"#;\n\
                  let _ = deferred.projection(ws);\n\
                  let _ = deferred.projection_sourced(ws);\n\
                  let _ = Deferred::projection(deferred, ws);\n\
                  let _ = Deferred::projection_sourced(deferred, ws);\n\
                  let _ = other::projection(ws);\n\
                  let _ = projection(ws);\n\
                  let _ = sourced.into_projection();\n\
              }\n\
              #[cfg(test)]\n\
              mod tests {\n\
                  use beadroll_store::projection;\n\
                  fn helper(ws: &super::Workspace) {\n\
                      let _ = \"{\";\n\
                      let _ = projection(ws);\n\
                  }\n\
              }\n";
    assert!(direct_projection_reads("crates/beadroll-sync/src/tx.rs", ok).is_empty());

    let fake_mod_in_string = "fn prod(ws: &Workspace) {\n\
                                  let _ = \"#[cfg(test)] mod fake {\";\n\
                                  let _ = beadroll_store::projection(ws);\n\
                              }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/tx/writes.rs", fake_mod_in_string),
        ["crates/beadroll-sync/src/tx/writes.rs:3: beadroll_store::projection"]
    );

    let after_inline = "#[cfg(test)]\n\
                        mod tests {\n\
                            use beadroll_store::projection;\n\
                            /* { /* { */ */\n\
                            fn t() {\n\
                                let _ = (\"{\", r#\"a \"{\" b\"#, r##\"c \"# \"{\" d\"##, '\\u{7b}', '\\x7b', 'é');\n\
                            }\n\
                        }\n\
                        fn prod(ws: &Workspace) { let _ = beadroll_store::projection(ws); }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/tx/writes.rs", after_inline),
        ["crates/beadroll-sync/src/tx/writes.rs:9: beadroll_store::projection"]
    );
}

#[test]
fn direct_board_projection_reads_and_replays_are_caught_outside_deferred() {
    let bad_board = "use beadroll_store::load_board_projection_locked;\n\
                     use beadroll_store::{BoardStore, load_board_projection_readonly};\n\
                     use beadroll_store::load_board_projection_locked_report;\n\
                     use beadroll_store::boards as board_mod;\n\
                     use beadroll_core::board::BoardProjection as BP;\n\
                     use beadroll_core::board::BoardJournal as BJ;\n\
                     fn f(lock: &BoardWsLock<'_>, store: &BoardStore, j: &BoardJournal, raw: &[u8]) {\n\
                         let _ = beadroll_store::load_board_projection_locked(lock);\n\
                         let _ = beadroll_store::boards::load_board_projection_readonly(store);\n\
                         let _ = ::beadroll_store::load_board_projection_locked_report(lock);\n\
                         let _ = BoardProjection::decode(raw);\n\
                         let _ = BoardJournal::replay(j);\n\
                         let _ = j.replay();\n\
                     }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/board_tx/write.rs", bad_board).len(),
        12
    );
    assert!(direct_projection_reads(ALLOWED, bad_board).is_empty());
    assert!(
        direct_projection_reads(
            "crates/beadroll-sync/src/board_tx/tests_drops.rs",
            bad_board
        )
        .is_empty()
    );

    let ok_board = "use beadroll_core::board::{BoardJournal, BoardProjection};\n\
                    use beadroll_store::{BoardStore, BoardWsLock};\n\
                    // beadroll_store::load_board_projection_locked(lock)\n\
                    fn f(lock: &BoardWsLock<'_>, store: &BoardStore, deferred: &Deferred) {\n\
                        let _ = \"BoardProjection::decode(raw) j.replay()\";\n\
                        let _ = deferred.board_projection_locked(lock);\n\
                        let _ = deferred.board_projection_locked_report(lock);\n\
                        let held = deferred.hold_board_journal(BoardJournal::new());\n\
                        let _ = deferred.replay_board_journal(held, store);\n\
                    }\n";
    assert!(
        direct_projection_reads("crates/beadroll-sync/src/board_tx/rekey.rs", ok_board).is_empty()
    );
}
