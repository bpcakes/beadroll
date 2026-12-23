use super::product::{is_test_only, product_code};
use super::scan::code_only;

const LIBRARIES: [&str; 4] = [
    "crates/beadroll-core/src/",
    "crates/beadroll-git/src/",
    "crates/beadroll-store/src/",
    "crates/beadroll-sync/src/",
];

const CLOCK: &str = "crates/beadroll-store/src/settings.rs";

const GIT_STARTERS: [&str; 3] = [
    "crates/beadroll-git/src/runner.rs",
    "crates/beadroll-test-support/src/sandbox.rs",
    "xtask/src/workspace.rs",
];

const ENVIRONMENT_READERS: [&str; 2] = [
    "crates/beadroll-test-support/src/",
    "crates/beadroll/src/cli/env.rs",
];

fn ambient_reads(name: &str, text: &str) -> Vec<String> {
    let Some(library) = LIBRARIES.iter().find(|library| name.starts_with(**library)) else {
        return Vec::new();
    };
    if is_test_only(name) {
        return Vec::new();
    }
    let code = product_code(text);
    let process = regex!(
        r"\bstd\s*::\s*env\b|\benv\s*::\s*(?:vars?(?:_os)?|args(?:_os)?|(?:current|temp|home)_dir|current_exe)\b"
    );
    let clock = regex!(r"\bSystemTime\s*::\s*now\b");
    let system = regex!(
        r"\bstd\s*::\s*(?:env|fs|net|process|thread|time)\b|\bstd\s*::\s*\{[^;]*\b(?:env|fs|net|process|thread|time)\b"
    );
    let mut rules = vec![process];
    if name != CLOCK {
        rules.push(clock);
    }
    if *library == LIBRARIES[0] {
        rules.push(system);
    }
    let mut found: Vec<String> = (rules.iter())
        .flat_map(|rule| rule.find_iter(&code))
        .map(|read| super::diagnostic(name, text, read.start(), read.as_str()))
        .collect();
    found.sort();
    found.dedup();
    found
}

fn git_started(name: &str, text: &str) -> Vec<String> {
    if GIT_STARTERS.contains(&name) {
        return Vec::new();
    }
    let starts = regex!(r#"\bCommand::new\(\s*"git"\s*\)"#);
    (starts.find_iter(text))
        .map(|start| super::diagnostic(name, text, start.start(), start.as_str()))
        .collect()
}

fn environment_copied(name: &str, text: &str) -> Vec<String> {
    if (ENVIRONMENT_READERS.iter()).any(|reader| name.starts_with(reader)) {
        return Vec::new();
    }
    let whole = regex!(r"\benv\s*::\s*vars(?:_os)?\s*\(");
    (whole.find_iter(&code_only(text)))
        .map(|read| super::diagnostic(name, text, read.start(), read.as_str()))
        .collect()
}

#[test]
fn libraries_are_given_the_environment_the_directory_and_the_clock() {
    super::check_rust_sources(
        "read these in beadroll::cli and pass them down in Settings or Env:",
        ambient_reads,
    );
}

#[test]
fn the_product_its_tests_and_xtask_each_start_git_in_one_place() {
    super::check_rust_sources(
        "start git through Env::git, git_command in tests, or workspace::git in xtask:",
        git_started,
    );
}

#[test]
fn tests_and_tools_share_one_filter_of_the_callers_environment() {
    super::check_rust_sources(
        "take isolated_git_env or scrubbed_env from beadroll-test-support:",
        environment_copied,
    );
}

#[test]
fn ambient_reads_are_found_in_product_code_only() {
    let text = "use std::env;\nfn a() { env::var_os(\"HOME\"); }\n\
                fn b() { std::time::SystemTime::now(); }\nfn c() { std :: env :: current_dir(); }\n\
                // std::env::var\nfn d(env: &Env) { env.var(\"HOME\"); crate::env::parse(); }\n\
                #[cfg(test)]\nmod tests { fn e() { std::env::temp_dir(); } }\n";
    let lines = |name: &str| ambient_reads(name, text);
    let sync = "crates/beadroll-sync/src/link.rs";
    assert_eq!(
        lines(sync),
        [
            format!("{sync}:1: std::env"),
            format!("{sync}:2: env::var_os"),
            format!("{sync}:3: SystemTime::now"),
            format!("{sync}:4: std :: env"),
        ]
    );
    assert_eq!(lines(CLOCK).len(), 3);
    assert_eq!(lines("crates/beadroll-core/src/time.rs").len(), 5);
    assert!(lines("crates/beadroll/src/cli.rs").is_empty());
    assert!(lines("crates/beadroll-sync/src/tx/tests.rs").is_empty());
}

#[test]
fn git_started_by_hand_is_found_in_tests_too() {
    let git = format!("Command::new(\"{}\")", "git");
    let text = format!("fn a() {{ std::process::{git}.output(); }}\nfn b() {{ env.git([]); }}\n");
    let test = "crates/beadroll/tests/cli/children.rs";
    assert_eq!(git_started(test, &text), [format!("{test}:1: {git}")]);
    assert!(git_started(GIT_STARTERS[0], &text).is_empty());
    assert_eq!(git_started("xtask/src/timing.rs", &text).len(), 1);
}

#[test]
fn a_copy_of_the_callers_environment_is_found_and_one_variable_is_not() {
    let text = "let a = std::env::vars_os().filter(kept);\nlet b = std::env::var_os(\"PATH\");\n\
                // std::env::vars()\nlet c = env::vars();\n";
    let test = "crates/beadroll-sync/src/tests.rs";
    assert_eq!(
        environment_copied(test, text),
        [
            format!("{test}:1: env::vars_os("),
            format!("{test}:4: env::vars("),
        ]
    );
    assert!(environment_copied(ENVIRONMENT_READERS[1], text).is_empty());
}
