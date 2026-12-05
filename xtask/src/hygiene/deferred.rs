use regex_lite::Regex;

const SYNC_SRC: &str = "crates/beadroll-sync/src/";
const ALLOWED: &str = "crates/beadroll-sync/src/tx/deferred.rs";

fn is_checked(name: &str) -> bool {
    name.starts_with(SYNC_SRC)
        && name != ALLOWED
        && !name.ends_with("/tests.rs")
        && !name.ends_with("_tests.rs")
        && !name.contains("/tests/")
}

fn without_inline_test_modules(text: &str) -> String {
    let start =
        Regex::new(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{").expect("regex");
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(found) = start.find(&text[cursor..]) {
        let block_start = cursor + found.start();
        let open = cursor + found.end() - 1;
        out.push_str(&text[cursor..block_start]);
        let end = inline_module_end(text, open);
        for ch in text[block_start..end].chars() {
            out.push(if ch == '\n' { '\n' } else { ' ' });
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn inline_module_end(text: &str, open: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                let mut comment = 1usize;
                while index < bytes.len() && comment > 0 {
                    if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                        comment += 1;
                        index += 2;
                    } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        comment -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
            }
            b'"' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' {
                        index += 2;
                        continue;
                    }
                    let done = bytes[index] == b'"';
                    index += 1;
                    if done {
                        break;
                    }
                }
            }
            b'\'' if bytes.get(index + 2) == Some(&b'\'') => {
                index += 3;
            }
            b'\''
                if bytes.get(index + 1) == Some(&b'\\') && bytes.get(index + 3) == Some(&b'\'') =>
            {
                index += 4;
            }
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth -= 1;
                index += 1;
                if depth == 0 {
                    return index;
                }
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

fn direct_projection_reads(name: &str, text: &str) -> Vec<String> {
    if !is_checked(name) {
        return Vec::new();
    }
    let scanned = without_inline_test_modules(text);
    let import = Regex::new(
        r"(?s)\buse\s+(?:::)?beadroll_store(?:\s+as\b|::[^;]*(?:\bprojection(?:_sourced)?\b|\*|\bself\s+as\b))",
    )
    .expect("regex");
    let qualified = Regex::new(r"\bbeadroll_store::projection(?:_sourced)?\b").expect("regex");
    let mut found = Vec::new();
    let mut import_spans = Vec::new();
    for matched in import.find_iter(&scanned) {
        import_spans.push(matched.range());
        let line = scanned[..matched.start()].matches('\n').count() + 1;
        found.push(format!("{name}:{line}: {}", matched.as_str().trim()));
    }
    for matched in qualified.find_iter(&scanned) {
        if import_spans
            .iter()
            .any(|span| span.start <= matched.start() && matched.end() <= span.end)
        {
            continue;
        }
        let line = scanned[..matched.start()].matches('\n').count() + 1;
        found.push(format!("{name}:{line}: {}", matched.as_str().trim()));
    }
    found.sort();
    found.dedup();
    found
}

#[test]
fn sync_loads_projections_only_through_deferred() {
    let found: Vec<String> = (super::rust_sources().iter())
        .flat_map(|(name, text)| direct_projection_reads(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "load projections in beadroll-sync through tx::Deferred:\n{}",
        found.join("\n")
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
              fn f(ws: &Workspace, deferred: &Deferred) {\n\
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

    let after_inline = "#[cfg(test)]\n\
                        mod tests {\n\
                            use beadroll_store::projection;\n\
                            /* { /* { */ */\n\
                            fn t() { let _ = \"{\"; }\n\
                        }\n\
                        fn prod(ws: &Workspace) { let _ = beadroll_store::projection(ws); }\n";
    assert_eq!(
        direct_projection_reads("crates/beadroll-sync/src/tx/writes.rs", after_inline),
        ["crates/beadroll-sync/src/tx/writes.rs:7: beadroll_store::projection"]
    );
}
