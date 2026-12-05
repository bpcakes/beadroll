use std::time::Duration;

use beadroll_test_support::{
    Gate, Json, Machine, ProcessGroup, beside, code, json, json_line, parse_json,
};

fn key(answer: Option<Json>) -> String {
    answer.unwrap()["id"].as_str().unwrap().to_owned()
}

fn issues(snapshot: &Json) -> Vec<Json> {
    snapshot["issues"].as_array().unwrap().to_vec()
}

fn without_key(issue: &Json, key: &str) -> Json {
    let mut issue = issue.clone();
    if let Json::Object(members) = &mut issue {
        members.shift_remove(key);
    }
    issue
}

#[test]
fn snapshot_says_what_info_says_and_details_every_issue_as_show_does() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = key(a.bead(["create", "First", "--description", "a body"]));
    let second = key(a.bead(["create", "Second", "--parent", &first]));
    a.bead(["comments", "add", &first, "a note"]);
    let done = key(a.bead(["create", "Done"]));
    a.bead(["close", &done, "--reason", "finished"]);
    let gone = key(a.bead(["create", "Gone"]));
    a.bead(["delete", &gone, "--reason", "not needed"]);

    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    for member in [
        "workspace",
        "path",
        "name",
        "prefix",
        "remote",
        "ref",
        "machine",
        "last_sync",
        "events",
        "frontier",
        "pending_ownership",
        "waiting_events",
        "integrity",
    ] {
        assert_eq!(snapshot[member], info[member], "{member}");
    }
    let issues = issues(&snapshot);
    let keys: Vec<String> = (issues.iter())
        .map(|issue| issue["id"].as_str().unwrap().to_owned())
        .collect();
    let mut ordered = keys.clone();
    ordered.sort_unstable();
    assert_eq!(keys, ordered);
    assert_eq!(ordered, {
        let mut made = vec![first, second, done.clone(), gone.clone()];
        made.sort_unstable();
        made
    });
    let mut uids: Vec<&str> = (issues.iter())
        .map(|issue| issue["uid"].as_str().unwrap())
        .collect();
    uids.sort_unstable();
    uids.dedup();
    assert_eq!(uids.len(), issues.len());
    for issue in &issues {
        let members: Vec<&String> = issue.as_object().unwrap().keys().collect();
        assert_eq!(members[..2], ["id", "uid"]);
        if issue["id"] == Json::from(gone.as_str()) {
            assert_eq!(issue["status"], json!("tombstone"));
            continue;
        }
        let shown = a.show(issue["id"].as_str().unwrap());
        if issue["id"] == Json::from(done.as_str()) {
            assert!(shown.get("merged").is_some(), "{shown:?}");
            assert!(issue.get("merged").is_none(), "{issue:?}");
            assert_eq!(without_key(issue, "uid"), without_key(&shown, "merged"));
        } else {
            assert_eq!(without_key(issue, "uid"), shown);
        }
    }
}

#[test]
fn an_issue_keeps_its_uid_when_a_sync_renames_its_key() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let record = json!({"id": "ex-a", "title": "A", "status": "open", "priority": 2,
                        "issue_type": "task", "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z", "created_by": "seed"});
    let export = sandbox.root().join("ext.jsonl");
    std::fs::write(&export, json_line(&record) + "\n").unwrap();
    let export = export.to_str().unwrap();
    a.bead(["import", export]);
    b.bead(["import", export, "--offline"]);
    let uid_of = |machine: &Machine| {
        let issues = issues(&machine.bead(["snapshot"]).unwrap());
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0]["id"], json!("ex-a"));
        issues[0]["uid"].as_str().unwrap().to_owned()
    };
    let (ours, theirs) = (uid_of(&a), uid_of(&b));
    assert_ne!(ours, theirs);
    for machine in [&b, &a] {
        machine.bead(["sync"]);
    }

    let renames = a.bead(["info"]).unwrap()["renamed_keys"].clone();
    let renames = renames.as_array().unwrap();
    assert_eq!(renames.len(), 1, "{renames:?}");
    let renamed = renames[0]["uid"].as_str().unwrap().to_owned();
    let kept = if renamed == ours {
        &theirs
    } else {
        assert_eq!(renamed, theirs);
        &ours
    };
    for machine in [&a, &b] {
        let after = issues(&machine.bead(["snapshot"]).unwrap());
        let key_of = |uid: &str| {
            (after.iter())
                .find(|issue| issue["uid"] == Json::from(uid))
                .map(|issue| issue["id"].clone())
        };
        assert_eq!(key_of(&renamed), Some(renames[0]["to"].clone()));
        assert_eq!(key_of(kept), Some(json!("ex-a")));
    }
}

#[test]
fn snapshot_before_any_tracker_is_not_initialized() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    assert_eq!(code(&a.run(["snapshot", "--json"])), "NOT_INITIALIZED");
}

#[test]
fn snapshot_reads_the_journal_when_its_text_file_is_gone() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = key(a.bead(["create", "First", "--description", "a body"]));
    a.bead(["comments", "add", &first, "a note"]);
    let before = a.bead(["snapshot"]).unwrap();
    let texts = a.store().join("projection-texts");
    assert!(texts.exists(), "{}", texts.display());
    std::fs::remove_file(&texts).unwrap();
    let after = a.bead(["snapshot"]).unwrap();
    assert_eq!(after, before);
    assert_eq!(issues(&after)[0]["description"], json!("a body"));
    assert!(texts.exists(), "snapshot rebuilt {}", texts.display());
}

#[test]
fn snapshot_lists_the_attempts_awaiting_the_remote_as_info_does() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let first = key(a.bead(["create", "First"]));
    assert_eq!(
        a.bead(["snapshot"]).unwrap()["pending_ownership"],
        json!([])
    );
    let stopped = (a.cmd(["claim", &first]))
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(stopped.returncode(), 99, "{}", stopped.stderr);
    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(snapshot["pending_ownership"], info["pending_ownership"]);
    assert_eq!(
        (snapshot["pending_ownership"].as_array()).map(<[Json]>::len),
        Some(1)
    );
}

#[test]
fn snapshot_derives_pending_ownership_and_issue_unconfirmed_from_one_read() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let first = key(a.bead(["create", "First"]));
    let gate = Gate::new(&sandbox, "snapshot-pending");
    let failpoints = gate.at("pending.after-list");
    let mut second = String::new();
    let (run, met) = beside(
        || {
            a.cmd(["snapshot", "--json"])
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                let stopped = (a.cmd(["claim", &first]))
                    .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
                    .run();
                assert_eq!(stopped.returncode(), 99, "{}", stopped.stderr);
                second = key(a.bead(["create", "Second", "--offline"]));
            })
        },
    );
    assert!(met.is_some(), "snapshot never reached pending.after-list");
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let snapshot = parse_json(&run.stdout).unwrap();
    let shown = issues(&snapshot);
    let has_second = shown
        .iter()
        .any(|issue| issue["id"] == Json::from(second.as_str()));
    assert!(
        has_second,
        "expected retried snapshot to include {second}: {shown:?}"
    );
    let pending = snapshot["pending_ownership"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "{snapshot:?}");
    let first_issue = shown
        .iter()
        .find(|issue| issue["id"] == Json::from(first.as_str()))
        .unwrap();
    let unconfirmed = first_issue["unconfirmed"].as_array().unwrap();
    assert_eq!(unconfirmed.len(), 1, "{first_issue:?}");
}

#[test]
fn snapshot_matches_info_pending_ownership_after_a_crash_after_confirm() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let first = key(a.bead(["create", "First"]));
    let stopped = a
        .cmd(["claim", &first, "--json"])
        .env("BEAD_FAILPOINTS", "ownership.after-confirm=exit(97)")
        .run();
    assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);

    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(snapshot["pending_ownership"], info["pending_ownership"]);
    assert_eq!(
        snapshot["pending_ownership"].as_array().map(<[Json]>::len),
        Some(1)
    );
    let shown = a.show(&first);
    assert_eq!(issues(&snapshot)[0]["unconfirmed"], shown["unconfirmed"]);
}

#[test]
fn snapshot_never_loses_a_claim_confirmed_during_its_read() {
    for point in ["projection.read", "pending.after-list"] {
        let sandbox = crate::sandbox();
        let a = crate::rust_only(&sandbox, "a");
        a.bead(["init", "--prefix", "ex"]);
        a.bead(["sync"]);
        let first = key(a.bead(["create", "First"]));
        let stopped = (a.cmd(["claim", &first]))
            .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
            .run();
        assert_eq!(stopped.returncode(), 99, "{}", stopped.stderr);

        let gate = Gate::new(&sandbox, "confirm-during-snapshot");
        let failpoints = gate.at(point);
        let (run, met) = beside(
            || {
                a.cmd(["snapshot", "--json"])
                    .env("BEAD_FAILPOINTS", &failpoints)
                    .run()
            },
            |finished| {
                gate.meet(finished, || {
                    a.bead(["sync"]);
                })
            },
        );
        assert!(met.is_some(), "snapshot never reached {point}");
        assert_eq!(run.returncode(), 0, "{point}: {}", run.stderr);
        let snapshot = parse_json(&run.stdout).unwrap();
        assert_eq!(snapshot["pending_ownership"], json!([]), "{point}");
        let shown = issues(&snapshot);
        assert_eq!(shown.len(), 1, "{point}");
        assert!(shown[0].get("claim").is_some(), "{point}: {:?}", shown[0]);
        assert!(
            shown[0].get("unconfirmed").is_none(),
            "{point}: {:?}",
            shown[0]
        );
    }
}

#[test]
fn snapshot_retries_when_a_pending_claim_is_rejected_during_its_read() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    let first = key(a.bead(["create", "First"]));
    b.bead(["sync"]);

    let (publish, read) = (Gate::new(&sandbox, "publish"), Gate::new(&sandbox, "read"));
    let mut claimer = a
        .cmd(["claim", &first, "--json"])
        .env("BEAD_FAILPOINTS", publish.at("publish.before"))
        .spawn(ProcessGroup::Own);
    claimer.wait_for(&publish.ready(), Duration::from_secs(10));

    let mut reader = a
        .cmd(["snapshot", "--json"])
        .env("BEAD_FAILPOINTS", read.at("projection.read"))
        .spawn(ProcessGroup::Own);
    reader.wait_for(&read.ready(), Duration::from_secs(10));

    let winner = b.bead(["claim", &first]).unwrap();
    let winner_claim = winner[0]["claim"].clone();

    publish.open();
    let claimed = claimer.communicate(Duration::from_secs(15));
    assert_eq!(code(&claimed), "ALREADY_CLAIMED", "{}", claimed.stderr);

    read.open();
    let read_out = reader.communicate(Duration::from_secs(10));
    assert_eq!(read_out.returncode(), 0, "{}", read_out.stderr);
    let snapshot = parse_json(&read_out.stdout).unwrap();
    assert_eq!(snapshot["pending_ownership"], json!([]));
    let shown = issues(&snapshot);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0]["claim"], winner_claim);
    assert!(shown[0].get("unconfirmed").is_none(), "{:?}", shown[0]);
}

#[test]
fn snapshot_retries_when_journal_segments_change_during_its_read() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "Initial A"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    b.bead(["create", "Initial B"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let (first_machine, second_machine) = if a.id() < b.id() { (&a, &b) } else { (&b, &a) };
    let projection = a.store().join("projection");
    if projection.exists() {
        std::fs::remove_file(&projection).unwrap();
    }

    let gate = Gate::new(&sandbox, "between-segments");
    let failpoints = format!("journal.before-read@nth(2)={}", gate.action());
    let (run, met) = beside(
        || {
            a.cmd(["snapshot", "--json"])
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                first_machine.bead(["create", "Update first"]);
                first_machine.bead(["sync"]);
                second_machine.bead(["create", "Update second"]);
                second_machine.bead(["sync"]);
                a.bead(["sync"]);
            })
        },
    );
    assert!(
        met.is_some(),
        "snapshot never reached second segment read: {}",
        run.stderr
    );
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let snapshot = parse_json(&run.stdout).unwrap();
    let titles: Vec<String> = issues(&snapshot)
        .iter()
        .map(|issue| issue["title"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        titles.iter().any(|t| t == "Update first") && titles.iter().any(|t| t == "Update second"),
        "expected both updates in consistent snapshot, got {titles:?}"
    );
}

#[test]
fn snapshot_propagates_lock_error_after_retries_are_exhausted() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "First"]);

    let lock = a.store().join("lock");
    if lock.exists() {
        std::fs::remove_file(&lock).unwrap();
    }
    std::fs::create_dir(&lock).unwrap();
    let pending = a.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();

    let points = [
        "pending.after-list",
        "projection.read",
        "journal.after-enumerate",
        "projection.read-index",
    ];
    let gates: Vec<Gate> = (0..points.len())
        .map(|n| Gate::new(&sandbox, &format!("retry-{n}")))
        .collect();
    let failpoints = points
        .iter()
        .zip(&gates)
        .enumerate()
        .map(|(i, (point, gate))| gate.at(&format!("{point}@nth({})", i + 1)))
        .collect::<Vec<_>>()
        .join(";");

    let (out, stopped) = beside(
        || {
            a.cmd(["snapshot", "--json"])
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gates
                .iter()
                .enumerate()
                .filter_map(|(i, gate)| {
                    gate.meet(finished, || {
                        std::fs::write(pending.join(format!("churn-{i}.json")), b"").unwrap();
                    })
                })
                .count()
        },
    );
    assert_eq!(stopped, points.len(), "{}", out.stderr);
    assert_eq!(out.returncode(), 1, "{}", out.stderr);
    assert_eq!(code(&out), "IO", "{}", out.stderr);
    assert!(out.stderr.contains("lock"), "{}", out.stderr);
}

#[test]
fn snapshot_retries_when_sync_updates_meta_and_issues_during_its_read() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "Initial"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    let second = sandbox.bare("second.git");
    let second_text = second.to_str().unwrap().to_owned();
    b.bead(["create", "Pulled from B"]);
    b.bead(["sync", "--remote", &second_text]);

    // Warm the projection cache so projection.read-index fires.
    let before = a.bead(["snapshot"]).unwrap();
    assert_ne!(before["remote"].as_str(), Some(second_text.as_str()));

    let gate = Gate::new(&sandbox, "sync-during-snapshot");
    let failpoints = gate.at("projection.read-index");
    let (run, met) = beside(
        || {
            a.cmd(["snapshot", "--json"])
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                a.bead(["sync", "--remote", &second_text]);
            })
        },
    );
    assert!(
        met.is_some(),
        "snapshot never reached projection.read-index"
    );
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let snapshot = parse_json(&run.stdout).unwrap();
    let expected_remote = a.bead(["info"]).unwrap()["remote"].clone();
    assert_eq!(snapshot["remote"], expected_remote);
    let titles: Vec<String> = issues(&snapshot)
        .iter()
        .map(|issue| issue["title"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        titles.iter().any(|t| t == "Pulled from B"),
        "snapshot reported new remote without the pulled issue: {titles:?}"
    );
}

#[test]
fn snapshot_reports_unreadable_pending_file_as_io_error() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "First"]);

    let bad = a.store().join("pending").join("unreadable.json");
    std::fs::create_dir_all(&bad).unwrap();

    let failed = a.run(["snapshot", "--json"]);
    assert_eq!(failed.returncode(), 1, "{}", failed.stderr);
    assert_eq!(code(&failed), "IO", "{}", failed.stderr);
    assert!(
        failed.stderr.contains("unreadable.json"),
        "{}",
        failed.stderr
    );

    let info = a.run(["info", "--json"]);
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
}

#[test]
fn snapshot_reports_unreadable_pending_directory_as_io_error() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "First"]);

    let pending = a.store().join("pending");
    if pending.is_dir() {
        std::fs::remove_dir_all(&pending).unwrap();
    }
    std::fs::write(&pending, b"not a directory").unwrap();

    let failed = a.run(["snapshot", "--json"]);
    assert_eq!(failed.returncode(), 1, "{}", failed.stderr);
    assert_eq!(code(&failed), "IO", "{}", failed.stderr);
    assert!(failed.stderr.contains("pending"), "{}", failed.stderr);

    let info = a.run(["info", "--json"]);
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
}

#[test]
fn snapshot_counts_unpublished_events_from_the_same_state_as_issues() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex", "--offline"]);

    // Warm the projection cache so projection.read-index fires.
    let before = a.bead(["snapshot"]).unwrap();
    assert_eq!(before["events"], json!(1));
    assert_eq!(before["unpublished"], json!(1));
    assert!(issues(&before).is_empty());

    let gate = Gate::new(&sandbox, "offline-create-during-snapshot");
    let failpoints = gate.at("projection.read-index");
    let (run, met) = beside(
        || {
            a.cmd(["snapshot", "--json"])
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                a.bead(["create", "Made offline", "--offline"]);
            })
        },
    );
    assert!(
        met.is_some(),
        "snapshot never reached projection.read-index"
    );
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let snapshot = parse_json(&run.stdout).unwrap();
    assert_eq!(snapshot["events"], json!(2), "{snapshot:?}");
    assert_eq!(snapshot["unpublished"], json!(2), "{snapshot:?}");
    assert_eq!(issues(&snapshot).len(), 1, "{snapshot:?}");
}

#[test]
fn snapshot_reports_quarantined_events_under_integrity_as_info_does() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = key(a.bead(["create", "First"]));
    let before = a.bead(["snapshot"]).unwrap();
    let replica = before["machine"].as_str().unwrap().to_owned();
    let head = before["frontier"][0].as_str().unwrap().to_owned();
    let uid = issues(&before)[0]["uid"].as_str().unwrap().to_owned();
    let segment = a.store().join("events").join(&replica).join("000001.jsonl");
    let unknown = json!({
        "v": 1,
        "id": "019fffff-ffff-7fff-8000-000000000001",
        "replica": replica,
        "deps": [head],
        "actor": {"name": "future"},
        "op": "future_op",
        "issue": uid,
        "data": {}
    });
    let mut contents = std::fs::read_to_string(&segment).unwrap();
    contents.push_str(&json_line(&unknown));
    contents.push('\n');
    std::fs::write(&segment, contents).unwrap();

    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(snapshot["integrity"], info["integrity"]);
    assert_eq!(
        snapshot["integrity"].as_array().map(<[Json]>::len),
        Some(1),
        "{snapshot:?}"
    );
    assert_eq!(snapshot["waiting_events"], json!(0));
    assert_eq!(issues(&snapshot)[0]["id"], Json::from(first.as_str()));
}

#[test]
fn human_snapshot_reports_summary_without_reading_text_cache() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "First", "--description", "a body"]);
    a.bead(["snapshot"]).unwrap();

    let texts = a.store().join("projection-texts");
    assert!(texts.exists(), "{}", texts.display());
    std::fs::remove_file(&texts).unwrap();

    let human = a.run(["snapshot"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert!(human.stdout.contains("issues: 1"), "{}", human.stdout);
    assert!(
        !texts.exists(),
        "human snapshot should not need or rebuild {}",
        texts.display()
    );
}
