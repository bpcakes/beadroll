use std::path::Path;

use beadroll_test_support::Json;

use super::{init_board, reply_msg};

fn run_cmd(work: &Path, home: &Path, args: &[&str]) -> Json {
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

fn wait_after(work: &Path, home: &Path, tid: &str, anchor: &str, handle: &str) -> Json {
    run_cmd(
        work,
        home,
        &[
            "board",
            "wait",
            "--thread",
            tid,
            "--after",
            anchor,
            "--board",
            "alpha",
            "--local",
            "--timeout",
            "5s",
            "--as",
            handle,
        ],
    )
}

fn setup_after_scenario(work: &Path, home: &Path) -> (String, String, String) {
    let opened = run_cmd(
        work,
        home,
        &[
            "board",
            "post",
            "eng",
            "ship release?",
            "--board",
            "alpha",
            "--kind",
            "approval",
            "--as",
            "alice",
        ],
    );
    let tid = opened["id"].as_str().unwrap().to_owned();
    let pre = reply_msg(work, home, "alpha", &tid, "pre-anchor note", "alice");
    let pre_id = pre["id"].as_str().unwrap().to_owned();
    run_cmd(
        work,
        home,
        &[
            "board", "resolve", &tid, "--board", "alpha", "--as", "alice",
        ],
    );
    let anchor = reply_msg(work, home, "alpha", &tid, "anchor", "alice");
    let anchor_id = anchor["id"].as_str().unwrap().to_owned();

    // Post-anchor mutations: reopen, escalate approval->blocker, ask bob, retract pre-anchor note.
    run_cmd(
        work,
        home,
        &["board", "reopen", &tid, "--board", "alpha", "--as", "alice"],
    );
    run_cmd(
        work,
        home,
        &[
            "board", "escalate", &tid, "--kind", "blocker", "--board", "alpha", "--as", "alice",
        ],
    );
    run_cmd(
        work,
        home,
        &[
            "board", "ask", &tid, "bob", "--board", "alpha", "--as", "alice",
        ],
    );
    run_cmd(
        work,
        home,
        &[
            "board", "retract", &pre_id, "redacted", "--board", "alpha", "--as", "alice",
        ],
    );
    (tid, pre_id, anchor_id)
}

#[test]
fn board_wait_after_detects_post_anchor_ask_kind_status_and_retractions() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-after-invalidations");
    let env = init_board(&root, "alpha", "alp");
    let (tid, pre_id, anchor_id) = setup_after_scenario(&env.work, &env.home);

    let batch = wait_after(&env.work, &env.home, &tid, &anchor_id, "bob");
    let events = batch["events"].as_array().unwrap();
    let esc = events
        .iter()
        .find(|e| e["type"].as_str() == Some("escalate"))
        .unwrap_or_else(|| panic!("expected escalate event: {events:?}"));
    assert_eq!(esc["previous_kind"].as_str(), Some("approval"));
    assert_eq!(esc["kind"].as_str(), Some("blocker"));

    let status = events
        .iter()
        .find(|e| e["type"].as_str() == Some("status"))
        .unwrap_or_else(|| panic!("expected status event: {events:?}"));
    assert_eq!(status["previous_status"].as_str(), Some("resolved"));
    assert_eq!(status["status"].as_str(), Some("open"));

    let aw = events
        .iter()
        .find(|e| e["type"].as_str() == Some("await"))
        .unwrap_or_else(|| panic!("expected await event: {events:?}"));
    assert_eq!(aw["caller_actionable"], Json::Bool(true));

    let ret = events
        .iter()
        .find(|e| e["type"].as_str() == Some("retract") && e["id"].as_str() == Some(&pre_id))
        .unwrap_or_else(|| panic!("expected retract event for pre-anchor reply: {events:?}"));
    assert_eq!(ret["is_root"], Json::Bool(false));

    // Post-anchor root retraction must also be delivered by `--after`.
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "retract",
            &tid,
            "drop root",
            "--board",
            "alpha",
            "--as",
            "alice",
        ],
    );
    let after_root = wait_after(&env.work, &env.home, &tid, &anchor_id, "bob");
    assert!(
        after_root["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"].as_str() == Some("retract") && e["is_root"] == Json::Bool(true)),
        "post-anchor root retraction must match: {after_root:?}"
    );
}
