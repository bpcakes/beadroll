use beadroll_test_support::{Json, Machine, code, json_ids, parse_json};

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

#[test]
fn epic_finish_ranks_ready_to_close_epic_ahead_of_unfinished_work() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "ef");
    let finishable = create(&a, &["Finishable epic", "-t", "epic", "-p", "3"]);
    let done_child = create(&a, &["Done child", "--parent", &finishable, "-p", "2"]);
    a.bead(["close", &done_child, "-r", "done"]).unwrap();

    let busy = create(&a, &["Busy epic", "-t", "epic", "-p", "0"]);
    let busy_1 = create(&a, &["Busy 1", "--parent", &busy, "-p", "0"]);
    let _busy_2 = create(&a, &["Busy 2", "--parent", &busy, "-p", "1"]);
    let empty_epic = create(&a, &["Empty placeholder epic", "-t", "epic", "-p", "0"]);

    let ranked = a.bead(["ready", "--sort", "epic-finish"]).unwrap();
    let ids = json_ids(&ranked);
    assert_eq!(ids[0], finishable, "{ranked:?}");
    assert_eq!(
        ranked[0]["leverage"]["epic_remaining"].as_i64(),
        Some(0),
        "{ranked:?}"
    );
    let busy_pos = ids.iter().position(|id| id == &busy_1).unwrap();
    let empty_pos = ids.iter().position(|id| id == &empty_epic).unwrap();
    assert!(
        busy_pos < empty_pos,
        "empty epic must not outrank unfinished epic: {ranked:?}"
    );

    let human = a.cmd(["ready", "--sort", "epic-finish"]).run();
    human.assert_ok();
    assert!(human.stdout.contains("ready to close"), "{}", human.stdout);

    let ctx = a.bead(["context", &finishable]).unwrap();
    assert_eq!(
        ctx["leverage"]["epic_remaining"].as_i64(),
        Some(0),
        "{ctx:?}"
    );

    let claimed = a
        .bead(["claim", "--next", "--sort", "epic-finish"])
        .unwrap();
    assert_eq!(claimed[0]["id"].as_str(), Some(finishable.as_str()));
}

#[test]
fn ready_fields_leverage_populates_under_default_and_recent_sorts() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "lev-fields");
    let blocker = create(&a, &["Root blocker", "-p", "2"]);
    let waiter = create(&a, &["Blocked urgent", "-p", "0"]);
    a.bead(["dep", "add", &waiter, &blocker]).unwrap();

    let default_plain = a.bead(["ready"]).unwrap();
    assert!(
        default_plain[0].get("leverage").is_none(),
        "default ready without --fields leverage stays compact: {default_plain:?}"
    );

    for args in [
        vec!["ready", "--fields", "id,leverage"],
        vec!["ready", "--fields", "leverage"],
        vec!["ready", "--sort", "recent", "--fields", "id,leverage"],
    ] {
        let rows = a.bead(args).unwrap();
        let arr = rows.as_array().unwrap();
        assert_eq!(arr.len(), 1, "{rows:?}");
        assert_eq!(
            arr[0]["leverage"]["unblocks_now"].as_i64(),
            Some(1),
            "{rows:?}"
        );
        assert_eq!(
            arr[0]["leverage"]["effective_priority"].as_i64(),
            Some(0),
            "{rows:?}"
        );
    }
}

#[test]
fn update_parent_cycle_reports_witness_and_create_cycle_uses_code_true_hint() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "cyc-hint");
    let parent = create(&a, &["Parent"]);
    let child = create(&a, &["Child", "--parent", &parent]);

    let self_parent = a.run(["update", &parent, "--parent", &parent, "--json"]);
    assert_eq!(self_parent.returncode(), 1, "{}", self_parent.stdout);
    assert_eq!(code(&self_parent), "CYCLE");
    let self_err = parse_json(&self_parent.stderr).unwrap();
    assert_eq!(self_err["error"]["retryable"], Json::Bool(false));
    assert_eq!(
        self_err["error"]["details"]["cycle"],
        Json::Array(vec![
            Json::from(parent.as_str()),
            Json::from(parent.as_str())
        ])
    );
    assert!(
        self_err["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("details.cycle")),
        "{self_err:?}"
    );

    let invert = a.run(["update", &parent, "--parent", &child, "--json"]);
    assert_eq!(invert.returncode(), 1, "{}", invert.stdout);
    assert_eq!(code(&invert), "CYCLE");
    let invert_err = parse_json(&invert.stderr).unwrap();
    assert!(
        invert_err["error"]["details"]["cycle"]
            .as_array()
            .is_some_and(|path| path.len() >= 2),
        "{invert_err:?}"
    );

    let created = a.run([
        "create",
        "Bad cycle child",
        "--parent",
        &parent,
        "--deps",
        &format!("blocks:{parent}"),
        "--json",
    ]);
    assert_eq!(created.returncode(), 1, "{}", created.stdout);
    assert_eq!(code(&created), "CYCLE");
    let create_err = parse_json(&created.stderr).unwrap();
    assert!(
        create_err["error"].get("details").is_none(),
        "{create_err:?}"
    );
    let hint = create_err["error"]["hint"].as_str().unwrap();
    assert!(
        !hint.contains("details") && !hint.contains("dep cycles"),
        "default CYCLE hint must stay true when no details are attached: {hint:?}"
    );
}

#[test]
fn conflicts_and_resolve_list_and_settle_concurrent_field_and_status_disputes() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Original title"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead([
        "update",
        &key,
        "--title",
        "Title from A",
        "--status",
        "blocked",
        "--offline",
    ]);
    b.bead([
        "update",
        &key,
        "--title",
        "Title from B",
        "--status",
        "deferred",
        "--offline",
    ]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let listed = a.bead(["conflicts"]).unwrap();
    assert_eq!(listed["count"].as_i64(), Some(1));
    let fields = listed["conflicts"][0]["fields"].as_object().unwrap();
    assert!(fields.contains_key("title") && fields.contains_key("status"));

    let conflicted_list = a.bead(["list", "--conflicted", "-a"]).unwrap();
    assert_eq!(json_ids(&conflicted_list["issues"]), [key.as_str()]);

    let ambiguous = a.run(["resolve", &key, "--json"]);
    assert_eq!(code(&ambiguous), "VALIDATION");

    let blank_title = a.run([
        "resolve", &key, "--field", "title", "--value", "   ", "--json",
    ]);
    assert_eq!(code(&blank_title), "VALIDATION");

    let title_alts = fields["title"].as_array().unwrap();
    let pick_a = title_alts
        .iter()
        .find(|alt| alt["value"].as_str() == Some("Title from A"))
        .expect("alt A");
    let other = title_alts
        .iter()
        .find(|alt| alt["value"].as_str() != Some("Title from A"))
        .expect("alt B");
    let event_id = pick_a["event"].as_str().unwrap();
    let other_id = other["event"].as_str().unwrap();
    let suffix = &event_id[event_id.len() - 12..];
    let suffix_rejected = a.run([
        "resolve", &key, "--field", "title", "--take", suffix, "--json",
    ]);
    assert_eq!(code(&suffix_rejected), "VALIDATION");
    let unique_len = event_id
        .bytes()
        .zip(other_id.bytes())
        .position(|(a, b)| a != b)
        .expect("distinct event ids")
        + 1;
    let prefix = &event_id[..unique_len];
    let resolved_title = a
        .bead(["resolve", &key, "--field", "title", "--take", prefix])
        .unwrap();
    assert_eq!(resolved_title["title"].as_str(), Some("Title from A"));

    let resolved_status = a
        .bead(["resolve", &key, "--value", "closed", "-r", "settled"])
        .unwrap();
    assert_eq!(resolved_status["status"].as_str(), Some("closed"));
    assert_eq!(resolved_status["close_reason"].as_str(), Some("settled"));

    let already_settled = a.run([
        "resolve", &key, "--field", "status", "--value", "open", "--json",
    ]);
    assert_eq!(code(&already_settled), "VALIDATION");

    let after = a.bead(["conflicts"]).unwrap();
    assert_eq!(after["count"].as_i64(), Some(0));
    let _ = Json::Null;
}

#[test]
fn resolve_preserves_tombstone_reason_and_reports_superseded_named_close() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let deleted = create(&a, &["Delete target"]);
    let raced = create(&a, &["Raced target"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead([
        "delete",
        &deleted,
        "-r",
        "duplicate of another task",
        "--offline",
    ]);
    b.bead(["update", &deleted, "--status", "deferred", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let listed = a.bead(["conflicts"]).unwrap();
    let alts = listed["conflicts"][0]["fields"]["status"]
        .as_array()
        .unwrap();
    let tomb = alts
        .iter()
        .find(|alt| alt["value"].as_str() == Some("tombstone"))
        .expect("tombstone alt");
    let resolved = a
        .bead([
            "resolve",
            &deleted,
            "--take",
            tomb["event"].as_str().unwrap(),
        ])
        .unwrap();
    assert_eq!(resolved["status"].as_str(), Some("tombstone"));
    assert_eq!(
        resolved["close_reason"].as_str(),
        Some("duplicate of another task")
    );
    let exported = a.run(["export"]);
    assert_eq!(exported.returncode(), 0, "{}", exported.stderr);
    assert!(
        exported
            .stdout
            .contains("\"delete_reason\":\"duplicate of another task\""),
        "{}",
        exported.stdout
    );

    b.bead(["update", &raced, "--status", "blocked", "--offline"]);
    a.bead(["claim", &raced]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    b.bead(["resolve", &raced, "--value", "open", "--force"]);
    b.bead(["takeover", &raced, "-r", "mine now"]);

    let stale = a.run([
        "resolve", &raced, "--value", "closed", "-r", "late", "--json",
    ]);
    assert_eq!(stale.returncode(), 0, "{}", stale.stderr);
    let body = beadroll_test_support::parse_json(&stale.stdout).unwrap();
    assert!(
        body["superseded"]
            .as_str()
            .is_some_and(|s| s.contains("ignored")),
        "{body:?}"
    );
    assert_eq!(body["status"].as_str(), Some("in_progress"), "{body:?}");
}

#[test]
fn resolve_refuses_in_progress_via_take_and_default_selection() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let wip = create(&a, &["Disputed WIP"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    b.bead(["update", &wip, "--status", "blocked", "--offline"]);
    a.bead(["claim", &wip]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let conflicts = a.bead(["conflicts"]).unwrap();
    let status_alts = conflicts["conflicts"][0]["fields"]["status"]
        .as_array()
        .expect("status conflict");
    let in_prog = status_alts
        .iter()
        .find(|alt| alt["value"].as_str() == Some("in_progress"))
        .expect("in_progress alt");
    let by_take = a.run([
        "resolve",
        &wip,
        "--take",
        in_prog["event"].as_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&by_take), "VALIDATION");

    let by_default = a.run(["resolve", &wip, "--json"]);
    assert_eq!(code(&by_default), "VALIDATION");
}
