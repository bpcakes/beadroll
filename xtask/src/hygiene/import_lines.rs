use std::collections::BTreeMap;

fn split(name: &str, text: &str) -> Vec<String> {
    let line = regex!(
        r"(?m)^use ([a-z_][a-z0-9_]*(?:::[a-z_][a-z0-9_]*)*)::(?:\{[^{}]*\}|[A-Za-z_][A-Za-z0-9_]*(?: as [A-Za-z_][A-Za-z0-9_]*)?);",
    );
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
            found.push(super::diagnostic(name, text, whole.start(), module));
        }
    }
    found
}

#[test]
fn a_modules_items_are_imported_in_one_line() {
    super::check_rust_sources("merge these into the module's other import:", split);
}

#[test]
fn a_second_line_for_one_module_is_found() {
    let text = "use a::b::{C, d};\nuse a::b::E;\nuse a::c::F;\npub use a::b::G;\n\
                #[cfg(test)]\nuse a::b::H;\nuse a::b::{i::{J}, K};\n";
    assert_eq!(split("x.rs", text), ["x.rs:2: a::b"]);
}
