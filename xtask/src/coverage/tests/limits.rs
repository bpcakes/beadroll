use crate::hygiene::scan::{TokenKind, scan};

struct Lexed {
    code: String,
    literals: Vec<String>,
}

fn lex(source: &str) -> Lexed {
    let (mut code, mut literals) = (String::with_capacity(source.len()), Vec::new());
    for token in scan(source) {
        match token.kind {
            TokenKind::Comment => {}
            TokenKind::String { content } => {
                literals.push(source[content].to_owned());
                code.push_str(&source[token.range]);
            }
            TokenKind::Code | TokenKind::Char => code.push_str(&source[token.range]),
        }
    }
    Lexed { code, literals }
}

fn is_bead_ulimit(text: &str) -> bool {
    text.contains("ulimit ") && text.contains("exec ") && !text.contains("exec dd")
}

fn problem(name: &str, source: &str) -> Option<String> {
    let lexed = lex(source);
    let runs = lexed
        .literals
        .iter()
        .filter(|text| is_bead_ulimit(text))
        .count();
    let takes = (lexed.code.lines())
        .filter(|line| !line.trim_start().starts_with("use ") && line.contains("UNPROFILED"))
        .count();
    (runs > takes).then(|| {
        format!("{name} runs bead under a ulimit {runs} time(s) and takes UNPROFILED {takes}")
    })
}

fn test_sources() -> Vec<(String, String)> {
    let listed = crate::hygiene::sources(&["crates/*.rs"], "crates/beadroll/tests/cli/support.rs");
    (listed.into_iter())
        .filter(|(name, _)| name.contains("/tests/"))
        .collect()
}

#[test]
fn every_test_that_runs_bead_under_a_limit_takes_unprofiled() {
    let sources = test_sources();
    assert!(sources.len() > 100, "{} files listed", sources.len());
    let runs: Vec<&str> = (sources.iter())
        .filter(|(_, text)| lex(text).literals.iter().any(|l| is_bead_ulimit(l)))
        .map(|(name, _)| name.as_str())
        .collect();
    assert!(
        runs.len() >= 2,
        "the scan found the files that limit bead: {runs:?}"
    );
    let problems: Vec<String> = (sources.iter())
        .filter_map(|(name, text)| problem(name, text))
        .collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn a_run_under_a_limit_is_found_however_it_is_written_and_a_use_in_code_is_wanted() {
    let sh = |literal: &str| {
        format!("fn f() {{ Command::new(\"/bin/sh\").args([\"-c\", {literal}]); }}")
    };
    let found = |source: &str| problem("t.rs", source).is_some();
    assert!(found(&sh(r#""ulimit -n 20; exec \"$@\"""#)));
    assert!(found(
        "let c = format!(\n    \"ulimit -f {blocks}; exec \\\"$@\\\"\",\n);"
    ));
    assert!(found(&sh(r##"r#"ulimit -f 5; exec "$@""#"##)));
    let run = sh(r#""ulimit -f 1; exec x""#);
    assert!(found(&format!(
        "fn g<'a>(q: &'a str) {{ let _ = ('\"', '\\'', '\\n'); {run} }}"
    )));
    assert!(!found(&sh(r#""ulimit -f 1; exec dd if=/dev/zero""#)));
    assert!(!found(
        r#"fn f() { assert!(ok, "ulimit -n {limit}: {}", out); }"#
    ));
    assert!(!found(
        "// \"ulimit -f 1; exec x\"\n/* \"ulimit -f 1; exec x\" */ fn f() {}"
    ));
    let run = sh(r#""ulimit -f 1; exec x""#);
    assert!(!found(&format!(
        "{run}\nfn h() {{ c.envs([UNPROFILED]); }}"
    )));
    assert!(found(&format!(
        "use t::UNPROFILED;\n/// takes UNPROFILED\n// UNPROFILED\n{run}"
    )));
    assert!(found(&format!(
        "{run}\n{run}\nfn h() {{ c.envs([UNPROFILED]); }}"
    )));
}

#[test]
fn stripping_the_use_from_the_real_helper_is_found() {
    let sources = test_sources();
    let (name, text) = sources
        .iter()
        .find(|(name, _)| name.ends_with("hardening/refusals_of_the_system.rs"))
        .expect("the system-refusal helpers module");
    assert!(problem(name, text).is_none());
    let stripped = format!(
        "/// Uses [`UNPROFILED`].\n{}",
        text.replace(".envs([UNPROFILED])", "")
            .replace("UNPROFILED, ", "")
    );
    assert!(problem(name, &stripped).is_some());
}
