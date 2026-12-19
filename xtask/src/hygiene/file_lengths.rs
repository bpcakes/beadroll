const LIMIT: usize = 1_600;

fn too_long<'s>(sources: impl IntoIterator<Item = (&'s str, &'s str)>) -> Vec<String> {
    sources
        .into_iter()
        .map(|(name, text)| (name, text.lines().count()))
        .filter(|&(_, lines)| lines > LIMIT)
        .map(|(name, lines)| format!("{name}: {lines} lines"))
        .collect()
}

#[test]
fn no_source_is_past_the_line_to_split_it() {
    let sources = super::rust_sources();
    let found = too_long(
        sources
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str())),
    );
    assert!(
        found.is_empty(),
        "split these by subject:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_limit_counts_lines() {
    let at = "x\n".repeat(LIMIT);
    let over = format!("{at}y");
    assert!(too_long([("a.rs", at.as_str()), ("b.rs", at.trim_end())]).is_empty());
    assert_eq!(
        too_long([("c.rs", over.as_str())]),
        [format!("c.rs: {} lines", LIMIT + 1)]
    );
}
