use beadroll_test_support::{Json, Machine, Run, json_find, sync_in_order};

use super::fixtures::{missing_key_with_details, non_retryable_error};

#[track_caller]
fn assert_claim_history(shown: &Json, expected: &[(&str, &str)]) {
    let history = shown["claim_history"].as_array().expect("claim_history");
    assert_eq!(history.len(), expected.len(), "{history:?}");
    for (entry, &(how, reason)) in history.iter().zip(expected) {
        assert_eq!(entry["how"].as_str(), Some(how), "{entry:?}");
        assert_eq!(entry["reason"].as_str(), Some(reason), "{entry:?}");
    }
}

#[test]
fn show_surfaces_claim_history_and_reopen_reason_and_filters_comments() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("Handoff target");
    a.bead(["claim", &key]);
    a.bead(["release", &key, "-r", "blocked on schema check"]);
    a.bead(["claim", &key]);
    a.cmd(["takeover", &key, "-r", "continuing after crash"])
        .thread("next")
        .expect_json();
    a.cmd(["close", &key, "-r", "initial fix"])
        .thread("next")
        .expect_json();
    a.bead(["reopen", &key, "-r", "regression on empty input"]);
    a.bead(["comments", "add", &key, "first note"]);
    a.bead(["comments", "add", &key, "second note"]);
    a.bead(["comments", "add", &key, "third note"]);

    let human = a.run(["show", &key]);
    human.assert_ok();
    assert!(
        human.stdout.contains("reopened by ") && human.stdout.contains("regression on empty input"),
        "{}",
        human.stdout
    );
    assert!(
        human.stdout.contains("blocked on schema check")
            && human.stdout.contains("continuing after crash")
            && human.stdout.contains("initial fix"),
        "{}",
        human.stdout
    );

    let full = a.show(&key);
    assert_claim_history(
        &full,
        &[
            ("release", "blocked on schema check"),
            ("takeover", "continuing after crash"),
            ("close", "initial fix"),
        ],
    );
    assert_eq!(
        full["reopen_reason"]["reason"].as_str(),
        Some("regression on empty input")
    );

    let last = a.expect_json(["show", &key, "--last-comments", "1"]);
    let comments = last[0]["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["text"].as_str(), Some("third note"));

    let zero_comments = a.expect_json(["show", &key, "--last-comments", "0"]);
    assert!(zero_comments[0]["comments"].as_array().unwrap().is_empty());

    let neg_comments = a.run_json(["show", &key, "--last-comments", "-1"]);
    neg_comments.assert_error_code("VALIDATION");

    let no_comments = a.expect_json(["show", &key, "--no-comments"]);
    assert!(no_comments[0]["comments"].as_array().unwrap().is_empty());

    let projected = a.expect_json(["show", &key, "--fields", "id,status,reopen_reason"]);
    let keys: Vec<&str> = projected[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["id", "status", "reopen_reason"]);

    a.bead(["close", &key, "-r", "actually fixed"]);
    let reclosed = a.show(&key);
    assert!(reclosed.get("reopen_reason").is_none(), "{reclosed:?}");
}

#[test]
fn show_preserves_delete_reason_in_claim_history() {
    let (_sandbox, a) = crate::tracker("a");
    let doomed = a.create("Deleted handoff");
    a.bead(["claim", &doomed]);
    a.bead(["delete", &doomed, "-r", "superseded by redesign"]);
    let deleted = a.show(&doomed);
    assert_claim_history(&deleted, &[("delete", "superseded by redesign")]);
}

#[test]
fn close_reports_newly_unblocked_issues_and_completed_ancestor_epics() {
    let (_sandbox, a) = crate::tracker("a");
    let epic = a.create_with("Ship auth", &["-t", "epic", "-p", "1"]);
    let first = a.create_with("Token parser", &["--parent", &epic]);
    let second = a.create_with("Middleware", &["--parent", &epic]);
    let downstream = a.create_with("API route", &["-p", "0"]);
    a.bead(["dep", "add", &second, &first]);
    a.bead(["dep", "add", &downstream, &first]);

    let closed_first = a.run(["close", &first, "-r", "parsed"]);
    closed_first.assert_ok();
    assert!(
        closed_first.stdout.contains("Unblocked (now ready):"),
        "{}",
        closed_first.stdout
    );
    assert!(
        closed_first.stdout.contains(&second) && closed_first.stdout.contains(&downstream),
        "{}",
        closed_first.stdout
    );

    let closed_second = a.expect_json(["close", &second, "-r", "wired"]);
    let item = &closed_second[0];
    let epics = item["epic_progress"].as_array().expect("epic_progress");
    assert_eq!(epics.len(), 1);
    assert_eq!(epics[0]["id"].as_str(), Some(epic.as_str()));
    assert_eq!(epics[0]["done"].as_i64(), Some(2));
    assert_eq!(epics[0]["total"].as_i64(), Some(2));
    assert_eq!(epics[0]["ready_to_close"].as_bool(), Some(true));

    let extra = a.create_with("Follow-up", &["--parent", &epic]);
    let waiting = a.create("Waits for the follow-up");
    a.bead(["dep", "add", &waiting, &extra]);
    let human = a.run(["close", &extra, "-r", "done"]);
    human.assert_ok();
    assert!(human.stdout.contains("ready to close"), "{}", human.stdout);
    let unblocked = (human.stdout.lines())
        .find(|line| line.starts_with("Unblocked (now ready):"))
        .expect("the unblocked issue");
    assert!(unblocked.contains(&waiting), "{unblocked}");
    assert!(!unblocked.contains(&epic), "{unblocked}");
}

#[test]
fn superseded_close_omits_unblocked_and_epic_progress_feedback() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let blocker = a.create("Held blocker");
    let waiter = a.create("Waiting task");
    a.bead(["dep", "add", &waiter, &blocker]);
    a.bead(["claim", &blocker]);
    b.sync();

    b.bead(["takeover", &blocker, "-r", "taking over"]);

    let stale = a.run(["close", &blocker, "-r", "late close"]);
    stale.assert_ok();
    assert!(
        stale.stdout.contains("ignored"),
        "expected superseded warning: {}",
        stale.stdout
    );
    assert!(
        !stale.stdout.contains("Unblocked (now ready):"),
        "superseded close must not report unblocked work: {}",
        stale.stdout
    );
}

#[track_caller]
fn assert_hint(error: &Json, expected: &str) {
    let hint = error["hint"].as_str().expect("recovery hint");
    assert!(
        hint.contains(expected),
        "{expected:?} missing from {error:?}"
    );
}

#[track_caller]
fn already_claimed(run: &Run, hint: &str) -> Json {
    let error = non_retryable_error(run, "ALREADY_CLAIMED");
    assert_hint(&error, hint);
    error
}

#[test]
fn errors_include_structured_details_retryable_and_hint() {
    let (sandbox, a) = crate::tracker("a");
    let b = Machine::new(&sandbox, "b").synced();

    let held = a.create("Held task");
    a.cmd(["claim", &held]).thread("first").expect_json();

    let same_agent = a.cmd(["claim", &held]).thread("second").run_json();
    let err = already_claimed(&same_agent, "bead takeover");
    assert_eq!(err["details"]["same_agent_other_thread"], Json::Bool(true));
    assert_eq!(err["details"]["branch"].as_str(), Some("main"));

    let other_agent = |command: &str| {
        a.cmd([command, &held])
            .agent("claude")
            .thread("other")
            .run_json()
    };
    let err = already_claimed(&other_agent("claim"), "bead claim --next");
    assert_eq!(err["details"]["same_agent_other_thread"], Json::Bool(false));
    let err = non_retryable_error(&other_agent("close"), "CLAIMED_BY_OTHER");
    assert_eq!(err["details"]["issue"].as_str(), Some(held.as_str()));
    assert!(err["hint"].as_str().is_some());

    let c1 = a.create("Node one");
    let c2 = a.create("Node two");
    a.bead(["dep", "add", &c2, &c1]);
    let cycle = a.run_json(["dep", "add", &c1, &c2]);
    let path = cycle_path(&cycle);
    assert_eq!(path, [c1.as_str(), c2.as_str(), c1.as_str()]);

    let parent = a.create("Parent");
    sync_in_order(&[&a, &b]);
    let child_a = a.create_with("Child A", &["--parent", &parent, "--offline"]);
    let child_b = b.create_with("Child B", &["--parent", &parent, "--offline"]);
    assert_eq!(child_a, child_b);
    sync_in_order(&[&a, &b]);
    let missing = a.run_json(["show", &format!("{parent}.999")]);
    non_retryable_error(&missing, "ISSUE_NOT_FOUND");

    let err = missing_key_with_details(&a, &parent[..parent.len() - 1]);
    assert!(
        err["details"]["suggestions"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v.as_str() == Some(parent.as_str()))),
        "{err:?}"
    );
}

#[test]
fn renamed_key_error_names_the_new_key_and_status_conflict_lists_alternatives() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let parent = a.create("Epic");
    let disputed = a.create("Disputed");
    sync_in_order(&[&a, &b]);

    a.bead(["update", &disputed, "--status", "blocked", "--offline"]);
    b.bead(["close", &disputed, "-r", "done", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    let conflict = a.run_json(["claim", &disputed]);
    let err = non_retryable_error(&conflict, "STATUS_CONFLICT");
    assert_eq!(
        err["details"]["alternatives"].as_array().map(<[_]>::len),
        Some(2)
    );
    assert_hint(&err, "bead resolve");

    let b_child = b.create_with("B child", &["--parent", &parent, "--offline"]);
    let a_child = a.create_with("A child", &["--parent", &parent, "--offline"]);
    let a_grand = a.create_with("A grandchild", &["--parent", &a_child, "--offline"]);
    assert_eq!(a_child, b_child);
    crate::fixtures::exchange(&a, &b);
    let err = missing_key_with_details(&a, &a_grand);
    let renamed = format!("{parent}.2.1");
    assert_eq!(
        err["details"]["renamed_to"].as_str(),
        Some(renamed.as_str()),
        "{err:?}"
    );
    assert_hint(&err, &renamed);
}

#[track_caller]
fn cycle_path(run: &Run) -> Vec<String> {
    non_retryable_error(run, "CYCLE")["details"]["cycle"]
        .as_array()
        .expect("cycle witness")
        .iter()
        .map(|key| key.as_str().expect("issue key").to_owned())
        .collect()
}

#[test]
fn parent_child_cycle_error_reports_full_planned_witness() {
    let (_sandbox, a) = crate::tracker("a");
    let pa = a.create("Parent A");
    let pb = a.create_with("Parent B", &["--parent", &pa]);
    let pc = a.create_with("Parent C", &["--parent", &pb]);

    let parent_cycle = a.run_json(["dep", "add", &pa, &pc, "--type", "parent-child"]);
    let ppath = cycle_path(&parent_cycle);
    assert_eq!(ppath.len(), 4, "{ppath:?}");
    assert_eq!(ppath.first(), ppath.last());
    for node in [&pa, &pb, &pc] {
        assert!(ppath.contains(node), "{ppath:?}");
    }
}

#[test]
fn snapshot_includes_claim_history_and_reopen_reason_like_show() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("Snapshot handoff parity");
    a.expect_json(["claim", &key]);
    a.expect_json(["release", &key, "-r", "paused for spec"]);
    a.expect_json(["claim", &key]);
    a.expect_json(["close", &key, "-r", "first pass"]);
    a.expect_json(["reopen", &key, "-r", "failed verification"]);

    let shown = a.show(&key);
    let snap = a.expect_json(["snapshot"]);
    let snap_issue = json_find(&snap["issues"], "id", &key);
    assert_eq!(snap_issue["claim_history"], shown["claim_history"]);
    assert_eq!(snap_issue["reopen_reason"], shown["reopen_reason"]);
}

#[test]
fn offline_release_surfaces_handoff_reason_in_show_and_context() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("Offline handoff");
    a.expect_json(["claim", &key, "--offline"]);
    a.expect_json(["release", &key, "--offline", "-r", "waiting for review"]);
    a.expect_json(["sync"]);

    let shown = a.show(&key);
    let expected = [("release", "waiting for review")];
    assert_claim_history(&shown, &expected);
    assert_eq!(shown["claim_history"][0]["mode"].as_str(), Some("offline"));

    let human_show = a.run(["show", &key]);
    human_show.assert_ok();
    assert!(
        human_show.stdout.contains("waiting for review") && human_show.stdout.contains("offline"),
        "{}",
        human_show.stdout
    );

    let ctx_json = a.expect_json(["context", &key]);
    assert_claim_history(&ctx_json["issue"], &expected);
    let human_ctx = a.run(["context", &key]);
    human_ctx.assert_ok();
    assert!(
        human_ctx.stdout.contains("waiting for review"),
        "{}",
        human_ctx.stdout
    );
}

#[test]
fn truncated_claim_history_hint_names_runnable_show_command() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("Many claims");
    for step in 1..=6 {
        a.expect_json(["claim", &key]);
        a.expect_json(["release", &key, "-r", &format!("handoff {step}")]);
    }

    let human = a.run(["show", &key]);
    human.assert_ok();
    let expected_hint = format!("`bead show {key} --json`");
    assert!(
        human.stdout.contains(&expected_hint),
        "truncation hint must suggest runnable command {expected_hint}: {}",
        human.stdout
    );

    let parsed = a.expect_json(["show", &key]);
    assert_eq!(
        parsed[0]["claim_history"].as_array().map(<[_]>::len),
        Some(6)
    );
}
