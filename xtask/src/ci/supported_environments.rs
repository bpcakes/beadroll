use super::{captures, job, read, step_with, workflow};

#[test]
fn every_push_runs_both_linux_shards_and_the_macos_platform_tests() {
    let every_push = workflow(".github/workflows/rust.yml");
    let (head, steps) = job(&every_push, "test");
    let matrix = head
        .iter()
        .map(|line| line.trim())
        .collect::<Vec<_>>()
        .join("\n");
    for required in [
        "runs-on: ${{ matrix.os }}",
        "fail-fast: false",
        "os: [ubuntu-latest]\nshard: [1, 2]",
        "- os: ubuntu-latest\nprofile: ci\ntotal: 2\npackages: --workspace\n",
        "- os: macos-latest\nprofile: macos\nshard: 1\ntotal: 1",
    ] {
        assert!(
            matrix.contains(required),
            "missing `{required}` in {matrix}"
        );
    }
    let suite = step_with(
        &steps,
        &["cargo nextest run ${{ matrix.packages }} --locked --profile ${{ matrix.profile }}"],
    );
    assert!(
        steps[suite].iter().any(|line| {
            line.trim() == "--partition hash:${{ matrix.shard }}/${{ matrix.total }}"
        })
    );
    step_with(
        &steps,
        &["name: test-timings-${{ matrix.os }}-${{ matrix.shard }}"],
    );
    let docs = step_with(&steps, &["cargo test --workspace --doc --locked"]);
    assert!(
        steps[docs]
            .iter()
            .any(|line| line.trim() == "if: matrix.shard == matrix.total")
    );
}

#[test]
fn the_nightly_runs_the_full_macos_suite() {
    let nightly = workflow(".github/workflows/rust-nightly.yml");
    let (head, steps) = job(&nightly, "macos");
    assert!(
        head.iter()
            .any(|line| line.trim() == "runs-on: macos-latest")
    );
    let main = step_with(&steps, &["cargo nextest run", "--profile ci"]);
    assert!(
        steps[main].iter().any(|line| {
            line.trim() == "run: cargo nextest run --workspace --locked --profile ci"
        })
    );
    step_with(&steps, &["cargo test --workspace --doc --locked"]);
    step_with(&steps, &["--profile locales --run-ignored only"]);
}

#[test]
fn the_nightly_runs_the_suite_on_the_oldest_supported_git() {
    let readme = read("README.md");
    let oldest = captures(&readme, r"git (\d+\.\d+)\+")
        .into_iter()
        .next()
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
    let (_, steps) = job(&nightly, "oldest-git");
    step_with(&steps, &["cargo nextest run --workspace"]);
    assert!(
        !nightly.contains("BEAD_UNDER_TEST"),
        "the nightly tests a bead other than the one Cargo builds"
    );
}

fn nextest_installs(workflow: &str) -> Vec<String> {
    captures(workflow, r"cargo-nextest@([0-9][0-9A-Za-z.+-]*)")
}

#[test]
fn every_workflow_installs_the_nextest_the_settings_require() {
    let settings = read(".config/nextest.toml");
    let required = captures(&settings, r#"(?m)^nextest-version = "([^"]+)"$"#)
        .into_iter()
        .next()
        .expect(".config/nextest.toml sets nextest-version");
    let setup = workflow(".github/actions/setup-tests/action.yml");
    assert_eq!(nextest_installs(&setup), [required]);
    assert!(setup.contains("components: ${{ inputs.components }}"));
    for (path, jobs) in [
        (".github/workflows/rust.yml", &["test"][..]),
        (
            ".github/workflows/rust-nightly.yml",
            &["macos", "oldest-git", "coverage", "slow", "seeds"][..],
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
