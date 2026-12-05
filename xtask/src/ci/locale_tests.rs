//! The tests that need locales and git's German and French messages are ignored wherever those may
//! be missing, so that a machine without them reports them skipped rather than passed, and they
//! fail when run without them. Every push runs them where both are installed: nextest's `locales`
//! profile selects exactly the tests ignored for that reason, and the test job runs that profile's
//! ignored tests once the locales are installed.

use regex_lite::Regex;

use super::{job, read, step_with, workflow};

/// The attribute every test that needs locales and git's translations carries.
const IGNORED: &str =
    r#"#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]"#;

/// The tests of `path` (a test binary's source, from the repository's root) that carry
/// [`IGNORED`], named as nextest filters them: the modules of their file under the binary's root,
/// then the function.
fn ignored_in(path: &str, text: &str) -> Vec<String> {
    // crates/<crate>/tests/<binary>/<modules...>.rs, the binary's root being main.rs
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

/// The tests `filter`, a nextest filterset, names with `test(=NAME)`.
fn named(filter: &str) -> Vec<String> {
    let exact = Regex::new(r"test\(=([^)\s]+)\)").expect("a valid pattern");
    (exact.captures_iter(filter))
        .map(|found| found[1].to_owned())
        .collect()
}

/// The `default-filter` of nextest's `locales` profile in `settings`.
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
    let run = test[ran].join("\n");
    assert!(
        !run.contains("if:"),
        "the locale tests do not run on every system: {run}"
    );
}

/// A test's name is its file's modules under the binary's root, then the function; the root's
/// own tests have no module.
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
