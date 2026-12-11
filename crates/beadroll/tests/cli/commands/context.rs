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

#[test]
fn context_retains_closed_inherited_prerequisite() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "inh");
    let gate = create(&a, &["Inherited gate"]);
    let epic = create(&a, &["Gated epic", "-t", "epic"]);
    let child = create(&a, &["Unlocked child", "--parent", &epic]);
    a.bead(["dep", "add", &epic, &gate]).unwrap();
    a.bead(["comments", "add", &gate, "migration applied"])
        .unwrap();
    a.bead(["close", &gate, "-r", "schema ready"]).unwrap();

    let ctx = a.bead(["context", &child]).unwrap();
    assert_eq!(ctx["issue"]["blocked"], Json::Bool(false), "{ctx:?}");
    assert_eq!(json_ids(&ctx["predecessors"]), [gate.as_str()], "{ctx:?}");
    let pred = &ctx["predecessors"][0];
    assert_eq!(pred["close_reason"].as_str(), Some("schema ready"));
    assert_eq!(pred["last_comment"].as_str(), Some("migration applied"));

    let claimed = a.bead(["claim", "--next", &epic, "--context"]).unwrap();
    assert_eq!(claimed["issue"]["id"].as_str(), Some(child.as_str()));
    assert_eq!(
        json_ids(&claimed["predecessors"]),
        [gate.as_str()],
        "{claimed:?}"
    );
}

#[test]
fn context_active_siblings_include_provisional_claims() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "prov");
    let epic = create(&a, &["Shared epic", "-t", "epic"]);
    let sib = create(&a, &["Provisional sibling", "--parent", &epic]);
    let target = create(&a, &["Target sibling", "--parent", &epic]);
    a.bead(["claim", &sib, "--offline", "--actor", "peer"])
        .unwrap();

    let ctx = a.bead(["context", &target]).unwrap();
    let siblings = ctx["active_siblings"].as_array().unwrap();
    assert_eq!(siblings.len(), 1, "{ctx:?}");
    assert_eq!(siblings[0]["id"].as_str(), Some(sib.as_str()));
    assert_eq!(siblings[0]["owner"].as_str(), Some("peer"));
    assert_eq!(siblings[0]["provisional"], Json::Bool(true));

    let human = a.cmd(["context", &target]).run();
    human.assert_ok();
    assert!(human.stdout.contains("(provisional)"), "{}", human.stdout);
}

#[test]
fn context_predecessors_pair_claim_owner_with_claim_branch() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "pred-br");
    let pred = create(&a, &["Predecessor"]);
    let waiter = create(&a, &["Waiter"]);
    a.bead(["dep", "add", &waiter, &pred]).unwrap();
    git(["checkout", "-b", "feature-pred"], Some(a.checkout()));
    a.bead(["claim", &pred, "--actor", "alice"]).unwrap();
    git(["checkout", "main"], Some(a.checkout()));
    a.bead([
        "comments",
        "add",
        &pred,
        "follow up from main",
        "--actor",
        "bob",
    ])
    .unwrap();

    let ctx = a.bead(["context", &waiter]).unwrap();
    let row = &ctx["predecessors"][0];
    assert_eq!(row["claim_owner"].as_str(), Some("alice"), "{ctx:?}");
    assert_eq!(row["branch"].as_str(), Some("feature-pred"), "{ctx:?}");
}

#[test]
fn claim_context_preserves_prior_work_commit_history() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "git-ctx");
    git(["checkout", "-b", "work-branch"], Some(a.checkout()));
    std::fs::write(a.checkout().join("prior.txt"), "prior\n").unwrap();
    git(["add", "prior.txt"], Some(a.checkout()));
    git(
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "prior-work-marker",
        ],
        Some(a.checkout()),
    );
    let named = create(&a, &["Named claim task", "-p", "0"]);
    let next_task = create(&a, &["Next claim task", "-p", "1"]);

    git(["checkout", "main"], Some(a.checkout()));
    std::fs::write(a.checkout().join("claimant.txt"), "claimant\n").unwrap();
    git(["add", "claimant.txt"], Some(a.checkout()));
    git(
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "claimant-head-marker",
        ],
        Some(a.checkout()),
    );

    let before = a.bead(["context", &named]).unwrap();
    let has_marker = |doc: &Json, needle: &str| {
        doc["git"]["recent_commits"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|line| line.as_str().is_some_and(|s| s.contains(needle)))
        })
    };
    assert!(has_marker(&before, "prior-work-marker"), "{before:?}");
    assert!(!has_marker(&before, "claimant-head-marker"), "{before:?}");

    let claimed_named = a.bead(["claim", &named, "--context"]).unwrap();
    assert!(
        has_marker(&claimed_named, "prior-work-marker"),
        "{claimed_named:?}"
    );
    assert!(
        !has_marker(&claimed_named, "claimant-head-marker"),
        "{claimed_named:?}"
    );

    let claimed_next = a.bead(["claim", "--next", "--context"]).unwrap();
    assert_eq!(
        claimed_next["issue"]["id"].as_str(),
        Some(next_task.as_str())
    );
    assert!(
        has_marker(&claimed_next, "prior-work-marker"),
        "{claimed_next:?}"
    );
    assert!(
        !has_marker(&claimed_next, "claimant-head-marker"),
        "{claimed_next:?}"
    );
}

#[test]
fn context_on_ready_epic_retains_closed_child_handoff_in_predecessors() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "ep-ctx");
    let epic = create(&a, &["Ready epic", "-t", "epic"]);
    let child = create(&a, &["Completed child", "--parent", &epic]);
    a.bead(["comments", "add", &child, "implemented endpoint"])
        .unwrap();
    a.bead(["close", &child, "-r", "merged PR"]).unwrap();

    let ctx = a.bead(["context", &epic]).unwrap();
    assert_eq!(ctx["issue"]["blocked"], Json::Bool(false), "{ctx:?}");
    assert_eq!(json_ids(&ctx["predecessors"]), [child.as_str()], "{ctx:?}");
    let pred = &ctx["predecessors"][0];
    assert_eq!(pred["close_reason"].as_str(), Some("merged PR"));
    assert_eq!(pred["last_comment"].as_str(), Some("implemented endpoint"));

    let claimed = a.bead(["claim", &epic, "--context"]).unwrap();
    assert_eq!(
        json_ids(&claimed["predecessors"]),
        [child.as_str()],
        "{claimed:?}"
    );
}
