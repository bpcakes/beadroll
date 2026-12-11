use beadroll_test_support::{Machine, Sandbox, code, json, json_line, parse_json};

use super::fixture::{
    PLANTED_ATTEMPT_ID, error_message, plant_named_machine_folder, planted_blobs_for,
    planted_machine_tree, publish_events_tree_on, raw_tree_entry, set_up,
};

const LEGACY_EVENT_ID: &str = "019a5555-5555-7000-8000-000000000001";
const CANONICAL_DEPENDENT_ID: &str = "019a5555-5555-7000-8000-000000000010";

#[derive(Clone, Copy)]
enum DependentMode {
    Regular,
    Executable,
}

fn plant_dependent_legacy_history(
    sandbox: &Sandbox,
    legacy_folder: &str,
    legacy_tree: &str,
    dep_id: &str,
    mode: DependentMode,
) -> String {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let dependent = json!({
        "v": 1,
        "id": CANONICAL_DEPENDENT_ID,
        "replica": "0000cc03",
        "deps": [dep_id],
        "actor": {"agent": "test"},
        "op": "comment",
        "issue": LEGACY_EVENT_ID,
        "data": {"text": "depends on legacy predecessor"},
    });
    let dependent_line = json_line(&dependent) + "\n";
    let dependent_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(dependent_line.as_bytes()),
    );
    let blob_mode = match mode {
        DependentMode::Regular => "100644",
        DependentMode::Executable => "100755",
    };
    let dependent_folder = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("{blob_mode} blob {dependent_blob}\t000001.jsonl\n").as_bytes()),
    );
    let existing_events = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let mut rows = Vec::new();
    for line in existing_events.lines() {
        let name = line.split_once('\t').map(|(_, name)| name);
        if name != Some("0000cc03") && name != Some(legacy_folder) {
            rows.push(line.to_owned());
        }
    }
    rows.push(format!("040000 tree {dependent_folder}\t0000cc03"));
    rows.push(format!("040000 tree {legacy_tree}\t{legacy_folder}"));
    let events_body = rows.join("\n") + "\n";
    let events_tree = sandbox.origin_plumbing(&["mktree"], Some(events_body.as_bytes()));
    publish_events_tree_on(sandbox, "refs/beads/journal", &tip, &events_tree)
}

#[test]
fn publishing_edit_and_claim_refuse_to_drop_required_legacy_segment() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let existing_key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .expect("an existing issue key")
        .to_owned();
    let (legacy_segment, legacy_attempt) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_tree = planted_machine_tree(&sandbox, &legacy_segment, &legacy_attempt);
    let planted_tip = plant_dependent_legacy_history(
        &sandbox,
        "legacy-box",
        &legacy_tree,
        LEGACY_EVENT_ID,
        DependentMode::Regular,
    );

    let b = Machine::new(&sandbox, "upgraded-b");
    let synced = b.bead(["sync"]).unwrap();
    assert_eq!(synced["waiting_events"].as_i64(), Some(1), "{synced:?}");
    assert!(!b.store().join("events").join("legacy-box").exists());
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );

    let claimed = b.run(["claim", &existing_key, "--json"]);
    assert_eq!(code(&claimed), "REMOTE_DAMAGED", "{}", claimed.stderr);
    let claim_msg = error_message(&claimed);
    assert!(
        claim_msg.contains("events/legacy-box/000001.jsonl"),
        "{claim_msg}"
    );
    assert!(claim_msg.contains(LEGACY_EVENT_ID), "{claim_msg}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
    let pending_left = std::fs::read_dir(b.store().join("pending"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(pending_left, 0, "refused claim must drop unpushed pending");

    let a_created = a.run(["create", "after-legacy-dep", "--json"]);
    assert_eq!(a_created.returncode(), 0, "{}", a_created.stderr);
    let created_json = parse_json(&a_created.stdout).expect("create JSON");
    assert!(
        created_json["unpublished"].as_i64().is_some_and(|n| n > 0),
        "{created_json:?}"
    );
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
    let sync_failed = a.run(["sync", "--json"]);
    assert_eq!(
        code(&sync_failed),
        "REMOTE_DAMAGED",
        "{}",
        sync_failed.stderr
    );
    let sync_msg = error_message(&sync_failed);
    assert!(
        sync_msg.contains("events/legacy-box/000001.jsonl"),
        "{sync_msg}"
    );
    assert!(sync_msg.contains(LEGACY_EVENT_ID), "{sync_msg}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
}

#[test]
fn fencing_and_tree_repair_refuse_to_drop_required_legacy_segment() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let existing_key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .expect("an existing issue key")
        .to_owned();
    let (legacy_segment, legacy_attempt) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_tree = planted_machine_tree(&sandbox, &legacy_segment, &legacy_attempt);
    let planted_tip = plant_dependent_legacy_history(
        &sandbox,
        "legacy-box",
        &legacy_tree,
        LEGACY_EVENT_ID,
        DependentMode::Regular,
    );

    let c = Machine::new(&sandbox, "fence-c");
    std::fs::create_dir_all(c.home()).unwrap();
    std::fs::write(
        c.home().join("replica.json"),
        "{\"id\": \"0000dd04\", \"alias\": \"fence-c\"}",
    )
    .unwrap();
    c.bead(["sync"]);
    let pending_dir = c.store().join("pending");
    std::fs::create_dir_all(&pending_dir).unwrap();
    let stale_id = "019a5555-5555-7000-8000-000000000099";
    let c_replica = c.replica_id();
    let stale = json!({
        "v": 1,
        "id": stale_id,
        "replica": c_replica,
        "deps": [],
        "actor": {"agent": "test"},
        "op": "claim",
        "issue": existing_key,
        "data": {"mode": "online"},
    });
    std::fs::write(
        pending_dir.join(format!("{stale_id}.json")),
        json_line(&stale) + "\n",
    )
    .unwrap();
    let fenced = c.run(["sync", "--json"]);
    assert_eq!(code(&fenced), "REMOTE_DAMAGED", "{}", fenced.stderr);
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );

    let non_canonical_tip = plant_dependent_legacy_history(
        &sandbox,
        "legacy-box",
        &legacy_tree,
        LEGACY_EVENT_ID,
        DependentMode::Executable,
    );
    let listed_events =
        sandbox.origin_plumbing(&["ls-tree", &format!("{non_canonical_tip}:events")], None);
    let names: Vec<&str> = listed_events
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, name)| name))
        .collect();
    assert_eq!(
        names.iter().filter(|name| **name == "0000cc03").count(),
        1,
        "{listed_events}"
    );
    assert_eq!(
        names.iter().filter(|name| **name == "legacy-box").count(),
        1,
        "{listed_events}"
    );
    let dependent_listing = sandbox.origin_plumbing(
        &["ls-tree", &format!("{non_canonical_tip}:events/0000cc03")],
        None,
    );
    assert!(
        dependent_listing.starts_with("100755 blob "),
        "{dependent_listing}"
    );
    let d = Machine::new(&sandbox, "repair-d");
    let repaired = d.run(["sync", "--json"]);
    assert_eq!(code(&repaired), "REMOTE_DAMAGED", "{}", repaired.stderr);
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        non_canonical_tip
    );
}

#[test]
fn publishing_refuses_to_drop_legacy_attempt_required_by_canonical_deps() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let (legacy_segment, legacy_attempt) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_tree = planted_machine_tree(&sandbox, &legacy_segment, &legacy_attempt);
    let planted_tip = plant_dependent_legacy_history(
        &sandbox,
        "legacy-box",
        &legacy_tree,
        PLANTED_ATTEMPT_ID,
        DependentMode::Regular,
    );

    let b = Machine::new(&sandbox, "attempt-dep-b");
    let synced = b.bead(["sync"]).unwrap();
    assert_eq!(synced["waiting_events"].as_i64(), Some(1), "{synced:?}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );

    let created = a.run(["create", "after-legacy-attempt-dep", "--json"]);
    assert_eq!(created.returncode(), 0, "{}", created.stderr);
    let created_json = parse_json(&created.stdout).expect("create JSON");
    assert!(
        created_json["unpublished"].as_i64().is_some_and(|n| n > 0),
        "{created_json:?}"
    );
    let failed = a.run(["sync", "--json"]);
    assert_eq!(code(&failed), "REMOTE_DAMAGED", "{}", failed.stderr);
    let message = error_message(&failed);
    assert!(
        message.contains(&format!(
            "events/legacy-box/claims/{PLANTED_ATTEMPT_ID}.json"
        )),
        "{message}"
    );
    assert!(message.contains(PLANTED_ATTEMPT_ID), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
}

#[test]
fn publishing_refuses_to_drop_readable_legacy_predecessors_regardless_of_entry_mode() {
    for mode in ["120000", "160000"] {
        let sandbox = crate::sandbox();
        let a = set_up(&sandbox);
        let (legacy_segment, _) =
            planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
        let mut entries = raw_tree_entry(mode, b"000001.jsonl", &legacy_segment);
        // Keep the blob reachable even when Git treats the journal entry as a submodule.
        entries.extend(raw_tree_entry("100644", b"payload", &legacy_segment));
        let legacy_tree = sandbox.origin_plumbing(
            &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
            Some(&entries),
        );
        let planted_tip = plant_dependent_legacy_history(
            &sandbox,
            "legacy-box",
            &legacy_tree,
            LEGACY_EVENT_ID,
            DependentMode::Regular,
        );

        let created = a.run(["create", "after-legacy-dep", "--json"]);
        assert_eq!(created.returncode(), 0, "{}", created.stderr);
        let failed = a.run(["sync", "--json"]);
        assert_eq!(code(&failed), "REMOTE_DAMAGED", "{}", failed.stderr);
        let message = error_message(&failed);
        assert!(
            message.contains("events/legacy-box/000001.jsonl"),
            "{message}"
        );
        assert!(message.contains(LEGACY_EVENT_ID), "{message}");
        assert_eq!(
            sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
            planted_tip
        );
    }
}

#[test]
fn publishing_refuses_to_drop_legacy_predecessor_of_unrecognized_canonical_attempt() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let (legacy_segment, legacy_attempt) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_tree = planted_machine_tree(&sandbox, &legacy_segment, &legacy_attempt);

    let future_attempt_id = "019a5555-5555-7000-8000-000000000042";
    let future_attempt = json!({
        "v": 1,
        "id": future_attempt_id,
        "replica": "0000cc03",
        "deps": [LEGACY_EVENT_ID],
        "actor": {"agent": "future"},
        "op": "future_lease",
        "issue": LEGACY_EVENT_ID,
        "data": {"ttl_seconds": 60},
    });
    let future_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some((json_line(&future_attempt) + "\n").as_bytes()),
    );
    let claims_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {future_blob}\t{future_attempt_id}.json\n").as_bytes()),
    );
    let canonical_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("040000 tree {claims_tree}\tclaims\n").as_bytes()),
    );
    let existing_events = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let mut rows: Vec<String> = existing_events.lines().map(str::to_owned).collect();
    rows.push(format!("040000 tree {canonical_tree}\t0000cc03"));
    rows.push(format!("040000 tree {legacy_tree}\tlegacy-box"));
    let events_tree =
        sandbox.origin_plumbing(&["mktree"], Some((rows.join("\n") + "\n").as_bytes()));
    let planted_tip = publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &events_tree);

    let created = a.run(["create", "after-future-attempt-dep", "--json"]);
    assert_eq!(created.returncode(), 0, "{}", created.stderr);
    let failed = a.run(["sync", "--json"]);
    assert_eq!(code(&failed), "REMOTE_DAMAGED", "{}", failed.stderr);
    let message = error_message(&failed);
    assert!(
        message.contains("events/legacy-box/000001.jsonl"),
        "{message}"
    );
    assert!(message.contains(LEGACY_EVENT_ID), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
}

#[test]
fn publishing_refuses_to_drop_noncanonical_filename_legacy_predecessors() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let (legacy_segment, _) = planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let unnumbered_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {legacy_segment}\textra.jsonl\n").as_bytes()),
    );
    let planted_tip = plant_dependent_legacy_history(
        &sandbox,
        "legacy-box",
        &unnumbered_tree,
        LEGACY_EVENT_ID,
        DependentMode::Regular,
    );

    let created = a.run(["create", "after-unnumbered-legacy", "--json"]);
    assert_eq!(created.returncode(), 0, "{}", created.stderr);
    let failed = a.run(["sync", "--json"]);
    assert_eq!(code(&failed), "REMOTE_DAMAGED", "{}", failed.stderr);
    let message = error_message(&failed);
    assert!(
        message.contains("events/legacy-box/extra.jsonl"),
        "{message}"
    );
    assert!(message.contains(LEGACY_EVENT_ID), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );

    // A noncanonical claim filename inside a canonical replica folder is also protected when
    // canonical history depends on an event it defines.
    let (_, canonical_replica_attempt) =
        planted_blobs_for(&sandbox, "0000dd04", "ex-canonical", "canonical-named");
    let claims_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {canonical_replica_attempt}\tLEGACY.json\n").as_bytes()),
    );
    let replica_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("040000 tree {claims_tree}\tclaims\n").as_bytes()),
    );
    let second_tip = plant_dependent_legacy_history(
        &sandbox,
        "0000dd04",
        &replica_tree,
        PLANTED_ATTEMPT_ID,
        DependentMode::Regular,
    );
    let failed = a.run(["sync", "--json"]);
    assert_eq!(code(&failed), "REMOTE_DAMAGED", "{}", failed.stderr);
    let message = error_message(&failed);
    assert!(
        message.contains("events/0000dd04/claims/LEGACY.json"),
        "{message}"
    );
    assert!(message.contains(PLANTED_ATTEMPT_ID), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        second_tip
    );
}

#[test]
fn exceeding_the_legacy_scan_limit_leaves_no_pending_claim_or_receipt() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let original_events =
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal:events"], None);
    let file = sandbox.root().join("legacy-segment");
    std::fs::File::create(&file)
        .unwrap()
        .set_len(beadroll_git::MAX_TREE_RAW_BYTES as u64 + 1)
        .unwrap();
    let blob = sandbox.origin_plumbing(&["hash-object", "-w", file.to_str().unwrap()], None);
    let tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {blob}\t000001.jsonl\n").as_bytes()),
    );
    let tip = plant_named_machine_folder(&sandbox, b"legacy-box", &tree);
    let claim = a.run(["claim", &key, "--json"]);
    assert_eq!(code(&claim), "GIT_ERROR", "{}", claim.stderr);
    assert!(error_message(&claim).contains("exceeds the legacy scan limit"));
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip
    );
    assert!(
        std::fs::read_dir(a.store().join("pending"))
            .unwrap()
            .next()
            .is_none()
    );

    publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &original_events);
    a.bead(["claim", &key]).unwrap();
}
