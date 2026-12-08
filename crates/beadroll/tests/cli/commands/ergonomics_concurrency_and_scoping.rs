use std::path::PathBuf;

use beadroll_test_support::{Json, Machine, Sandbox, json_id, json_ids, parse_json};

fn init_machine(sandbox: &Sandbox, name: &str) -> Machine {
    let m = Machine::new(sandbox, name);
    m.bead(["init", "--prefix", "ex"]);
    m
}

fn create(m: &Machine, args: &[&str]) -> String {
    let mut full = vec!["create"];
    full.extend_from_slice(args);
    json_id(&m.bead(full).expect("create succeeds"))
}

fn progress_of(node: &Json) -> Option<(i64, i64)> {
    Some((
        node.get("children_done")?.as_i64()?,
        node.get("children_total")?.as_i64()?,
    ))
}

#[test]
fn resolve_reports_superseded_even_when_push_fails_after_merge() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Disputed task"]);
    a.bead(["claim", &key]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--force"])
        .unwrap();
    a.bead(["update", &key, "--status", "deferred", "--offline"])
        .unwrap();
    let fetch_only = a
        .cmd(["sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(fetch_only.returncode(), 1, "{}", fetch_only.stdout);

    b.bead(["takeover", &key, "-r", "peer took over"]).unwrap();

    let resolved = a
        .cmd([
            "resolve", &key, "--field", "status", "--value", "closed", "--json",
        ])
        .env(
            "BEAD_FAILPOINTS",
            "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(resolved.returncode(), 0, "{}", resolved.stderr);
    let body = parse_json(&resolved.stdout).unwrap();
    assert!(
        body["superseded"].as_str().is_some(),
        "fetched peer takeover must mark resolve superseded even on push warning: {body:?}"
    );
    assert!(
        body["publish_warning"].as_str().is_some(),
        "push failure warning must still be reported alongside superseded: {body:?}"
    );
}

#[test]
fn close_omits_candidate_when_only_superseded_cause_lost_its_dependency() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let keep = create(&a, &["Surviving close A"]);
    let taken = create(&a, &["Superseded close B"]);
    let waiter = create(&a, &["Waiter X"]);
    a.bead(["dep", "add", &waiter, &taken]).unwrap();
    a.bead(["claim", &taken]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["takeover", &taken, "-r", "peer owns B"]).unwrap();
    b.bead(["dep", "remove", &waiter, &taken]).unwrap();

    let closed = a.bead(["close", &keep, &taken, "-r", "done"]).unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{closed:?}");
    assert!(
        rows[0].get("superseded").is_none(),
        "first issue must survive close: {rows:?}"
    );
    assert!(
        rows[1]["superseded"].as_str().is_some(),
        "second issue must be superseded by takeover: {rows:?}"
    );
    assert!(
        rows.iter().all(|row| {
            row.get("unblocked")
                .is_none_or(|list| !json_ids(list).contains(&waiter))
        }),
        "waiter whose only cause was superseded must not be attributed to surviving close: {rows:?}"
    );
}

#[test]
fn stats_recomputes_scope_on_text_cache_fallback_and_schema_guides_unresolved_targets() {
    let sandbox = crate::sandbox();
    let m = init_machine(&sandbox, "stats");
    let epic = create(&m, &["Root epic", "-t", "epic"]);
    let child_missing = create(&m, &["Missing AC", "--parent", &epic]);
    let child_with_ac = create(
        &m,
        &[
            "Has AC",
            "--parent",
            &epic,
            "--acceptance",
            "covered by tests",
        ],
    );
    let _ = (&child_missing, &child_with_ac);

    let first = m.bead(["stats", &epic]).unwrap();
    assert_eq!(first["total"].as_i64(), Some(3), "{first:?}");
    assert_eq!(first["missing_acceptance_criteria"].as_i64(), Some(1));

    let info = m.bead(["info"]).unwrap();
    let texts_cache = PathBuf::from(info["path"].as_str().unwrap()).join("projection-texts");
    std::fs::remove_file(&texts_cache).unwrap();

    let after_fallback = m.bead(["stats", &epic]).unwrap();
    assert_eq!(after_fallback["scope"].as_str(), Some(epic.as_str()));
    assert_eq!(
        after_fallback["total"].as_i64(),
        Some(3),
        "{after_fallback:?}"
    );
    assert_eq!(
        after_fallback["missing_acceptance_criteria"].as_i64(),
        Some(1),
        "{after_fallback:?}"
    );

    let schema = m.bead(["schema"]).unwrap();
    let unresolved = schema["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["code"].as_str() == Some("UNRESOLVED"))
        .expect("UNRESOLVED present in schema");
    assert!(
        unresolved["recovery"]
            .as_str()
            .is_some_and(|r| r.contains("retryable")
                && r.contains("hint")
                && r.contains("bead claims")),
        "schema UNRESOLVED recovery must mention retryable, hint, and bead claims: {unresolved:?}"
    );
}

#[test]
fn search_snippets_map_expanding_unicode_case_fold_and_context_batches_closed_epics() {
    let sandbox = crate::sandbox();
    let m = init_machine(&sandbox, "uni");
    let description = format!("{}target_phrase_here", "İ".repeat(100));
    let uni_issue = create(&m, &["Unicode case fold", "-d", &description]);

    let hits = m
        .bead(["search", "target_phrase_here", "--snippets"])
        .unwrap();
    let arr = hits.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{hits:?}");
    assert_eq!(arr[0]["id"].as_str(), Some(uni_issue.as_str()));
    let snippet = arr[0]["matches"][0]["snippet"].as_str().unwrap();
    assert!(
        snippet.contains("target_phrase_here"),
        "snippet must preserve match after expanding Unicode case-folding: {snippet:?}"
    );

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
fn tree_reuses_shared_sole_child_progress_across_roots_and_scopes_blockers() {
    let sandbox = crate::sandbox();
    let m = init_machine(&sandbox, "tree");
    let shared = create(&m, &["Shared child"]);
    let mut prev = shared.clone();
    let mut chain = Vec::new();
    for idx in 0..4 {
        prev = create(&m, &[&format!("Chain {idx}"), "--parent", &prev]);
        chain.push(prev.clone());
    }
    m.bead(["close", &chain[0], "-r", "done"]).unwrap();

    let mut roots = Vec::new();
    for idx in 0..4 {
        let root = create(&m, &[&format!("Root {idx}")]);
        m.bead(["dep", "add", &shared, &root, "--type", "parent-child"])
            .unwrap();
        roots.push(root);
    }

    let blocker = create(&m, &["Direct blocker"]);
    let isolated = create(&m, &["Isolated root"]);
    m.bead(["dep", "add", &isolated, &blocker]).unwrap();

    let shallow = m.bead(["tree", "--all", "--depth", "0"]).unwrap();
    let shallow_nodes = shallow["nodes"].as_array().unwrap();
    for root in &roots {
        let node = shallow_nodes
            .iter()
            .find(|n| n["id"].as_str() == Some(root.as_str()))
            .unwrap_or_else(|| panic!("missing {root} in {shallow_nodes:?}"));
        assert_eq!(progress_of(node), Some((1, 5)), "{root}: {node:?}");
    }

    let rooted = m.bead(["tree", &isolated, "--depth", "0"]).unwrap();
    let rooted_nodes = rooted["nodes"].as_array().unwrap();
    assert_eq!(rooted_nodes.len(), 1, "{rooted:?}");
    assert_eq!(rooted_nodes[0]["id"].as_str(), Some(isolated.as_str()));
    assert_eq!(rooted_nodes[0]["blocked"].as_bool(), Some(true));
    let blockers: Vec<&str> = rooted_nodes[0]["blocked_by"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert_eq!(blockers, [blocker.as_str()]);
}
