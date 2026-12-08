use beadroll_test_support::{Machine, code, json_ids};

use super::fixtures::{create, machine as init_machine};

#[test]
fn ready_and_claim_next_support_leverage_sorting_filters_uncontested_context_and_fields() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let epic_busy = create(&a, &["Busy epic", "-t", "epic", "-p", "1"]);
    let busy_1 = create(&a, &["Taken task", "--parent", &epic_busy, "-p", "1"]);
    let busy_2 = create(
        &a,
        &["Free in busy epic", "--parent", &epic_busy, "-p", "1"],
    );
    a.cmd(["claim", &busy_1]).thread("peer").json().unwrap();

    let epic_free = create(&a, &["Free epic", "-t", "epic", "-p", "2"]);
    let blocker = create(
        &a,
        &[
            "Low prio blocker",
            "--parent",
            &epic_free,
            "-t",
            "bug",
            "-p",
            "3",
            "-l",
            "backend",
        ],
    );
    let urgent = create(
        &a,
        &[
            "Urgent waiter",
            "--parent",
            &epic_free,
            "-t",
            "task",
            "-p",
            "0",
        ],
    );
    a.bead(["dep", "add", &urgent, &blocker]);

    let skipped = create(
        &a,
        &["Avoid me", "-t", "bug", "-p", "1", "-l", "wip,backend"],
    );

    let lev = a
        .bead(["ready", "--sort", "leverage", "--exclude-label", "wip"])
        .unwrap();
    let ids = json_ids(&lev);
    assert_eq!(ids[0], blocker, "P3 blocking P0 ranks first: {ids:?}");
    assert!(!ids.contains(&skipped), "{ids:?}");
    assert_eq!(lev[0]["leverage"]["effective_priority"].as_i64(), Some(0));
    assert_eq!(lev[0]["leverage"]["unblocks_now"].as_i64(), Some(1));

    let uncontested = a
        .bead([
            "ready",
            "--uncontested",
            "--exclude-label",
            "wip",
            "--fields",
            "id,priority",
        ])
        .unwrap();
    let unc_ids = json_ids(&uncontested);
    assert!(!unc_ids.contains(&busy_2), "{unc_ids:?}");
    assert!(unc_ids.contains(&blocker), "{unc_ids:?}");
    let keys: Vec<&str> = uncontested[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["id", "priority"]);

    let refused = a.run(["claim", &busy_2, "--sort", "leverage", "--json"]);
    assert_eq!(code(&refused), "USAGE");

    let claimed = a
        .bead([
            "claim",
            "--next",
            "-t",
            "bug",
            "-l",
            "backend",
            "--exclude-label",
            "wip",
            "--sort",
            "leverage",
            "--uncontested",
            "--context",
        ])
        .unwrap();
    assert_eq!(claimed["issue"]["id"].as_str(), Some(blocker.as_str()));
    assert!(claimed.get("ancestors").is_some(), "{claimed:?}");
    assert!(claimed.get("dependents").is_some(), "{claimed:?}");
    assert_eq!(claimed["leverage"]["effective_priority"].as_i64(), Some(0));

    let max_prio = a.bead(["ready", "--max-priority", "1"]).unwrap();
    for item in max_prio.as_array().unwrap() {
        assert!(item["priority"].as_i64().unwrap() <= 1, "{item:?}");
    }
}

#[test]
fn ready_uncontested_excludes_directly_claimed_epics_and_plain_ready_ignores_replica() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let held_epic = create(&a, &["Directly claimed epic", "-t", "epic", "-p", "1"]);
    let held_epic_child = create(
        &a,
        &["Child of claimed epic", "--parent", &held_epic, "-p", "1"],
    );
    let free = create(&a, &["Free task", "-p", "2"]);
    a.cmd(["claim", &held_epic]).thread("peer").json().unwrap();
    let unc_after_epic = a.bead(["ready", "--uncontested"]).unwrap();
    let ids = json_ids(&unc_after_epic);
    assert!(!ids.contains(&held_epic_child), "{ids:?}");
    assert!(ids.contains(&free), "{ids:?}");

    let replica_path = a.home().join("replica.json");
    let saved_replica = std::fs::read(&replica_path).unwrap();
    std::fs::write(&replica_path, b"not valid json").unwrap();
    let plain_ready = a.bead(["ready"]).unwrap();
    assert!(!plain_ready.as_array().unwrap().is_empty());
    std::fs::write(&replica_path, saved_replica).unwrap();
}

#[test]
fn tree_renders_hierarchy_progress_blockers_and_depth_limit() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let epic = create(&a, &["Root epic", "-t", "epic", "-p", "1"]);
    let done = create(&a, &["Done child", "--parent", &epic]);
    let open = create(&a, &["Open child", "--parent", &epic]);
    let grand = create(&a, &["Grandchild", "--parent", &open]);
    let gate = create(&a, &["External gate"]);
    a.bead(["dep", "add", &grand, &gate]);
    a.bead(["close", &done, "-r", "shipped"]);

    let human = a.run(["tree", &epic]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert!(human.stdout.contains("[1/3]"), "{}", human.stdout);
    assert!(human.stdout.contains(&open), "{}", human.stdout);
    assert!(human.stdout.contains(&grand), "{}", human.stdout);
    assert!(human.stdout.contains(&gate), "{}", human.stdout);
    assert!(!human.stdout.contains(&done), "{}", human.stdout);

    let all = a.bead(["tree", &epic, "-a"]).unwrap();
    let all_nodes = all["nodes"].as_array().unwrap();
    assert_eq!(all_nodes.len(), 4);

    let shallow = a
        .bead(["tree", &epic, "--depth", "1", "--fields", "id,depth"])
        .unwrap();
    let nodes = shallow["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2, "{nodes:?}");
    assert_eq!(nodes[0]["depth"].as_i64(), Some(0));
    assert_eq!(nodes[1]["depth"].as_i64(), Some(1));
    assert!(nodes[0].as_object().unwrap().keys().len() == 2);

    let epic_uid = a.show(&epic)["uid"].as_str().unwrap().to_owned();
    let by_uid = a.bead(["tree", &epic_uid, "--by-uid"]).unwrap();
    assert_eq!(by_uid["roots"][0].as_str(), Some(epic.as_str()));

    let roots_only = a.bead(["tree", &epic, "--depth", "0"]).unwrap();
    let root_nodes = roots_only["nodes"].as_array().unwrap();
    assert_eq!(root_nodes.len(), 1, "{root_nodes:?}");
    assert_eq!(root_nodes[0]["id"].as_str(), Some(epic.as_str()));
}

#[test]
fn tree_handles_multi_parent_diamonds_depth_caps_and_rootless_parent_cycles() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let root = create(&a, &["Diamond root", "-t", "epic"]);
    let left = create(&a, &["Left branch", "--parent", &root]);
    let right = create(&a, &["Right branch", "--parent", &root]);
    let shared = create(&a, &["Shared node", "--parent", &left]);
    let leaf = create(&a, &["Shared leaf", "--parent", &shared]);
    a.bead(["dep", "add", &shared, &right, "--type", "parent-child"]);

    let full = a.bead(["tree", &root]).unwrap();
    let full_nodes = full["nodes"].as_array().unwrap();
    assert_eq!(
        full_nodes
            .iter()
            .filter(|n| n["id"].as_str() == Some(leaf.as_str()))
            .count(),
        1,
        "shared subtree must not expand twice: {full_nodes:?}"
    );
    assert!(
        full_nodes
            .iter()
            .any(|n| n["id"].as_str() == Some(shared.as_str())
                && n["shared"].as_bool() == Some(true)),
        "second occurrence should be marked shared: {full_nodes:?}"
    );

    let capped = a.bead(["tree", &root, "--depth", "2"]).unwrap();
    let capped_nodes = capped["nodes"].as_array().unwrap();
    assert!(
        capped_nodes
            .iter()
            .all(|n| n["cycle"].as_bool() != Some(true)),
        "depth-capped diamond must not report a cycle: {capped_nodes:?}"
    );

    let cyc_a = create(&a, &["Cycle A"]);
    let cyc_b = create(&a, &["Cycle B"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead([
        "dep",
        "add",
        &cyc_a,
        &cyc_b,
        "--type",
        "parent-child",
        "--offline",
    ]);
    b.bead([
        "dep",
        "add",
        &cyc_b,
        &cyc_a,
        "--type",
        "parent-child",
        "--offline",
    ]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let with_cycle = a.bead(["tree"]).unwrap();
    let cycle_nodes = with_cycle["nodes"].as_array().unwrap();
    assert!(
        cycle_nodes
            .iter()
            .any(|n| (n["id"].as_str() == Some(cyc_a.as_str())
                || n["id"].as_str() == Some(cyc_b.as_str()))
                && n["cycle"].as_bool() == Some(true)),
        "isolated parent cycle should surface in default tree: {cycle_nodes:?}"
    );
}

#[test]
fn stats_and_blocked_bottlenecks_report_health_and_subtree_scopes() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let epic = create(&a, &["Main epic", "-t", "epic", "-p", "1"]);
    let root_blk = create(&a, &["Root blocker", "--parent", &epic, "-p", "2"]);
    let mid = create(&a, &["Middle step", "--parent", &epic, "-p", "2"]);
    let leaf = create(&a, &["Leaf step", "--parent", &epic, "-p", "0"]);
    let outside = create(&a, &["Outside", "-p", "3"]);
    a.bead(["dep", "add", &mid, &root_blk]);
    a.bead(["dep", "add", &leaf, &mid]);

    let global = a.bead(["stats"]).unwrap();
    assert_eq!(global["total"].as_i64(), Some(5));
    assert_eq!(global["ready"].as_i64(), Some(2));
    assert_eq!(global["blocked"].as_i64(), Some(3));
    assert_eq!(global["missing_acceptance_criteria"].as_i64(), Some(4));

    let scoped = a.bead(["stats", &epic]).unwrap();
    assert_eq!(scoped["scope"].as_str(), Some(epic.as_str()));
    assert_eq!(scoped["total"].as_i64(), Some(4));
    assert!(!format!("{scoped:?}").contains(&outside));

    let bottlenecks = a.bead(["blocked", "--bottlenecks"]).unwrap();
    let rows = bottlenecks.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"].as_str(), Some(root_blk.as_str()));
    assert_eq!(rows[0]["effective_priority"].as_i64(), Some(0));
    assert_eq!(rows[0]["blocks_count"].as_i64(), Some(3));

    let scoped_blocked = a.bead(["blocked", &epic]).unwrap();
    let blocked_ids = json_ids(&scoped_blocked);
    assert!(blocked_ids.contains(&mid) && blocked_ids.contains(&leaf));

    let b = Machine::new(&sandbox, "b");
    let cyc_1 = create(&a, &["Unrelated loop 1"]);
    let cyc_2 = create(&a, &["Unrelated loop 2"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["dep", "add", &cyc_1, &cyc_2, "--offline"]);
    b.bead(["dep", "add", &cyc_2, &cyc_1, "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    assert_eq!(a.bead(["stats"]).unwrap()["cycles"].as_i64(), Some(1));
    assert_eq!(
        a.bead(["stats", &epic]).unwrap()["cycles"].as_i64(),
        Some(0)
    );
}
