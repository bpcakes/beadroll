use super::product::{is_test_only, product_source};

const NAMES: &str = "crates/beadroll-core/src/event.rs";

fn unnamed(name: &str, text: &str) -> Vec<String> {
    let product = name.starts_with("crates/") && name.contains("/src/");
    if !product || name.starts_with("crates/beadroll-test-support/") || is_test_only(name) {
        return Vec::new();
    }
    let compared = regex!(
        r#"\b(?:issue_type|status)\(\)\s*[=!]=\s*"|"\s*[=!]=\s*[\w.]+\.(?:issue_type|status)\(\)|\bmatches!\(\s*[\w.]+\.(?:issue_type|status)\(\),\s*"|\bwrite_status\([^;)]*""#
    );
    let spelled = regex!(r#""(?:in_progress|tombstone)"\s*(?:=>|\||\)|,|;)"#);
    if !compared.is_match(text) && !spelled.is_match(text) {
        return Vec::new();
    }
    let source = product_source(text);
    let mut found: Vec<usize> = (compared.find_iter(&source)).map(|at| at.start()).collect();
    if name != NAMES {
        found.extend(spelled.find_iter(&source).map(|at| at.start()));
    }
    found.sort_unstable();
    found.dedup_by_key(|at| super::line_number(text, *at));
    (found.into_iter())
        .map(|at| {
            let line = text[at..].lines().next().unwrap_or_default().trim();
            super::diagnostic(name, text, at, line)
        })
        .collect()
}

#[test]
fn statuses_and_issue_types_are_named_in_product_code() {
    super::check_rust_sources(
        "name these with event::status, event::issue_type or Issue::is_epic:",
        unnamed,
    );
}

#[test]
fn a_literal_status_or_type_is_found_and_a_named_one_is_not() {
    let text = "fn a(i: &Issue) -> bool { i.issue_type() == \"epic\" }\n\
                fn b(i: &Issue) -> bool { i.status() != \"open\" }\n\
                fn c(i: &Issue) -> bool { matches!(i.issue_type(), \"task\" | \"bug\") }\n\
                fn d(c: &C, i: &mut Issue) { c.write_status(i, \"open\", None, &[]); }\n\
                fn e(s: &str) -> Tone { match s { \"in_progress\" => X, _ => Y } }\n\
                fn f(i: &Issue) -> bool { i.is_epic() && i.status() == status::OPEN }\n\
                const HELP: &str = \"set in_progress or \\\"epic\\\" here\";\n\
                // i.status() == \"open\"\n\
                #[cfg(test)]\nmod tests { fn t(i: &Issue) -> bool { i.status() == \"open\" } }\n";
    let core = "crates/beadroll-core/src/query.rs";
    let lines: Vec<String> = (unnamed(core, text).iter())
        .map(|found| found.split(": ").next().expect("a place").to_owned())
        .collect();
    assert_eq!(
        lines,
        (1..=5).map(|n| format!("{core}:{n}")).collect::<Vec<_>>()
    );
    assert!(unnamed("crates/beadroll/tests/cli/compat.rs", text).is_empty());
}
