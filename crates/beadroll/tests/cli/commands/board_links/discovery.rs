use std::path::PathBuf;

use beadroll_test_support::{
    Machine, Sandbox, json_id, loose_object, plumbing_in, raw_tree_entry_literal,
};

use super::{BoardCli, post_at_terminal};

const TITLE: &str = "Existing local task";
const ORIGIN_HEAD: &str = "refs/remotes/origin/HEAD";

struct LinkedIssue<'a> {
    machine: Machine,
    cli: BoardCli<'a>,
    key: String,
    thread: String,
    trace: PathBuf,
}

impl<'a> LinkedIssue<'a> {
    fn new(sandbox: &'a Sandbox) -> Self {
        let [m] = sandbox.machines(["reader"]);
        let machine = m.initialized("ops");
        let issue = machine.expect_json(["create", TITLE]);
        let exact = format!(
            "{}/{}",
            machine.info()["workspace"].as_str().unwrap(),
            issue["uid"].as_str().unwrap()
        );
        let cli = BoardCli::new(sandbox, machine.checkout(), machine.home());
        cli.init_named_board(sandbox.root(), "board", "ops", "msg");
        let post = cli.expect_json([
            "board",
            "post",
            "ops",
            "Follow up",
            "--as",
            "amy",
            "--issue-ref",
            &exact,
            "--offline",
        ]);
        Self {
            machine,
            cli,
            key: json_id(&issue),
            thread: post["uid"].as_str().unwrap().to_owned(),
            trace: sandbox.root().join("trace"),
        }
    }

    fn commit_config(&self, contents: &str) {
        let config = self.machine.checkout().join(".beadroll.json");
        std::fs::write(&config, contents).unwrap();
        self.machine.git(&["add", ".beadroll.json"]);
        self.machine.git(&["commit", "-q", "-m", "Set workspace"]);
        std::fs::remove_file(config).unwrap();
    }

    #[track_caller]
    fn assert_resolution(&self, expected: &str) {
        let doc = self
            .cli
            .cmd(["board", "read", &self.thread, "--local", "--resolve-links"])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
            .env("GIT_CONFIG_VALUE_0", "true")
            .env("GIT_NO_LAZY_FETCH", "0")
            .env("GIT_TRACE", &self.trace)
            .expect_json();
        let link = &doc["thread"]["messages"][0]["links"][0];
        assert_eq!(link["resolution"].as_str(), Some(expected), "{link:?}");
        if expected == "found" {
            assert_eq!(link["current_id"].as_str(), Some(self.key.as_str()));
        } else {
            assert!(link.get("current_id").is_none(), "{link:?}");
        }
        let trace = std::fs::read_to_string(&self.trace).unwrap();
        assert!(!trace.is_empty());
        for remote in ["fetch", "push", "ls-remote", "upload-pack", "receive-pack"] {
            for prefix in ["git ", "git-"] {
                assert!(!trace.contains(&format!("{prefix}{remote}")), "{trace}");
            }
        }
    }

    #[track_caller]
    fn assert_lookup_blocked(&self) -> String {
        self.assert_resolution("unavailable");
        let search = self
            .cli
            .cmd(["board", "search", "--local", "--issue", &self.key])
            .run_json();
        search.assert_exit(1).assert_error_code("CONFIG");
        assert!(search.stdout.is_empty() && !search.stderr.contains(TITLE));
        let (id, error) = post_at_terminal(&self.cli, &self.key, None, 1);
        assert!(id.is_empty() && !error.contains(TITLE), "{id} {error}");
        error
    }
}

#[test]
fn an_unavailable_tree_or_oversized_committed_config_cannot_select_an_origin_tracker() {
    let sandbox = crate::sandbox();
    let issue = LinkedIssue::new(&sandbox);
    issue.assert_resolution("found");
    issue.commit_config(&("{}".to_owned() + &" ".repeat(65_536 - 2)));
    issue.assert_resolution("found");
    issue.commit_config(&("{}".to_owned() + &" ".repeat(65_537 - 2)));
    let blob = issue.machine.git(&["rev-parse", "HEAD:.beadroll.json"]);
    let error = issue.assert_lookup_blocked();
    assert!(error.contains("64 KiB"), "{error}");
    let trace = std::fs::read_to_string(&issue.trace).unwrap();
    assert!(!trace.contains(&format!("cat-file blob {blob}")), "{trace}");

    issue.commit_config(r#"{"workspace":"team"}"#);
    issue.assert_resolution("different_workspace");
    let tree = issue.machine.git(&["rev-parse", "HEAD^{tree}"]);
    std::fs::remove_file(loose_object(&issue.machine.checkout().join(".git"), &tree)).unwrap();
    issue.assert_resolution("unavailable");
}

#[test]
fn unborn_head_and_absent_remote_head_allow_the_origin_tracker() {
    let sandbox = crate::sandbox();
    let issue = LinkedIssue::new(&sandbox);
    issue
        .machine
        .git(&["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    issue
        .machine
        .git(&["update-ref", "--no-deref", "-d", ORIGIN_HEAD]);
    issue.assert_resolution("found");
    let doc = issue
        .cli
        .cmd(["board", "read", &issue.thread, "--local", "--resolve-links"])
        .env("GIT_TRACE", "1")
        .env("GIT_TRACE2_EVENT", "1")
        .expect_json();
    assert_eq!(
        doc["thread"]["messages"][0]["links"][0]["resolution"].as_str(),
        Some("found")
    );
}

#[test]
fn a_broken_branch_is_not_an_unborn_head() {
    let sandbox = crate::sandbox();
    let issue = LinkedIssue::new(&sandbox);
    issue
        .machine
        .git(&["symbolic-ref", "HEAD", "refs/heads/broken"]);
    std::fs::write(
        issue.machine.checkout().join(".git/refs/heads/broken"),
        b"malformed\n",
    )
    .unwrap();
    issue.assert_lookup_blocked();
}

#[test]
fn a_ref_with_a_missing_tip_cannot_fall_back_to_the_origin_tracker() {
    for name in ["HEAD", ORIGIN_HEAD] {
        let sandbox = crate::sandbox();
        let issue = LinkedIssue::new(&sandbox);
        let m = &issue.machine;
        issue.assert_resolution("found");
        issue.commit_config(r#"{"workspace":"team"}"#);
        let tip = m.git(&["rev-parse", "HEAD"]);
        if name == ORIGIN_HEAD {
            m.git(&["update-ref", "refs/remotes/origin/snapshot", &tip]);
            m.git(&["symbolic-ref", ORIGIN_HEAD, "refs/remotes/origin/snapshot"]);
            m.git(&["update-ref", "-d", "HEAD"]);
        }
        issue.assert_resolution("different_workspace");
        let missing = loose_object(&m.checkout().join(".git"), &tip);
        std::fs::remove_file(&missing).unwrap();
        assert_eq!(m.git(&["rev-parse", "--verify", "--quiet", name]), tip);
        issue.assert_lookup_blocked();
        assert!(!missing.exists());
    }
}

#[test]
fn a_regular_config_entry_must_reference_a_blob_directly() {
    let sandbox = crate::sandbox();
    let issue = LinkedIssue::new(&sandbox);
    let m = &issue.machine;
    issue.commit_config("{}");
    issue.assert_resolution("found");
    let blob = m.git(&["rev-parse", "HEAD:.beadroll.json"]);
    m.git(&["tag", "-a", "config", "-m", "Wrap the config blob", &blob]);
    let tag = m.git(&["rev-parse", "refs/tags/config"]);
    let entry = raw_tree_entry_literal("100644", b".beadroll.json", &tag);
    let tree = plumbing_in(
        &m.checkout().join(".git"),
        &["hash-object", "-t", "tree", "-w", "--literally", "--stdin"],
        Some(&entry),
    );
    let commit = m.git(&["commit-tree", &tree, "-m", "Name a tag as a regular file"]);
    m.git(&["update-ref", "HEAD", &commit]);
    assert_eq!(m.git(&["cat-file", "-t", "HEAD:.beadroll.json"]), "tag");
    assert!(
        issue
            .assert_lookup_blocked()
            .contains("directly to a Git blob")
    );
}
