use super::{BoardCli, post_at_terminal};
use beadroll_test_support::{json_id, loose_object};

#[test]
fn an_unavailable_tree_or_oversized_committed_config_cannot_select_an_origin_tracker() {
    let sandbox = crate::sandbox();
    let [m] = sandbox.machines(["reader"]);
    let m = m.initialized("ops");
    let issue = m.expect_json(["create", "Existing local task"]);
    let exact = format!(
        "{}/{}",
        m.info()["workspace"].as_str().unwrap(),
        issue["uid"].as_str().unwrap()
    );
    let cli = BoardCli::new(&sandbox, m.checkout(), m.home());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let thread = cli.expect_json([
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
    let uid = thread["uid"].as_str().unwrap();
    let trace = sandbox.root().join("trace");
    let read = || {
        let doc = cli
            .cmd(["board", "read", uid, "--local", "--resolve-links"])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
            .env("GIT_CONFIG_VALUE_0", "true")
            .env("GIT_NO_LAZY_FETCH", "0")
            .env("GIT_TRACE", &trace)
            .expect_json();
        doc["thread"]["messages"][0]["links"][0]["resolution"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let config = m.checkout().join(".beadroll.json");
    let commit = |contents: &str| {
        std::fs::write(&config, contents).unwrap();
        m.git(&["add", ".beadroll.json"]);
        m.git(&["commit", "-q", "-m", "Set workspace"]);
        std::fs::remove_file(&config).unwrap();
    };
    assert_eq!(read(), "found");
    commit(&("{}".to_owned() + &" ".repeat(65_536 - 2)));
    assert_eq!(read(), "found");
    commit(&("{}".to_owned() + &" ".repeat(65_537 - 2)));
    let blob = m.git(&["rev-parse", "HEAD:.beadroll.json"]);
    assert_eq!(read(), "unavailable");
    let (_, error) = post_at_terminal(&cli, &json_id(&issue), None, 1);
    assert!(error.contains("64 KiB"), "{error}");

    commit(r#"{"workspace":"team"}"#);
    assert_eq!(read(), "different_workspace");
    let tree = m.git(&["rev-parse", "HEAD^{tree}"]);
    std::fs::remove_file(loose_object(&m.checkout().join(".git"), &tree)).unwrap();
    assert_eq!(read(), "unavailable");
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(trace.contains(&format!("cat-file -s {blob}")), "{trace}");
    assert!(!trace.contains(&format!("cat-file blob {blob}")), "{trace}");
    for remote in ["git fetch", "git push", "git ls-remote", "git-upload-pack"] {
        assert!(!trace.contains(remote), "{trace}");
    }
}
