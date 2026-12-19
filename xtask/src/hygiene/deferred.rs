use super::scan::{TokenKind, code_only, scan};

const SYNC_SRC: &str = "crates/beadroll-sync/src/";
const ALLOWED: &str = "crates/beadroll-sync/src/tx/deferred.rs";

fn is_checked_path(name: &str) -> bool {
    name.starts_with(SYNC_SRC)
        && name != ALLOWED
        && !name.ends_with("/tests.rs")
        && !name.ends_with("_tests.rs")
        && !name.contains("/tests/")
}

fn parent_module_path(name: &str) -> Option<(String, &str)> {
    let (dir, file) = name.rsplit_once('/')?;
    let stem = file.strip_suffix(".rs")?;
    Some((format!("{dir}.rs"), stem))
}

fn declared_cfg_test_in_parent(parent_text: &str, stem: &str) -> bool {
    let code = code_only(parent_text);
    let mod_decl = regex!(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;");
    mod_decl
        .captures_iter(&code)
        .any(|cap| cap.get(1).is_some_and(|m| m.as_str() == stem))
}

fn is_cfg_test_only_file(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    if !base.starts_with("tests_") {
        return false;
    }
    let Some((parent_rel, stem)) = parent_module_path(name) else {
        return false;
    };
    let parent_abs = crate::workspace::root().join(parent_rel);
    let Ok(parent_text) = std::fs::read_to_string(parent_abs) else {
        return false;
    };
    declared_cfg_test_in_parent(&parent_text, stem)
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

fn strip_raw_ident_prefixes(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i + 2 < bytes.len() {
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary
            && bytes[i] == b'r'
            && bytes[i + 1] == b'#'
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            out[i] = b' ';
            out[i + 1] = b' ';
            i += 2;
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| code.to_owned())
}

fn direct_projection_reads_raw(name: &str, text: &str) -> Vec<String> {
    let scanned = strip_raw_ident_prefixes(&without_inline_test_modules(text));
    let store_import = regex!(
        r"(?s)\buse\s+(?:(?:::\s*)?\{[^;]*?\b|(?:::\s*)?)beadroll_store(?:\s+as\b|\s*::\s*[^;]*(?:\bprojection(?:_[a-z]+)?\b|\bboards(?:\s*(?:,|}|;|$)|\s+as\b|\s*::\s*(?:\*|\bself\s+as\b|\{[^}]*\bself\b))|\*|\bself\s+as\b))|\bextern\s+crate\s+(?:beadroll_store|beadroll_core)\b",
    );
    let core_board_alias = regex!(
        r"(?s)\buse\s+(?:(?:::\s*)?\{[^;]*?\b|(?:::\s*)?)beadroll_core(?:\s+as\b|\s*::\s*[^;]*(?:\b(?:BoardProjection|BoardJournal)\s+as\b|\bboard\s+as\b|\bboard\s*::\s*(?:\*|\{[^}]*\bself\s+as\b)))|\buse\s+[^;]*\b(?:BoardProjection|BoardJournal)\s+as\b",
    );
    let type_alias =
        regex!(r"(?s)\btype\s+\w+(?:\s*<[^>]*>)?\s*=\s*[^;]*\b(?:BoardProjection|BoardJournal)\b",);
    const REPLAY: &str = r"replay(?:_with_anchor|_up_to)?";
    let qualified = regex!(&format!(
        r"(?s)\bload_board_(?:projection|snapshot)_[a-z0-9_]+\b|\bbeadroll_store\s*::\s*(?:boards\s*::\s*)?projection(?:_[a-z]+)?\b|(?:<\s*[^>;]*\b)?BoardProjection\s*(?:>\s*)?::\s*decode\b|(?:<\s*[^>;]*\b)?BoardJournal\s*(?:>\s*)?::\s*{REPLAY}\b|::\s*into_board_projection\b|\.\s*into_board_projection\s*\(|\.\s*{REPLAY}\s*\(",
    ));
    let impl_header = regex!(r"(?s)\bimpl\b[^{;]*\b(?:BoardJournal|BoardProjection)\b[^{;]*\{");
    let self_dispatch = regex!(&format!(r"(?s)\bSelf\s*::\s*(?:{REPLAY}|decode)\b"));
    let imports: Vec<_> = store_import
        .find_iter(&scanned)
        .chain(core_board_alias.find_iter(&scanned))
        .chain(type_alias.find_iter(&scanned))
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
    for header in impl_header.find_iter(&scanned) {
        let open = header.end() - 1;
        let end = inline_module_end(text, open);
        for matched in self_dispatch.find_iter(&scanned[open..end]) {
            let start = open + matched.start();
            let stop = open + matched.end();
            found.push(super::diagnostic(
                name,
                text,
                start,
                text[start..stop].trim(),
            ));
        }
    }
    found.sort();
    found.dedup();
    found
}

fn direct_projection_reads(name: &str, text: &str) -> Vec<String> {
    if !is_checked_path(name) || is_cfg_test_only_file(name) {
        return Vec::new();
    }
    direct_projection_reads_raw(name, text)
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
               use beadroll_store::projection_hydrated;\n\
               use beadroll_store::projection_replayed;\n\
               use ::beadroll_store::projection;\n\
               use beadroll_store::{self as store};\n\
               use beadroll_store::*;\n\
               #[cfg(test)]\n\
               mod tests;\n\
               fn f(ws: &Workspace, maybe_ws: Option<&Workspace>) {\n\
                   let _ = beadroll_store::projection(ws);\n\
                   let _ = ::beadroll_store::projection_sourced(ws);\n\
                   let _ = beadroll_store::projection_hydrated(ws);\n\
                   let _ = beadroll_store::projection_replayed(ws);\n\
                   let _ = maybe_ws.map(beadroll_store::projection);\n\
                   let _ = ::beadroll_store::projection_sourced;\n\
               }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/ownership.rs", bad).len(),
        12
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
                     use beadroll_store::load_board_projection_locked_with_journal;\n\
                     use beadroll_store::boards as board_mod;\n\
                     use beadroll_store::boards;\n\
                     use beadroll_store::{BoardStore, boards};\n\
                     use beadroll_store::boards::{self, BoardBinding};\n\
                     use r#beadroll_store as bs;\n\
                     use {beadroll_store::load_board_projection_locked};\n\
                     use ::{beadroll_store as bs2};\n\
                     use beadroll_core::{board::BoardProjection as BP};\n\
                     use beadroll_core::board::{self as b, BoardEvent};\n\
                     use b::BoardProjection as P;\n\
                     extern crate beadroll_store as ext_bs;\n\
                     use beadroll_core as bc;\n\
                     type P = beadroll_core::board::BoardProjection;\n\
                     type J = BoardJournal;\n\
                     fn f(lock: &BoardWsLock<'_>, store: &BoardStore, j: &BoardJournal, raw: &[u8]) {\n\
                         let _ = beadroll_store :: load_board_projection_locked(lock);\n\
                         let _ = beadroll_store::r#load_board_projection_locked(lock);\n\
                         let _ = beadroll_store::boards::r#load_board_projection_readonly(store);\n\
                         let _ = beadroll_store::r#projection(ws);\n\
                         let _ = beadroll_store::boards::load_board_projection_readonly(store);\n\
                         let _ = ::beadroll_store::load_board_projection_locked_with_journal(lock);\n\
                         let _ = boards::load_board_projection_locked(lock);\n\
                         let _ = boards::r#load_board_projection_locked(lock);\n\
                         let _ = BoardProjection :: decode(raw);\n\
                         let _ = <BoardJournal>::replay(j);\n\
                         let _ = j . replay();\n\
                         let _ = BoardValidated::into_board_projection;\n\
                         let _ = <BoardValidated>::into_board_projection(v);\n\
                         let _ = <BoardValidated>::r#into_board_projection(v);\n\
                         let _ = AliasedValidated::into_board_projection(v);\n\
                         let _ = v.into_board_projection();\n\
                         let _ = v.r#into_board_projection();\n\
                     }\n\
                     trait Snap { fn snap(&self) -> BoardProjection; }\n\
                     impl Snap for BoardJournal { fn snap(&self) -> BoardProjection { Self::replay(self) } }\n\
                     trait Dec { fn dec(raw: &[u8]) -> Option<Self> where Self: Sized; }\n\
                     impl Dec for BoardProjection { fn dec(raw: &[u8]) -> Option<Self> { Self::r#decode(raw) } }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/board_tx/write.rs", bad_board).len(),
        36
    );
    assert!(direct_projection_reads(ALLOWED, bad_board).is_empty());
    // Real #[cfg(test)] mod tests_drops; is exempted, while an undeclared tests_sneaky.rs is NOT.
    assert!(
        direct_projection_reads(
            "crates/beadroll-sync/src/board_tx/tests_drops.rs",
            bad_board
        )
        .is_empty()
    );
    assert!(
        !direct_projection_reads(
            "crates/beadroll-sync/src/board_tx/tests_sneaky.rs",
            bad_board
        )
        .is_empty()
    );

    let ok_board = "use beadroll_core::board::{BoardJournal, BoardProjection};\n\
                    use beadroll_store::boards::BoardBinding;\n\
                    use beadroll_store::{BoardStore, BoardWsLock};\n\
                    // beadroll_store::load_board_projection_locked(lock)\n\
                    fn f(lock: &BoardWsLock<'_>, store: &BoardStore, deferred: &Deferred) {\n\
                        let _ = \"BoardProjection::decode(raw) j.replay()\";\n\
                        let _ = deferred.board_projection_locked(lock);\n\
                        let _ = deferred.board_projection_locked_report(lock);\n\
                        let held = deferred.hold_board_journal(BoardJournal::new(), store);\n\
                        let _ = deferred.replay_board_journal(held, store);\n\
                    }\n";
    assert!(
        direct_projection_reads("crates/beadroll-sync/src/board_tx/rekey.rs", ok_board).is_empty()
    );
}

#[test]
fn sync_snapshot_loads_and_historical_replays_require_deferred_ownership() {
    let path = "crates/beadroll-sync/src/board_tx/write.rs";
    for code in [
        "use beadroll_store::load_board_snapshot_readonly as read;",
        "let _ = beadroll_store::r#load_board_snapshot_readonly_with_policy(store, policy);",
        "let _ = load_board_snapshot_with_anchor_readonly(store, anchor);",
        "let _ = BoardJournal::replay_with_anchor;",
        "let _ = <BoardJournal>::r#replay_up_to(&journal, anchor);",
        "let _ = journal.replay_with_anchor(anchor);",
        "let _ = journal . r#replay_up_to(anchor);",
        "impl Replay for BoardJournal { fn f(&self) { Self::replay_with_anchor(self, anchor); } }",
    ] {
        assert_eq!(direct_projection_reads(path, code).len(), 1, "{code}");
        assert!(direct_projection_reads(ALLOWED, code).is_empty());
    }
    for code in [
        "let _ = deferred.replay_board_journal(held, store);",
        "let _ = unrelated.replay_queue();",
        "let _ = Other::replay_up_to(raw);",
        "// load_board_snapshot_readonly(store)",
        r#"let text = "journal.replay_up_to(anchor)";"#,
        "#[cfg(test)] mod tests { fn t() { load_board_snapshot_readonly(store); } }",
    ] {
        assert!(direct_projection_reads(path, code).is_empty(), "{code}");
    }
}
