use beadroll_test_support::{Json, Machine, Sandbox, code, json_id, json_ids};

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

    let title_alts = fields["title"].as_array().unwrap();
    let pick_a = title_alts
        .iter()
        .find(|alt| alt["value"].as_str() == Some("Title from A"))
        .expect("alt A");
    let event_id = pick_a["event"].as_str().unwrap();
    let suffix = &event_id[event_id.len() - 12..];
    let resolved_title = a
        .bead(["resolve", &key, "--field", "title", "--take", suffix])
        .unwrap();
    assert_eq!(resolved_title["title"].as_str(), Some("Title from A"));

    let resolved_status = a
        .bead(["resolve", &key, "--value", "closed", "-r", "settled"])
        .unwrap();
    assert_eq!(resolved_status["status"].as_str(), Some("closed"));
    assert_eq!(resolved_status["close_reason"].as_str(), Some("settled"));

    let after = a.bead(["conflicts"]).unwrap();
    assert_eq!(after["count"].as_i64(), Some(0));
    let _ = Json::Null;
}
