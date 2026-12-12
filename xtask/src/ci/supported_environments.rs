use regex_lite::Regex;

use super::{job, read, step_with, workflow};

#[test]
fn the_suite_runs_on_linux_macos_and_the_oldest_supported_git() {
    let every_push = workflow(".github/workflows/rust.yml");
    let systems = "os: [ubuntu-latest, macos-latest]";
    assert!(
        every_push.contains(systems),
        "rust.yml's tests lost `{systems}`"
    );

    let readme = read("README.md");
    let supported = Regex::new(r"git (\d+\.\d+)\+").expect("a valid pattern");
    let oldest = supported
        .captures(&readme)
        .map(|found| found[1].to_owned())
        .expect("the README names the oldest git it supports");

    let nightly = workflow(".github/workflows/rust-nightly.yml");
    let built = format!("GIT_VERSION: \"{oldest}.");
    assert!(
        nightly.contains(&built),
        "the nightly tests no git {oldest}"
    );
    assert!(
        nightly.contains("schedule:"),
        "the nightly runs on no schedule"
    );
    let checked = r#"test "$(git --version)" = "git version $GIT_VERSION""#;
    assert!(
        nightly.contains(checked),
        "the nightly does not check its git"
    );
    let tested = "cargo nextest run --workspace";
    assert!(nightly.contains(tested), "the nightly lost `{tested}`");
    assert!(
        !nightly.contains("BEAD_UNDER_TEST"),
        "the nightly tests a bead other than the one Cargo builds"
    );
}

fn nextest_installs(workflow: &str) -> Vec<String> {
    let pinned = Regex::new(r"cargo-nextest@([0-9][0-9A-Za-z.+-]*)").expect("a valid pattern");
    (pinned.captures_iter(workflow))
        .map(|found| found[1].to_owned())
        .collect()
}

#[test]
fn every_workflow_installs_the_nextest_the_settings_require() {
    let settings = read(".config/nextest.toml");
    let required = Regex::new(r#"(?m)^nextest-version = "([^"]+)"$"#)
        .expect("a valid pattern")
        .captures(&settings)
        .map(|found| found[1].to_owned())
        .expect(".config/nextest.toml sets nextest-version");
    let setup = workflow(".github/actions/setup-tests/action.yml");
    assert_eq!(nextest_installs(&setup), [required]);
    assert!(setup.contains("components: ${{ inputs.components }}"));
    for (path, jobs) in [
        (".github/workflows/rust.yml", &["test"][..]),
        (
            ".github/workflows/rust-nightly.yml",
            &["oldest-git", "coverage", "slow", "seeds"][..],
        ),
    ] {
        let workflow = workflow(path);
        assert!(
            nextest_installs(&workflow).is_empty(),
            "{path} pins its own nextest"
        );
        for name in jobs {
            let (_, steps) = job(&workflow, name);
            let checkout = step_with(&steps, &["uses: actions/checkout@"]);
            let setup = step_with(&steps, &["uses: ./.github/actions/setup-tests"]);
            let run = steps
                .iter()
                .position(|step| {
                    step.iter().any(|line| {
                        line.contains("cargo nextest") || line.contains("xtask coverage")
                    })
                })
                .expect("a test run");
            assert!(checkout < setup && setup < run, "{path} job {name}");
        }
    }
}

#[test]
fn a_nextest_install_is_read_with_its_whole_version() {
    let workflow =
        "tool: cargo-nextest@0.9.130\ntool: cargo-nextest@0.9.1300,cargo-llvm-cov@0.8.7\n";
    assert_eq!(nextest_installs(workflow), ["0.9.130", "0.9.1300"]);
}
