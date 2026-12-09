use std::collections::BTreeMap;

use regex_lite::Regex;

fn split(name: &str, text: &str) -> Vec<String> {
    let line = Regex::new(
        r"(?m)^use ([a-z_][a-z0-9_]*(?:::[a-z_][a-z0-9_]*)*)::(?:\{[^{}]*\}|[A-Za-z_][A-Za-z0-9_]*(?: as [A-Za-z_][A-Za-z0-9_]*)?);",
    )
    .expect("a valid pattern");
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut found = Vec::new();
    for import in line.captures_iter(text) {
        let whole = import.get(0).expect("the match");
        let before = text[..whole.start()].trim_end_matches('\n');
        if before
            .rsplit('\n')
            .next()
            .is_some_and(|line| line.starts_with("#["))
        {
            continue;
        }
        let module = import.get(1).expect("the module").as_str();
        let count = seen.entry(module).or_default();
        *count += 1;
        if *count > 1 {
            let at = text[..whole.start()].matches('\n').count() + 1;
            found.push(format!("{name}:{at}: {module}"));
        }
    }
    found
}

#[test]
fn a_modules_items_are_imported_in_one_line() {
    let found: Vec<String> = (super::rust_sources().iter())
        .flat_map(|(name, text)| split(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "merge these into the module's other import:\n{}",
        found.join("\n")
    );
}

#[test]
fn a_second_line_for_one_module_is_found() {
    let text = "use a::b::{C, d};\nuse a::b::E;\nuse a::c::F;\npub use a::b::G;\n\
                #[cfg(test)]\nuse a::b::H;\nuse a::b::{i::{J}, K};\n";
    assert_eq!(split("x.rs", text), ["x.rs:2: a::b"]);
}
