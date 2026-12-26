use std::collections::HashMap;

use super::product::{is_test_only, product_code};

/// Not beadroll-core: programs outside this repository read trackers and boards with it, so a
/// function without a caller here may still have one.
const INTERNAL: [&str; 3] = [
    "crates/beadroll-git/src/",
    "crates/beadroll-store/src/",
    "crates/beadroll-sync/src/",
];

/// What the tests of other crates look at or set up through a library. Another one belongs in
/// beadroll-test-support or under `#[cfg(test)]` instead.
const FOR_OTHER_CRATES_TESTS: [&str; 8] = [
    "active_segment",
    "build_board_event_batch",
    "check_attempt_target",
    "coordinated_for_answer",
    "emit_board_event",
    "load_board_projection_readonly",
    "validated_attempt_path",
    "write_attempt_file",
];

fn is_product(name: &str) -> bool {
    let source = name.contains("/src/") || name.starts_with("fuzz/");
    source && !name.starts_with("crates/beadroll-test-support/") && !is_test_only(name)
}

fn uncalled(sources: &[(String, String)]) -> Vec<String> {
    let exports = regex!(r"\bpub\s+use\s[^;]*;");
    let word = regex!(r"\b[a-z_][a-z0-9_]*\b");
    let defined = regex!(r"\bfn\s+([a-z_][a-z0-9_]*)");
    let public = regex!(r"\bpub\s+(?:const\s+|unsafe\s+)*fn\s+([a-z_][a-z0-9_]*)");
    let product: Vec<(&str, &str, String)> = (sources.iter())
        .filter(|(name, _)| is_product(name))
        .map(|(name, text)| (name.as_str(), text.as_str(), product_code(text)))
        .collect();
    let mut mentions: HashMap<&str, usize> = HashMap::new();
    let mut definitions: HashMap<&str, usize> = HashMap::new();
    for (_, _, code) in &product {
        let mut counted = 0;
        for export in exports.find_iter(code) {
            for found in word.find_iter(&code[counted..export.start()]) {
                *mentions.entry(found.as_str()).or_default() += 1;
            }
            counted = export.end();
        }
        for found in word.find_iter(&code[counted..]) {
            *mentions.entry(found.as_str()).or_default() += 1;
        }
        for found in defined.captures_iter(code) {
            let name = found.get(1).expect("the name").as_str();
            *definitions.entry(name).or_default() += 1;
        }
    }
    let mut found = Vec::new();
    for (name, text, code) in &product {
        if !INTERNAL.iter().any(|library| name.starts_with(library)) {
            continue;
        }
        for item in public.captures_iter(code) {
            let function = item.get(1).expect("the name");
            let called = mentions.get(function.as_str()) > definitions.get(function.as_str());
            if !called && !FOR_OTHER_CRATES_TESTS.contains(&function.as_str()) {
                found.push(super::diagnostic(
                    name,
                    text,
                    function.start(),
                    function.as_str(),
                ));
            }
        }
    }
    found
}

#[test]
fn every_public_function_of_an_internal_crate_has_a_caller_in_the_product() {
    let found = uncalled(&super::rust_sources());
    assert!(
        found.is_empty(),
        "only tests call these; delete them or keep them under #[cfg(test)]:\n{}",
        found.join("\n")
    );
}

#[test]
fn a_function_that_only_tests_or_exports_name_is_found() {
    let sources = [
        (
            "crates/beadroll-store/src/lib.rs",
            "pub use journal::{unused, used};\npub use journal::shown;",
        ),
        (
            "crates/beadroll-store/src/journal.rs",
            "pub fn used() {}\npub fn unused() {}\npub(crate) fn inner() {}\n\
             pub const fn shown() {}\n// unused()\n#[cfg(test)]\nmod t { fn t() { unused(); shown(); } }\n",
        ),
        ("crates/beadroll-core/src/board.rs", "pub fn channels() {}"),
        ("crates/beadroll/src/main.rs", "fn main() { used(); }"),
        ("crates/beadroll/tests/cli/main.rs", "fn t() { unused(); }"),
    ]
    .map(|(name, text)| (name.to_owned(), text.to_owned()));
    let journal = "crates/beadroll-store/src/journal.rs";
    assert_eq!(
        uncalled(&sources),
        [
            format!("{journal}:2: unused"),
            format!("{journal}:4: shown")
        ]
    );
}
