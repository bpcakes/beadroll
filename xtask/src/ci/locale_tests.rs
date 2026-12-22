use super::{captures, job, read, step_with, workflow};

const IGNORED: &str =
    r#"#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]"#;

fn ignored_in(path: &str, text: &str) -> Vec<String> {
    let file = path.strip_suffix(".rs").unwrap_or(path);
    let below: Vec<&str> = file.split('/').skip(4).collect();
    let modules = if below == ["main"] {
        String::new()
    } else {
        below.join("::")
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if line.trim() != IGNORED {
            continue;
        }
        let function = (lines[at..].iter())
            .find_map(|line| line.trim().strip_prefix("fn "))
            .and_then(|rest| rest.split('(').next())
            .unwrap_or_else(|| panic!("{path}: no function after {IGNORED}"));
        found.push(if modules.is_empty() {
            function.to_owned()
        } else {
            format!("{modules}::{function}")
        });
    }
    found
}

fn named(filter: &str) -> Vec<String> {
    captures(filter, r"test\(=([^)\s]+)\)")
}

fn locales_profile(settings: &str) -> &str {
    let (_, profile) = (settings.split_once("\n[profile.locales]\n"))
        .expect(".config/nextest.toml has no locales profile");
    let (_, filter) = (profile.split_once("default-filter = \"\"\""))
        .expect("the locales profile has no default-filter");
    filter.split("\"\"\"").next().unwrap_or_default()
}

#[test]
fn the_locales_profile_runs_every_test_ignored_for_locales() {
    let pathspec = "crates/*/tests/*.rs";
    let expected = "crates/beadroll/tests/cli/hardening/translated_git.rs";
    let mut ignored: Vec<String> = (crate::hygiene::sources(&[pathspec], expected).iter())
        .flat_map(|(path, text)| ignored_in(path, text))
        .collect();
    ignored.sort();
    assert!(!ignored.is_empty(), "no test is ignored for its locales");
    let mut profiled = named(locales_profile(&read(".config/nextest.toml")));
    profiled.sort();
    assert_eq!(
        profiled, ignored,
        "the locales profile and the tests ignored for their locales differ"
    );
}

#[test]
fn every_push_runs_the_locale_tests_once_their_locales_are_installed() {
    let every_push = workflow(".github/workflows/rust.yml");
    let (_, test) = job(&every_push, "test");
    let installed = step_with(&test, &["sudo localedef"]);
    let ran = step_with(
        &test,
        &[
            "run: cargo nextest run",
            "--profile locales",
            "--run-ignored only",
        ],
    );
    assert!(
        installed < ran,
        "the locale tests run before their locales are installed"
    );
    let installs = test[installed].join("\n");
    assert!(installs.contains("if: runner.os == 'Linux' && matrix.shard == matrix.total"));
    for locale in [
        "de_DE.UTF-8",
        "fr_FR.UTF-8",
        "en_US.UTF-8",
        "fr_FR.ISO-8859-1",
        "en_US.ISO-8859-1",
        "en_US.US-ASCII",
    ] {
        assert!(installs.contains(locale), "{locale} is not installed");
    }
    assert!(
        test[ran]
            .iter()
            .any(|line| line.trim() == "if: matrix.shard == matrix.total"),
        "the last shard on each system must run the locale tests"
    );
}

#[test]
fn an_ignored_test_is_named_as_nextest_filters_it() {
    let text = format!("#[test]\n{IGNORED}\nfn needs_them() {{\n}}\n#[test]\nfn other() {{}}\n");
    assert_eq!(
        ignored_in("crates/beadroll/tests/cli/hardening/x.rs", &text),
        ["hardening::x::needs_them"]
    );
    assert_eq!(
        ignored_in("crates/beadroll/tests/cli/main.rs", &text),
        ["needs_them"]
    );
    assert_eq!(
        named("test(=a::b) \\\n    | test(=c::d) | test(/^e/)"),
        ["a::b", "c::d"]
    );
}
