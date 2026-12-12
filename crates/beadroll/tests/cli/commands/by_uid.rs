mod races;
mod recovery;
mod retries;

use beadroll_test_support::{Json, Machine, code, json, json_id, json_lines, parse_json};

use super::fixtures::{machine, record};

#[track_caller]
fn retry_without_rebuild(machine: &Machine, args: &[&str]) -> Json {
    let run = machine
        .cmd(args)
        .env("BEAD_FAILPOINTS", retries::NO_REBUILD)
        .run();
    assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
    parse_json(&run.stdout).expect("JSON output")
}

fn uid_of(value: &Json) -> String {
    value["uid"]
        .as_str()
        .expect("issue JSON has a string uid")
        .to_owned()
}

fn event_count(m: &Machine) -> i64 {
    m.bead(["info"]).unwrap()["events"]
        .as_i64()
        .expect("event count")
}

fn bead_json(m: &Machine, args: &[&str]) -> Json {
    let run = m.run(std::iter::once("--json").chain(args.iter().copied()));
    assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
    parse_json(&run.stdout).expect("valid JSON output")
}

fn assert_code(m: &Machine, args: &[&str], expected: &str) {
    let run = m.run(std::iter::once("--json").chain(args.iter().copied()));
    assert_eq!(run.returncode(), 1, "{args:?}: {run:?}");
    assert!(run.stdout.is_empty(), "{args:?}: {}", run.stdout);
    assert_eq!(code(&run), expected, "{args:?}: {}", run.stderr);
}

fn setup_collision(sandbox: &beadroll_test_support::Sandbox) -> (Machine, String, String, String) {
    let m = machine(sandbox, "collision");
    let created = m.bead(["create", "Issue A"]).unwrap();
    let a_key = json_id(&created);
    let a_uid = uid_of(&created);

    let export = sandbox.root().join("collide.jsonl");
    let b_record = record(&a_uid, "Issue B", json!({}));
    std::fs::write(&export, json_lines(&[b_record])).expect("import file");
    m.bead(["import", export.to_str().expect("UTF-8 path")]);

    let shown_by_key = bead_json(&m, &["show", "--", &a_uid]);
    let b_uid = uid_of(&shown_by_key.as_array().unwrap()[0]);
    assert_ne!(b_uid, a_uid);
    (m, a_key, a_uid, b_uid)
}

#[test]
fn colliding_key_and_uid_stay_disjoint_for_comments_and_show() {
    let sandbox = crate::sandbox();
    let (m, a_key, a_uid, _) = setup_collision(&sandbox);

    let human_show_b = m.run(["show", "--", &a_uid]);
    assert_eq!(human_show_b.returncode(), 0, "{}", human_show_b.stderr);
    assert!(
        human_show_b.stdout.contains("Issue B"),
        "{}",
        human_show_b.stdout
    );

    let human_add = m.run(["comments", "--by-uid", "add", "--", &a_uid, "decision"]);
    assert_eq!(human_add.returncode(), 0, "{}", human_add.stderr);
    assert!(
        human_add.stdout.contains(&a_key),
        "expected comment on {a_key}: {}",
        human_add.stdout
    );

    let a_comments = m.bead(["comments", "--by-uid", &a_uid]).unwrap();
    let a_comments = a_comments.as_array().unwrap();
    assert_eq!(a_comments.len(), 1, "{a_comments:?}");
    assert_eq!(a_comments[0]["text"].as_str(), Some("decision"));

    let b_comments = bead_json(&m, &["comments", "--", &a_uid]);
    assert!(
        b_comments.as_array().unwrap().is_empty(),
        "comment leaked onto B: {b_comments:?}"
    );

    let shown_by_uid = &bead_json(&m, &["show", "--by-uid", "--", &a_uid])
        .as_array()
        .unwrap()[0]
        .clone();
    assert_eq!(shown_by_uid["id"].as_str(), Some(a_key.as_str()));
    assert_eq!(shown_by_uid["uid"].as_str(), Some(a_uid.as_str()));
    assert_eq!(shown_by_uid["title"].as_str(), Some("Issue A"));
}

#[test]
fn colliding_key_and_uid_stay_disjoint_for_list_dep_and_close() {
    let sandbox = crate::sandbox();
    let (m, a_key, a_uid, b_uid) = setup_collision(&sandbox);

    let listed_by_uid = m.bead(["list", "--by-uid", "--id", &a_uid]).unwrap();
    let uid_items = listed_by_uid["issues"].as_array().unwrap();
    assert_eq!(uid_items.len(), 1);
    assert_eq!(uid_items[0]["uid"].as_str(), Some(a_uid.as_str()));

    let listed_by_key = m.bead(["list", "--id", &a_uid]).unwrap();
    let key_items = listed_by_key["issues"].as_array().unwrap();
    assert_eq!(key_items.len(), 1);
    assert_eq!(key_items[0]["uid"].as_str(), Some(b_uid.as_str()));

    m.bead(["dep", "--by-uid", "add", &a_uid, &b_uid]);
    let deps = m.bead(["dep", "--by-uid", "list", &a_uid]).unwrap();
    assert_eq!(deps["dependencies"][0]["id"].as_str(), Some(a_uid.as_str()));

    m.bead(["close", "--by-uid", &a_uid, "-r", "done"]);
    assert_eq!(m.show(&a_key)["status"].as_str(), Some("closed"));
    assert_eq!(m.show(&a_uid)["status"].as_str(), Some("open"));
}

#[test]
fn query_issue_json_exposes_canonical_uid_while_other_contracts_stay_unchanged() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "json-uid-read");

    let parent = m.bead(["create", "Epic", "-t", "epic"]).unwrap();
    let parent_uid = uid_of(&parent);
    assert_eq!(parent_uid, parent_uid.to_ascii_lowercase());
    assert_eq!(parent_uid.len(), 36);

    let silent = m.bead(["create", "Silent", "--silent"]).unwrap();
    assert!(silent.get("id").is_some());
    assert!(silent.get("uid").is_none(), "{silent:?}");

    let child = m
        .bead(["create", "Child", "--by-uid", "--parent", &parent_uid])
        .unwrap();
    let child_uid = uid_of(&child);

    let listed = m.bead(["list", "--all"]).unwrap();
    for item in listed["issues"].as_array().unwrap() {
        let uid = uid_of(item);
        assert_eq!(uid, uid.to_ascii_lowercase());
        assert_eq!(uid.len(), 36);
    }

    let ready = m.bead(["ready"]).unwrap();
    assert!(
        ready
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["uid"].as_str() == Some(child_uid.as_str()))
    );

    let blocked = m.bead(["blocked"]).unwrap();
    assert_eq!(blocked[0]["uid"].as_str(), Some(parent_uid.as_str()));

    let searched = m.bead(["search", "Child"]).unwrap();
    assert_eq!(searched[0]["uid"].as_str(), Some(child_uid.as_str()));

    let tree = m.bead(["dep", "--by-uid", "tree", &child_uid]).unwrap();
    assert_eq!(tree["nodes"][0]["uid"].as_str(), Some(child_uid.as_str()));

    m.bead(["comments", "--by-uid", "add", &parent_uid, "note"]);
    let comments = m.bead(["comments", "--by-uid", &parent_uid]).unwrap();
    assert!(comments[0].get("uid").is_none(), "{comments:?}");

    let logged = m.bead(["log", "--by-uid", &parent_uid]).unwrap();
    assert!(logged[0].get("uid").is_none(), "{logged:?}");

    for line in m.export().lines() {
        let exported = parse_json(line).expect("exported JSONL line");
        assert!(exported.get("uid").is_none(), "{exported:?}");
    }
}

#[test]
fn mutation_issue_json_exposes_canonical_uid() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "json-uid-write");
    let created = m.bead(["create", "Work"]).unwrap();
    let uid = uid_of(&created);

    for args in [
        &["claim", "--by-uid", &uid][..],
        &["update", "--by-uid", &uid, "--notes", "working"],
        &["release", "--by-uid", &uid],
        &["close", "--by-uid", &uid, "-r", "done"],
        &["reopen", "--by-uid", &uid],
        &["delete", "--by-uid", &uid, "-r", "drop"],
    ] {
        let out = m.bead(args).unwrap();
        assert_eq!(out[0]["uid"].as_str(), Some(uid.as_str()), "{args:?}");
    }
}

#[test]
fn uppercase_and_mixed_case_uids_work_across_every_issue_slot() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "casing");

    let epic_a = m.bead(["create", "Epic A", "-t", "epic"]).unwrap();
    let epic_b = m.bead(["create", "Epic B", "-t", "epic"]).unwrap();
    let blocker = m.bead(["create", "Blocker"]).unwrap();
    let note_issue = m.bead(["create", "Related"]).unwrap();

    let epic_a_upper = uid_of(&epic_a).to_ascii_uppercase();
    let epic_b_upper = uid_of(&epic_b).to_ascii_uppercase();
    let blocker_uid = uid_of(&blocker);
    let blocker_mixed = format!(
        "{}{}",
        blocker_uid[..18].to_ascii_uppercase(),
        &blocker_uid[18..]
    );
    let related_upper = uid_of(&note_issue).to_ascii_uppercase();

    let deps = format!("blocks:{blocker_mixed}, related:{related_upper}");
    let child = m
        .bead([
            "create",
            "ex-not-a-uid-title",
            "--by-uid",
            "--parent",
            &epic_a_upper,
            "--deps",
            &deps,
        ])
        .unwrap();
    let child_uid = uid_of(&child);
    let child_upper = child_uid.to_ascii_uppercase();
    assert_eq!(child["title"].as_str(), Some("ex-not-a-uid-title"));
    assert_eq!(child["parent"].as_str(), epic_a["id"].as_str());

    let listed_parent = m
        .bead(["list", "--by-uid", "--parent", &epic_a_upper])
        .unwrap();
    assert_eq!(listed_parent["issues"].as_array().unwrap().len(), 1);
    assert_eq!(
        listed_parent["issues"][0]["uid"].as_str(),
        Some(child_uid.as_str())
    );

    let both = format!("{epic_a_upper}, {child_upper}");
    let listed_ids = m.bead(["list", "--by-uid", "--id", &both]).unwrap();
    assert_eq!(listed_ids["total"].as_i64(), Some(2));

    let ready_blocked = m.bead(["ready", "--by-uid", &epic_a_upper]).unwrap();
    assert!(ready_blocked.as_array().unwrap().is_empty());

    m.bead([
        "dep",
        "--by-uid",
        "remove",
        &child_upper,
        &blocker_mixed,
        "--type",
        "blocks",
    ]);

    for args in [
        &["ready", "--by-uid", &epic_a_upper][..],
        &["ready", "--by-uid", "--epic", &epic_a_upper],
        &["ready", "--by-uid", "--parent", &epic_a_upper],
    ] {
        let ready = m.bead(args).unwrap();
        let ready = ready.as_array().unwrap();
        assert_eq!(ready.len(), 1, "{args:?}: {ready:?}");
        assert_eq!(ready[0]["uid"].as_str(), Some(child_uid.as_str()));
    }

    let claimed = m
        .bead(["claim", "--next", "--by-uid", &epic_a_upper])
        .unwrap();
    assert_eq!(claimed[0]["uid"].as_str(), Some(child_uid.as_str()));

    let updated = m
        .bead([
            "update",
            "--by-uid",
            &child_upper,
            "--parent",
            &epic_b_upper,
            "--title",
            "Moved",
        ])
        .unwrap();
    assert_eq!(updated[0]["parent"].as_str(), epic_b["id"].as_str());

    let log_rows = m.bead(["log", "--by-uid", &child_upper]).unwrap();
    assert!(!log_rows.as_array().unwrap().is_empty());

    m.bead([
        "close",
        "--by-uid",
        "--recursive",
        &epic_b_upper,
        "-r",
        "done",
    ]);
    assert_eq!(
        m.bead(["show", "--by-uid", &child_upper]).unwrap()[0]["status"].as_str(),
        Some("closed")
    );
    assert_eq!(
        m.bead(["show", "--by-uid", &epic_b_upper]).unwrap()[0]["status"].as_str(),
        Some("closed")
    );
}

#[test]
fn malformed_uids_fail_validation_before_first_write() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "validation");
    let created = m.bead(["create", "Target"]).unwrap();
    let key = json_id(&created);
    let uid = uid_of(&created);

    let before = event_count(&m);
    for args in [
        &["show", "--by-uid", &key][..],
        &["show", "--by-uid", &uid, "not-a-uuid"],
        &["show", "--by-uid", "01900000000070008000000000000099"],
        &["show", "--by-uid", ""],
        &["log", "--by-uid", "not-a-uuid"],
        &["log", "--by-uid", ""],
        &["list", "--by-uid", "--id", "not-a-uuid"],
        &["list", "--by-uid", "--id", ""],
        &["list", "--by-uid", "--id", &format!("{uid},bad")],
        &["list", "--by-uid", "--parent", &key],
        &["ready", "--by-uid", &key],
        &["ready", "--by-uid", "--epic", "bad"],
        &["ready", "--by-uid", "--parent", "bad"],
        &["claim", "--next", "--by-uid", "bad"],
        &["claim", "--by-uid", &uid, "bad"],
        &["release", "--by-uid", &uid, "bad"],
        &["takeover", "--by-uid", &uid, "bad", "-r", "why"],
        &["close", "--by-uid", &uid, "bad"],
        &["reopen", "--by-uid", &uid, "bad"],
        &["delete", "--by-uid", &uid, "bad"],
        &["update", "--by-uid", &uid, "bad", "--title", "never"],
        &[
            "update", "--by-uid", &uid, "--parent", "bad", "--title", "never",
        ],
        &["create", "Child", "--by-uid", "--parent", "bad"],
        &[
            "create",
            "Child",
            "--by-uid",
            "--parent",
            &uid,
            "--deps",
            "blocks:bad",
        ],
        &["create", "Child", "--by-uid", "--deps", "blocks:"],
        &["create", "Child", "--by-uid", "--deps", ""],
        &["dep", "--by-uid", "add", &uid, "bad"],
        &["dep", "--by-uid", "remove", &uid, "bad"],
        &["dep", "--by-uid", "list", "bad"],
        &["dep", "--by-uid", "tree", "bad"],
        &["comments", "--by-uid", "bad"],
        &["comments", "--by-uid", "add", "bad", "text"],
    ] {
        assert_code(&m, args, "VALIDATION");
    }
    assert_eq!(event_count(&m), before, "a malformed UID wrote an event");
}

#[test]
fn unknown_uids_non_create_event_ids_and_dangling_keys_return_issue_not_found() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "not-found");
    let created = m.bead(["create", "Target"]).unwrap();
    let key = json_id(&created);
    let uid = uid_of(&created);

    let comment = m.bead(["comments", "add", &key, "a note"]).unwrap();
    let comment_event_id = comment["id"].as_str().expect("comment event id").to_owned();
    let missing_uid = "01900000-0000-7000-8000-000000000099";

    let before = event_count(&m);
    for absent in [missing_uid, comment_event_id.as_str()] {
        for args in [
            &["show", "--by-uid", absent][..],
            &["log", "--by-uid", absent],
            &["list", "--by-uid", "--id", absent],
            &["list", "--by-uid", "--parent", absent],
            &["ready", "--by-uid", absent],
            &["ready", "--by-uid", "--epic", absent],
            &["ready", "--by-uid", "--parent", absent],
            &["claim", "--next", "--by-uid", absent],
            &["claim", "--by-uid", absent],
            &["close", "--by-uid", absent],
            &["comments", "--by-uid", absent],
            &["comments", "--by-uid", "add", absent, "text"],
            &["dep", "--by-uid", "list", absent],
            &["dep", "--by-uid", "add", &uid, absent],
            &["create", "Child", "--by-uid", "--parent", absent],
            &[
                "create",
                "Child",
                "--by-uid",
                "--deps",
                &format!("blocks:{absent}"),
            ],
            &["update", "--by-uid", &uid, "--parent", absent],
        ] {
            assert_code(&m, args, "ISSUE_NOT_FOUND");
        }
    }
    assert_eq!(event_count(&m), before, "an unknown UID wrote an event");

    let dangling_uuid = "01900000-0000-7000-8000-0000000000aa";
    let import = sandbox.root().join("dangling.jsonl");
    let dep = json!({"issue_id": "ex-wait", "depends_on_id": dangling_uuid, "type": "blocks"});
    let rec = record("ex-wait", "Waiting", json!({"dependencies": [dep]}));
    std::fs::write(&import, json_lines(&[rec])).expect("dangling import");
    m.bead(["import", import.to_str().expect("UTF-8 path")]);
    let wait_uid = uid_of(&m.show("ex-wait"));

    assert_code(
        &m,
        &["dep", "--by-uid", "remove", &wait_uid, dangling_uuid],
        "ISSUE_NOT_FOUND",
    );
    m.bead(["dep", "remove", "ex-wait", dangling_uuid]);
    assert!(
        m.show("ex-wait")
            .get("unresolved_dependencies")
            .is_none_or(|d| d.as_array().unwrap().is_empty())
    );
}

#[test]
fn tombstoned_issues_keep_their_uid_and_follow_deletion_rules() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "tombstone");
    let created = m.bead(["create", "Going away"]).unwrap();
    let uid = uid_of(&created);

    m.bead(["delete", "--by-uid", &uid, "-r", "obsolete"]);

    let shown = m.bead(["show", "--by-uid", &uid]).unwrap();
    assert_eq!(shown[0]["status"].as_str(), Some("tombstone"));
    assert_eq!(shown[0]["uid"].as_str(), Some(uid.as_str()));

    let open_only = m.bead(["list", "--by-uid", "--id", &uid]).unwrap();
    assert_eq!(open_only["total"].as_i64(), Some(0));

    let with_all = m.bead(["list", "--by-uid", "--all", "--id", &uid]).unwrap();
    assert_eq!(with_all["total"].as_i64(), Some(1));
    assert_eq!(with_all["issues"][0]["uid"].as_str(), Some(uid.as_str()));

    assert_code(&m, &["claim", "--by-uid", &uid], "VALIDATION");

    let again = m.bead(["delete", "--by-uid", &uid]).unwrap();
    assert_eq!(again[0]["unchanged"].as_str(), Some("already deleted"));

    let logged = m.bead(["log", "--by-uid", &uid]).unwrap();
    assert!(logged.as_array().unwrap().len() >= 2);

    let reopened = m.bead(["reopen", "--by-uid", &uid]).unwrap();
    assert_eq!(reopened[0]["status"].as_str(), Some("open"));
}

#[test]
fn list_by_uid_id_filter_deduplicates_and_preserves_canonical_order() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "list-uid-order");
    let first = m.bead(["create", "First", "-p", "2"]).unwrap();
    let second = m.bead(["create", "Second", "-p", "1"]).unwrap();
    let third = m.bead(["create", "Third", "-p", "3"]).unwrap();
    let u1 = uid_of(&first);
    let u2 = uid_of(&second);
    let u3 = uid_of(&third);

    let ordered = m
        .bead(["list", "--by-uid", "--id", &format!("{u1},{u2},{u3}")])
        .unwrap();
    let ids: Vec<&str> = ordered["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["uid"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [u2.as_str(), u1.as_str(), u3.as_str()]);

    let with_dups = m
        .bead([
            "list",
            "--by-uid",
            "--id",
            &format!("{u3},{u1},{u3},{u2},{u1}"),
        ])
        .unwrap();
    assert_eq!(with_dups, ordered);

    let cycles = m.bead(["dep", "cycles", "--b"]).unwrap();
    assert!(cycles["cycles"].as_array().unwrap().is_empty());
}
