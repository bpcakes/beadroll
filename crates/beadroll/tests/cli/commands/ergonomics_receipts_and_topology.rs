use std::path::PathBuf;

use beadroll_test_support::{Json, Machine, Sandbox, code, git, json_id, json_ids, parse_json};

use crate::fixtures::crashing_after_push;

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
fn claim_next_retry_with_context_or_fields_recognizes_accepted_claim() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let first = create(&a, &["First ready", "-p", "0"]);
    let _second = create(&a, &["Second ready", "-p", "1"]);
    a.bead(["sync"]);

    let crashed = crashing_after_push(&a, &["claim", "--next", "--json"]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    let retried = a
        .bead(["claim", "--next", "--context", "--fields", "issue"])
        .unwrap();
    assert_eq!(
        retried["issue"]["id"].as_str(),
        Some(first.as_str()),
        "retry with output flags must recognize the accepted claim: {retried:?}"
    );
    let claims = a.bead(["claims"]).unwrap();
    let held = claims["claims"].as_array().unwrap();
    assert_eq!(
        held.len(),
        1,
        "output flags on retry must not claim a second issue: {held:?}"
    );
    assert_eq!(held[0]["id"].as_str(), Some(first.as_str()));
}

#[test]
fn resolve_take_normalizes_legacy_boolean_priority() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Legacy bool priority"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
    let info_b = b.bead(["info"]).unwrap();
    let ws_b = PathBuf::from(info_b["path"].as_str().unwrap());
    let synth_dir = ws_b.join("events").join("b1b2c3d4");
    std::fs::create_dir_all(&synth_dir).unwrap();
    let bool_event = "01ff0000-0000-7000-8000-000000000021";
    let line = format!(
        r#"{{"v":1,"id":"{bool_event}","replica":"b1b2c3d4","deps":["{uid}"],"actor":{{"agent":"codex"}},"op":"set","issue":"{uid}","data":{{"fields":{{"priority":true}}}}}}"#
    );
    std::fs::write(synth_dir.join("000001.jsonl"), format!("{line}\n")).unwrap();

    a.bead(["update", &key, "-p", "3", "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let resolved = a
        .bead(["resolve", &key, "--field", "priority", "--take", bool_event])
        .unwrap();
    assert_eq!(
        resolved["priority"].as_i64(),
        Some(1),
        "legacy boolean priority true must normalize to integer 1: {resolved:?}"
    );
}

#[test]
fn prime_sync_propagates_config_errors_and_diff_sync_notes_adopted_unpublished() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let _published = create(&a, &["Published item"]);
    a.bead(["sync"]);

    let moved = sandbox.root().join("moved-unpub.git");
    git(
        [
            "clone",
            "--mirror",
            sandbox.origin().to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
        None,
    );

    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let local = create(&b, &["Local offline work", "--offline"]);
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );
    let diffed = b
        .cmd(["diff", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(diffed.returncode(), 0, "{}", diffed.stderr);
    let diff_body = parse_json(&diffed.stdout).unwrap();
    assert!(
        diff_body["unpublished"].as_i64().unwrap_or(0) >= 1,
        "diff --sync fallback must finalize unpublished count against adopted workspace: {diff_body:?}"
    );
    assert!(
        diff_body["issues_touched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"].as_str() == Some(local.as_str())),
        "{diff_body:?}"
    );

    let broken = Machine::new(&sandbox, "broken-cfg");
    std::fs::write(broken.checkout().join(".beadroll.json"), "{not valid json").unwrap();
    let prime_sync = broken.run(["prime", "--sync", "--json"]);
    assert_eq!(prime_sync.returncode(), 1, "{}", prime_sync.stdout);
    assert_eq!(code(&prime_sync), "CONFIG");

    let prime_local = broken.run(["prime", "--json"]);
    assert_eq!(prime_local.returncode(), 0, "{}", prime_local.stderr);
}

#[test]
fn disputed_unclaimed_close_omits_epic_feedback_and_bulk_close_shares_ancestry() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let epic = create(&a, &["Parent epic", "--type", "epic"]);
    let child = create(&a, &["Unclaimed child", "--parent", &epic]);
    b.bead(["sync"]);

    b.bead(["update", &child, "--status", "blocked"]);
    let disputed_close = a.run(["close", &child, "-r", "done", "--json"]);
    assert_eq!(disputed_close.returncode(), 0, "{}", disputed_close.stderr);
    let rows = parse_json(&disputed_close.stdout).unwrap();
    assert!(
        rows[0].get("epic_progress").is_none(),
        "disputed close must not credit parent epic_progress: {rows:?}"
    );
    assert!(
        rows[0]["conflicted"]
            .as_array()
            .is_some_and(|d| d.iter().any(|f| f.as_str() == Some("status"))),
        "{rows:?}"
    );

    let epic2 = create(&a, &["Human conflict epic", "--type", "epic"]);
    let child2 = create(&a, &["Human conflict child", "--parent", &epic2]);
    b.bead(["sync"]);
    b.bead(["update", &child2, "--status", "blocked"]);
    let human = a.run(["close", &child2, "-r", "done"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert!(
        human.stdout.contains("status has a concurrent conflict"),
        "human close must warn when post-exchange status is disputed: {}",
        human.stdout
    );

    let blocker = create(&a, &["Top blocker"]);
    let g0 = create(&a, &["Chain root", "--type", "epic"]);
    let g1 = create(&a, &["Chain mid", "--parent", &g0]);
    let leaf1 = create(&a, &["Leaf one", "--parent", &g1]);
    let leaf2 = create(&a, &["Leaf two", "--parent", &g1]);
    let unrelated = create(&a, &["Unrelated close"]);
    a.bead(["dep", "add", &g0, &blocker]);

    let bulk = a
        .bead(["close", &blocker, &unrelated, "-r", "batch"])
        .unwrap();
    let bulk_rows = bulk.as_array().unwrap();
    let b0_unblocked = json_ids(&bulk_rows[0]["unblocked"]);
    assert!(
        b0_unblocked.contains(&leaf1) && b0_unblocked.contains(&leaf2),
        "blocker must own all leaves unblocked through shared ancestor chain: {bulk_rows:?}"
    );
    assert!(
        bulk_rows[1].get("unblocked").is_none(),
        "unrelated close must not receive shared-chain leaves: {bulk_rows:?}"
    );
}

#[test]
fn tree_cross_edge_preserves_counts_and_connected_cycles_pick_source_scc() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let s0 = create(&a, &["Spine top", "--type", "epic"]);
    let side0 = create(&a, &["Side leaf", "--parent", &s0]);
    let hub = create(&a, &["Cross hub", "--parent", &s0]);
    let left = create(&a, &["Sibling A", "--parent", &hub]);
    let right = create(&a, &["Sibling B", "--parent", &hub]);
    a.bead(["dep", "add", &left, &right, "--type", "parent-child"]);
    a.bead(["close", &side0]);
    a.bead(["close", &left]);

    let dag_tree = a.bead(["tree", &s0, "--all"]).unwrap();
    let dag_nodes = dag_tree["nodes"].as_array().unwrap();
    for (key, expected) in [
        (s0.as_str(), (2, 4)),
        (hub.as_str(), (1, 2)),
        (right.as_str(), (1, 1)),
    ] {
        let node = dag_nodes
            .iter()
            .find(|n| n["id"].as_str() == Some(key))
            .unwrap_or_else(|| panic!("missing {key}"));
        assert_eq!(progress_of(node), Some(expected), "{key}: {node:?}");
    }

    let cycle_sandbox = crate::sandbox();
    let c_machine = init_machine(&cycle_sandbox, "cycles");
    let cyc_a = create(&c_machine, &["Upstream A", "-p", "2"]);
    let cyc_b = create(&c_machine, &["Upstream B", "-p", "2"]);
    let cyc_c = create(&c_machine, &["Downstream C", "-p", "0"]);
    let cyc_d = create(&c_machine, &["Downstream D", "-p", "0"]);
    let info = c_machine.bead(["info"]).unwrap();
    let ws = PathBuf::from(info["path"].as_str().unwrap());
    let uid_of = |key: &str| c_machine.show(key)["uid"].as_str().unwrap().to_owned();
    let (ua, ub, uc, ud) = (
        uid_of(&cyc_a),
        uid_of(&cyc_b),
        uid_of(&cyc_c),
        uid_of(&cyc_d),
    );
    let synth = ws.join("events").join("e1e2e3e4");
    std::fs::create_dir_all(&synth).unwrap();
    let id_of = |seq: u8| format!("01ff0000-0000-7000-8000-0000000000{seq:02x}");
    let dep_line = |seq: u8, prev: Option<u8>, child: &str, parent: &str| {
        let deps = match prev {
            Some(p) => format!(r#"["{}","{child}","{parent}"]"#, id_of(p)),
            None => format!(r#"["{child}","{parent}"]"#),
        };
        format!(
            r#"{{"v":1,"id":"{}","replica":"e1e2e3e4","deps":{deps},"actor":{{"agent":"codex"}},"op":"dep_add","issue":"{child}","data":{{"to":"{parent}","type":"parent-child"}}}}"#,
            id_of(seq)
        )
    };
    let segment = [
        dep_line(1, None, &ub, &ua),
        dep_line(2, Some(1), &ua, &ub),
        dep_line(3, Some(2), &ud, &uc),
        dep_line(4, Some(3), &uc, &ud),
        dep_line(5, Some(4), &uc, &ua),
    ]
    .join("\n");
    std::fs::write(synth.join("000001.jsonl"), format!("{segment}\n")).unwrap();

    let cycle_tree = c_machine.bead(["tree", "--all"]).unwrap();
    let roots: Vec<&str> = cycle_tree["roots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert_eq!(
        roots.len(),
        1,
        "only the upstream source SCC should be chosen as root: {cycle_tree:?}"
    );
    assert!(
        roots[0] == cyc_a || roots[0] == cyc_b,
        "downstream cycle must not be emitted as a synthetic root: {cycle_tree:?}"
    );
}

#[test]
fn prime_active_peers_tracks_owner_activity_and_schema_and_git_commits_stay_clean() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let i1 = create(&a, &["Alice task"]);
    let i2 = create(&a, &["Bob task"]);

    let alice_claim = a.bead(["claim", &i1, "--actor", "alice"]).unwrap();
    let alice_since = alice_claim[0]["claim"]["since"]
        .as_str()
        .unwrap()
        .to_owned();
    a.cmd(["claim", &i2, "--actor", "bob", "--json"])
        .env("BEAD_FAILPOINTS", "clock=offset(120000)")
        .run();
    a.cmd([
        "comments",
        "add",
        &i2,
        "bob working",
        "--actor",
        "bob",
        "--json",
    ])
    .env("BEAD_FAILPOINTS", "clock=offset(180000)")
    .run();

    let prime = a.bead(["prime", "--actor", "observer"]).unwrap();
    let peers = prime["active_peers"].as_array().unwrap();
    let alice = peers
        .iter()
        .find(|p| p["owner"].as_str() == Some("alice"))
        .expect("alice listed in active_peers");
    assert_eq!(
        alice["last_activity"].as_str(),
        Some(alice_since.as_str()),
        "bob's activity on the same machine/thread must not update alice's last_activity: {peers:?}"
    );

    let schema = a.bead(["schema"]).unwrap();
    let unresolved = schema["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["code"].as_str() == Some("UNRESOLVED"))
        .expect("UNRESOLVED present in schema");
    assert_eq!(unresolved["retryable"], Json::Bool(false), "{unresolved:?}");
    assert!(
        unresolved["recovery"]
            .as_str()
            .is_some_and(|r| r.contains("retryable") && r.contains("hint")),
        "{unresolved:?}"
    );

    git(["config", "log.showSignature", "true"], Some(a.checkout()));
    let ctx = a.bead(["context", &i1]).unwrap();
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
