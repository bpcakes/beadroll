use beadroll_test_support::{Json, git, json_ids};

use super::fixtures::{create, machine};
use crate::fixtures::crashing_after_push;

fn keys_of(doc: &Json) -> Vec<&str> {
    doc.as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn context_reports_progress_for_nested_closed_epic_ancestors() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "ctx");
    let e0 = create(&m, &["Closed epic 0", "-t", "epic"]);
    let e1 = create(&m, &["Closed epic 1", "-t", "epic", "--parent", &e0]);
    let e2 = create(&m, &["Closed epic 2", "-t", "epic", "--parent", &e1]);
    let open_leaf = create(&m, &["Open leaf", "--parent", &e2]);
    let done_leaf = create(&m, &["Done leaf", "--parent", &e2]);
    m.bead(["close", &done_leaf, "-r", "done"]).unwrap();
    m.bead(["close", &e0, &e1, &e2, "-r", "closed early"])
        .unwrap();

    let ctx = m.bead(["context", &open_leaf]).unwrap();
    let ancestors = ctx["ancestors"].as_array().unwrap();
    let progress_for = |id: &str| {
        let row = ancestors
            .iter()
            .find(|a| a["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing ancestor {id} in {ancestors:?}"));
        (
            row["progress"]["done"].as_i64().unwrap(),
            row["progress"]["total"].as_i64().unwrap(),
        )
    };
    assert_eq!(progress_for(&e2), (1, 2));
    assert_eq!(progress_for(&e1), (2, 3));
    assert_eq!(progress_for(&e0), (3, 4));
}

#[test]
fn context_includes_inherited_parent_blockers() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let gate = create(&a, &["External prerequisite"]);
    let epic = create(&a, &["Blocked epic", "-t", "epic"]);
    let child = create(&a, &["Blocked child", "--parent", &epic]);
    a.bead(["dep", "add", &epic, &gate]);

    let bundle = a.bead(["context", &child]).unwrap();
    assert_eq!(bundle["issue"]["blocked"], Json::Bool(true));
    assert_eq!(json_ids(&bundle["predecessors"]), [gate.as_str()]);
}

#[test]
fn context_recent_commits_ignores_log_show_signature() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let issue = create(&a, &["Signature check"]);

    git(["config", "log.showSignature", "true"], Some(a.checkout()));
    let ctx = a.bead(["context", &issue]).unwrap();
    let commits = ctx["git"]["recent_commits"].as_array().unwrap();
    assert!(!commits.is_empty(), "{ctx:?}");
    assert!(
        commits.len() <= 5
            && commits
                .iter()
                .all(|line| !line.as_str().unwrap_or_default().starts_with("gpg:")),
        "recent_commits must exclude signature output: {commits:?}"
    );
}

#[test]
fn context_marks_closed_epic_ancestor_not_ready_to_close() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let epic = create(&a, &["Done epic", "--type", "epic"]);
    let task = create(&a, &["Done task", "--parent", &epic]);
    a.bead(["close", &task]);
    a.bead(["close", &epic]);

    let ctx = a.bead(["context", &task]).unwrap();
    let ancestor = &ctx["ancestors"][0];
    assert_eq!(ancestor["id"].as_str(), Some(epic.as_str()));
    assert_eq!(
        ancestor["progress"]["ready_to_close"],
        Json::Bool(false),
        "closed epic ancestor must not be marked ready_to_close: {ctx:?}"
    );
}

#[test]
fn context_on_detached_head_exposes_recent_commits() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    git(["checkout", "--detach", "HEAD"], Some(a.checkout()));
    let detached = create(&a, &["Recorded on detached HEAD"]);
    let detached_ctx = a.bead(["context", &detached]).unwrap();
    let commits = detached_ctx["git"]["recent_commits"].as_array().unwrap();
    assert!(
        !commits.is_empty(),
        "detached HEAD issue must still expose recent_commits: {detached_ctx:?}"
    );
}

#[test]
fn fields_projection_excludes_unrequested_unpublished_metadata() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "proj");
    let next_task = create(&m, &["Published ready task", "-p", "0"]);
    let crashed = crashing_after_push(&m, &["claim", "--next", "--json"]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let peer_offline = create(&m, &["Peer offline task", "--offline", "--actor", "peer"]);
    let next_ctx = m
        .bead(["claim", "--next", "--context", "--fields", "issue"])
        .unwrap();
    assert_eq!(
        keys_of(&next_ctx),
        ["issue"],
        "unpublished must not leak into projected claim --next --context: {next_ctx:?}"
    );
    assert_eq!(
        next_ctx["issue"]["id"].as_str(),
        Some(next_task.as_str()),
        "retry should recognize the accepted claim: {next_ctx:?}"
    );
    assert!(
        m.bead(["context", &peer_offline]).unwrap()["unpublished"]
            .as_i64()
            .unwrap_or(0)
            >= 1,
        "peer offline write remains unpublished across recognized claim --next retry"
    );

    let target = create(&m, &["Primary task", "--offline"]);
    let full_ctx = m.bead(["context", &target]).unwrap();
    assert!(
        full_ctx["unpublished"].as_i64().unwrap_or(0) >= 1,
        "test setup must have unpublished local events: {full_ctx:?}"
    );
    let proj_ctx = m.bead(["context", &target, "--fields", "issue"]).unwrap();
    assert_eq!(
        keys_of(&proj_ctx),
        ["issue"],
        "unpublished must not leak into projected context: {proj_ctx:?}"
    );
    let opt_in_ctx = m
        .bead(["context", &target, "--fields", "issue,unpublished"])
        .unwrap();
    assert!(
        opt_in_ctx["unpublished"].as_i64().unwrap_or(0) >= 1,
        "explicitly requested unpublished must remain available: {opt_in_ctx:?}"
    );
    let claim_ctx = m
        .bead([
            "claim",
            &target,
            "--offline",
            "--context",
            "--fields",
            "issue",
        ])
        .unwrap();
    assert_eq!(
        keys_of(&claim_ctx),
        ["issue"],
        "unpublished must not leak into projected claim --context: {claim_ctx:?}"
    );
}
