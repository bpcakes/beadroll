use beadroll_test_support::{Json, Machine, code, parse_json};

use super::fixtures::{create, machine as init_machine};

#[test]
fn show_surfaces_claim_history_and_reopen_reason_and_filters_comments() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let key = create(&a, &["Handoff target"]);
    a.bead(["claim", &key]);
    a.bead(["release", &key, "-r", "blocked on schema check"]);
    a.bead(["claim", &key]);
    a.cmd(["takeover", &key, "-r", "continuing after crash"])
        .thread("next")
        .json()
        .expect("takeover");
    a.cmd(["close", &key, "-r", "initial fix"])
        .thread("next")
        .json()
        .expect("close");
    a.bead(["reopen", &key, "-r", "regression on empty input"]);
    a.bead(["comments", "add", &key, "first note"]);
    a.bead(["comments", "add", &key, "second note"]);
    a.bead(["comments", "add", &key, "third note"]);

    let human = a.run(["show", &key]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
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
    let history = full["claim_history"].as_array().expect("claim_history");
    assert_eq!(history.len(), 3, "{history:?}");
    assert_eq!(history[0]["how"].as_str(), Some("release"));
    assert_eq!(
        history[0]["reason"].as_str(),
        Some("blocked on schema check")
    );
    assert_eq!(history[1]["how"].as_str(), Some("takeover"));
    assert_eq!(
        history[1]["reason"].as_str(),
        Some("continuing after crash")
    );
    assert_eq!(history[2]["how"].as_str(), Some("close"));
    assert_eq!(history[2]["reason"].as_str(), Some("initial fix"));
    assert_eq!(
        full["reopen_reason"]["reason"].as_str(),
        Some("regression on empty input")
    );

    let last = a.bead(["show", &key, "--last-comments", "1"]).unwrap();
    let comments = last[0]["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["text"].as_str(), Some("third note"));

    let zero_comments = a.bead(["show", &key, "--last-comments", "0"]).unwrap();
    assert!(zero_comments[0]["comments"].as_array().unwrap().is_empty());

    let neg_comments = a.run(["show", &key, "--last-comments", "-1", "--json"]);
    assert_eq!(code(&neg_comments), "VALIDATION");

    let no_comments = a.bead(["show", &key, "--no-comments"]).unwrap();
    assert!(no_comments[0]["comments"].as_array().unwrap().is_empty());

    let projected = a
        .bead(["show", &key, "--fields", "id,status,reopen_reason"])
        .unwrap();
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
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let doomed = create(&a, &["Deleted handoff"]);
    a.bead(["claim", &doomed]);
    a.bead(["delete", &doomed, "-r", "superseded by redesign"]);
    let deleted = a.show(&doomed);
    let del_history = deleted["claim_history"].as_array().expect("claim_history");
    assert_eq!(del_history.len(), 1, "{del_history:?}");
    assert_eq!(del_history[0]["how"].as_str(), Some("delete"));
    assert_eq!(
        del_history[0]["reason"].as_str(),
        Some("superseded by redesign")
    );
}

#[test]
fn close_reports_newly_unblocked_issues_and_completed_ancestor_epics() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let epic = create(&a, &["Ship auth", "-t", "epic", "-p", "1"]);
    let first = create(&a, &["Token parser", "--parent", &epic]);
    let second = create(&a, &["Middleware", "--parent", &epic]);
    let downstream = create(&a, &["API route", "-p", "0"]);
    a.bead(["dep", "add", &second, &first]);
    a.bead(["dep", "add", &downstream, &first]);

    let closed_first = a.run(["close", &first, "-r", "parsed"]);
    assert_eq!(closed_first.returncode(), 0, "{}", closed_first.stderr);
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

    let closed_second = a.bead(["close", &second, "-r", "wired"]).unwrap();
    let item = &closed_second[0];
    let epics = item["epic_progress"].as_array().expect("epic_progress");
    assert_eq!(epics.len(), 1);
    assert_eq!(epics[0]["id"].as_str(), Some(epic.as_str()));
    assert_eq!(epics[0]["done"].as_i64(), Some(2));
    assert_eq!(epics[0]["total"].as_i64(), Some(2));
    assert_eq!(epics[0]["ready_to_close"].as_bool(), Some(true));

    let extra = create(&a, &["Follow-up", "--parent", &epic]);
    let human = a.run(["close", &extra, "-r", "done"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert!(human.stdout.contains("ready to close"), "{}", human.stdout);
}

#[test]
fn superseded_close_omits_unblocked_and_epic_progress_feedback() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let blocker = create(&a, &["Held blocker"]);
    let waiter = create(&a, &["Waiting task"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    a.bead(["claim", &blocker]);
    b.bead(["sync"]);

    b.bead(["takeover", &blocker, "-r", "taking over"]);

    let stale = a.run(["close", &blocker, "-r", "late close"]);
    assert_eq!(stale.returncode(), 0, "{}", stale.stderr);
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

#[test]
fn errors_include_structured_details_retryable_and_hint() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);

    let held = create(&a, &["Held task"]);
    a.cmd(["claim", &held]).thread("first").json().unwrap();

    let same_agent = a.cmd(["claim", &held, "--json"]).thread("second").run();
    assert_eq!(code(&same_agent), "ALREADY_CLAIMED");
    let err = error_json(&same_agent.stderr);
    assert_eq!(err["retryable"].as_bool(), Some(false));
    assert_eq!(
        err["details"]["same_agent_other_thread"].as_bool(),
        Some(true)
    );
    assert_eq!(err["details"]["branch"].as_str(), Some("main"));
    assert!(
        err["hint"]
            .as_str()
            .is_some_and(|h| h.contains("bead takeover")),
        "{err:?}"
    );

    let other_agent = a
        .cmd(["claim", &held, "--json"])
        .agent("claude")
        .thread("other")
        .run();
    let err = error_json(&other_agent.stderr);
    assert_eq!(
        err["details"]["same_agent_other_thread"].as_bool(),
        Some(false)
    );
    assert!(
        err["hint"]
            .as_str()
            .is_some_and(|h| h.contains("bead claim --next")),
        "{err:?}"
    );

    let foreign_close = a
        .cmd(["close", &held, "--json"])
        .agent("claude")
        .thread("other")
        .run();
    assert_eq!(code(&foreign_close), "CLAIMED_BY_OTHER");
    let err = error_json(&foreign_close.stderr);
    assert_eq!(err["retryable"].as_bool(), Some(false));
    assert_eq!(err["details"]["issue"].as_str(), Some(held.as_str()));
    assert!(err["hint"].as_str().is_some());

    let c1 = create(&a, &["Node one"]);
    let c2 = create(&a, &["Node two"]);
    a.bead(["dep", "add", &c2, &c1]);
    let cycle = a.run(["dep", "add", &c1, &c2, "--json"]);
    assert_eq!(code(&cycle), "CYCLE");
    let err = error_json(&cycle.stderr);
    assert_eq!(err["retryable"].as_bool(), Some(false));
    let path: Vec<&str> = err["details"]["cycle"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert_eq!(path, [c1.as_str(), c2.as_str(), c1.as_str()]);

    let parent = create(&a, &["Parent"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    let child_a = create(&a, &["Child A", "--parent", &parent, "--offline"]);
    let child_b = create(&b, &["Child B", "--parent", &parent, "--offline"]);
    assert_eq!(child_a, child_b);
    a.bead(["sync"]);
    b.bead(["sync"]);
    let missing = a.run(["show", &format!("{parent}.999"), "--json"]);
    assert_eq!(code(&missing), "ISSUE_NOT_FOUND");
    let err = error_json(&missing.stderr);
    assert_eq!(err["retryable"].as_bool(), Some(false));
    let suggestions = err["details"].get("suggestions");
    let _ = suggestions;

    let prefix_miss = a.run(["show", &parent[..parent.len() - 1], "--json"]);
    assert_eq!(code(&prefix_miss), "ISSUE_NOT_FOUND");
    let err = error_json(&prefix_miss.stderr);
    assert!(
        err["details"]["suggestions"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v.as_str() == Some(parent.as_str()))),
        "{err:?}"
    );
}

#[test]
fn renamed_key_error_names_the_new_key_and_status_conflict_lists_alternatives() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let parent = create(&a, &["Epic"]);
    let disputed = create(&a, &["Disputed"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["update", &disputed, "--status", "blocked", "--offline"]);
    b.bead(["close", &disputed, "-r", "done", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let conflict = a.run(["claim", &disputed, "--json"]);
    assert_eq!(code(&conflict), "STATUS_CONFLICT");
    let err = error_json(&conflict.stderr);
    assert_eq!(err["retryable"].as_bool(), Some(false));
    assert_eq!(
        err["details"]["alternatives"].as_array().map(<[_]>::len),
        Some(2)
    );
    assert!(
        err["hint"]
            .as_str()
            .is_some_and(|h| h.contains("bead resolve")),
        "{err:?}"
    );

    let b_child = create(&b, &["B child", "--parent", &parent, "--offline"]);
    let a_child = create(&a, &["A child", "--parent", &parent, "--offline"]);
    let a_grand = create(&a, &["A grandchild", "--parent", &a_child, "--offline"]);
    assert_eq!(a_child, b_child);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    let gone = a.run(["show", &a_grand, "--json"]);
    assert_eq!(code(&gone), "ISSUE_NOT_FOUND");
    let err = error_json(&gone.stderr);
    assert_eq!(
        err["details"]["renamed_to"].as_str(),
        Some(format!("{parent}.2.1").as_str()),
        "{err:?}"
    );
    assert!(
        err["hint"]
            .as_str()
            .is_some_and(|h| h.contains(&format!("{parent}.2.1"))),
        "{err:?}"
    );
}

fn error_json(stderr: &str) -> Json {
    parse_json(stderr).expect("error JSON")["error"].clone()
}

#[test]
fn parent_child_cycle_error_reports_full_planned_witness() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let pa = create(&a, &["Parent A"]);
    let pb = create(&a, &["Parent B", "--parent", &pa]);
    let pc = create(&a, &["Parent C", "--parent", &pb]);

    let parent_cycle = a.run(["dep", "add", &pa, &pc, "--type", "parent-child", "--json"]);
    assert_eq!(code(&parent_cycle), "CYCLE");
    let perr = error_json(&parent_cycle.stderr);
    let ppath: Vec<&str> = perr["details"]["cycle"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert_eq!(ppath.len(), 4, "{ppath:?}");
    assert_eq!(ppath.first(), ppath.last());
    for node in [&pa, &pb, &pc] {
        assert!(ppath.iter().any(|p| p == node), "{ppath:?}");
    }
}

#[test]
fn snapshot_includes_claim_history_and_reopen_reason_like_show() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let key = create(&a, &["Snapshot handoff parity"]);
    a.bead(["claim", &key]).unwrap();
    a.bead(["release", &key, "-r", "paused for spec"]).unwrap();
    a.bead(["claim", &key]).unwrap();
    a.bead(["close", &key, "-r", "first pass"]).unwrap();
    a.bead(["reopen", &key, "-r", "failed verification"])
        .unwrap();

    let shown = a.show(&key);
    let snap = a.bead(["snapshot"]).unwrap();
    let snap_issue = snap["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"].as_str() == Some(key.as_str()))
        .expect("issue in snapshot");
    assert_eq!(snap_issue["claim_history"], shown["claim_history"]);
    assert_eq!(snap_issue["reopen_reason"], shown["reopen_reason"]);
}

#[test]
fn offline_release_surfaces_handoff_reason_in_show_and_context() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let key = create(&a, &["Offline handoff"]);
    a.bead(["claim", &key, "--offline"]).unwrap();
    a.bead(["release", &key, "--offline", "-r", "waiting for review"])
        .unwrap();
    a.bead(["sync"]).unwrap();

    let shown = a.show(&key);
    let history = shown["claim_history"]
        .as_array()
        .expect("offline release should appear in claim_history");
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0]["mode"].as_str(), Some("offline"));
    assert_eq!(history[0]["how"].as_str(), Some("release"));
    assert_eq!(history[0]["reason"].as_str(), Some("waiting for review"));

    let human_show = a.run(["show", &key]);
    human_show.assert_ok();
    assert!(
        human_show.stdout.contains("waiting for review") && human_show.stdout.contains("offline"),
        "{}",
        human_show.stdout
    );

    let ctx_json = a.bead(["context", &key]).unwrap();
    assert_eq!(
        ctx_json["issue"]["claim_history"][0]["reason"].as_str(),
        Some("waiting for review")
    );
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
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let key = create(&a, &["Many claims"]);
    for step in 1..=6 {
        a.bead(["claim", &key]).unwrap();
        a.bead(["release", &key, "-r", &format!("handoff {step}")])
            .unwrap();
    }

    let human = a.run(["show", &key]);
    human.assert_ok();
    let expected_hint = format!("`bead show {key} --json`");
    assert!(
        human.stdout.contains(&expected_hint),
        "truncation hint must suggest runnable command {expected_hint}: {}",
        human.stdout
    );

    let full = a.run(["show", &key, "--json"]);
    full.assert_ok();
    let parsed = parse_json(&full.stdout).unwrap();
    assert_eq!(
        parsed[0]["claim_history"].as_array().map(<[_]>::len),
        Some(6)
    );
}
