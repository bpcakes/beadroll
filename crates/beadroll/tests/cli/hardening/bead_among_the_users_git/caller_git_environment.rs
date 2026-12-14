use beadroll_test_support::parse_json;

use super::{checkout, scratch_git_config};

#[test]
fn hook_and_alias_git_environment_keeps_workspace_and_claims() {
    let sandbox = crate::sandbox();
    let (a, issue, workspace) = checkout(&sandbox, scratch_git_config(&sandbox, &[]));
    let git_dir = a.checkout().join(".git").display().to_string();
    let work_tree = a.checkout().display().to_string();
    let cases: [&[(&str, &str)]; 6] = [
        &[("GIT_DIR", &git_dir)],
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &work_tree)],
        &[("GIT_INDEX_FILE", ".git/index"), ("GIT_PREFIX", "src/")],
        &[("GIT_CONFIG_PARAMETERS", "'user.name'='t'")],
        &[
            ("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z"),
            ("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z"),
        ],
        &[("GIT_TRACE", "1")],
    ];
    for extra in cases {
        let run = |args: &[&str]| {
            let mut invocation = a.cmd(args);
            for (name, value) in extra {
                invocation = invocation.env(*name, *value);
            }
            invocation.run()
        };
        let info = run(&["info", "--json"]);
        assert_eq!(info.returncode(), 0, "{extra:?}: {}", info.stderr);
        let shown = parse_json(&info.stdout).expect("info prints JSON");
        assert_eq!(
            shown["workspace"].as_str(),
            Some(workspace.as_str()),
            "{extra:?}"
        );
        let claim = run(&["claim", &issue, "--json"]);
        assert_eq!(claim.returncode(), 0, "{extra:?}: {}", claim.stderr);
        let release = run(&["release", &issue, "--json"]);
        assert_eq!(release.returncode(), 0, "{extra:?}: {}", release.stderr);
    }
}
