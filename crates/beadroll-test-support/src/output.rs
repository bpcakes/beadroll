pub fn uncoloured(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\u{1b}[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after
            .find(|c: char| !(c.is_ascii_digit() || c == ';'))
            .unwrap_or(after.len());
        assert!(
            after[end..].starts_with('m'),
            "not a colour code: {:?}",
            rest.chars().take(100).collect::<String>()
        );
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}
