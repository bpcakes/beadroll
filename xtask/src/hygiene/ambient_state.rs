use super::product::{is_test_only, product_code};

const LIBRARIES: [&str; 4] = [
    "crates/beadroll-core/src/",
    "crates/beadroll-git/src/",
    "crates/beadroll-store/src/",
    "crates/beadroll-sync/src/",
];

const CLOCK: &str = "crates/beadroll-store/src/settings.rs";

const GIT_STARTERS: [&str; 2] = [
    "crates/beadroll-git/src/runner.rs",
    "crates/beadroll-test-support/src/sandbox.rs",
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
    if !name.starts_with("crates/") || GIT_STARTERS.contains(&name) {
        return Vec::new();
    }
    let starts = regex!(r#"\bCommand::new\(\s*"git"\s*\)"#);
    (starts.find_iter(text))
        .map(|start| super::diagnostic(name, text, start.start(), start.as_str()))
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
fn only_the_git_crate_and_the_test_sandbox_start_git() {
    super::check_rust_sources(
        "start git through Env::git, or git_command in tests:",
        git_started,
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
    assert!(git_started("xtask/src/hygiene.rs", &text).is_empty());
}
