use beadroll_test_support::{
    Gate, Json, Machine, Sandbox, beside, code, json, parse_json, printed_id,
};

use super::{issues, snapshot_with_pending};
use crate::fixtures::{crash_after_push, pause_at, reject_claim, resume_json};

fn first_issue(sandbox: &Sandbox) -> (Machine, String) {
    let a = crate::rust_only(sandbox, "a").initialized("ex").synced();
    let key = a.create("First");
    (a, key)
}

fn titles(snapshot: &Json) -> Vec<&str> {
    issues(snapshot)
        .iter()
        .map(|issue| issue["title"].as_str().unwrap())
        .collect()
}

fn snapshot_during(sandbox: &Sandbox, machine: &Machine, point: &str, step: impl FnOnce()) -> Json {
    let gate = Gate::new(sandbox, "snapshot");
    let (run, met) = beside(
        || {
            machine
                .cmd(["snapshot", "--json"])
                .failpoints(&gate.at(point))
                .run()
        },
        |finished| gate.meet(finished, step),
    );
    assert!(
        met.is_some(),
        "snapshot never reached {point}: {}",
        run.stderr
    );
    run.assert_ok();
    parse_json(&run.stdout).unwrap()
}

#[test]
fn snapshot_derives_pending_ownership_and_issue_unconfirmed_from_one_read() {
    let sandbox = crate::sandbox();
    let (a, first) = first_issue(&sandbox);
    let mut second = String::new();
    let snapshot = snapshot_during(&sandbox, &a, "pending.after-list", || {
        crash_after_push(&a, &["claim", &first]);
        second = printed_id(a.bead(["create", "Second", "--offline"]));
    });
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
    let (a, first) = first_issue(&sandbox);
    let stopped = a
        .cmd(["claim", &first, "--json"])
        .env("BEAD_FAILPOINTS", "ownership.after-confirm=exit(97)")
        .run();
    assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);

    let snapshot = snapshot_with_pending(&a);
    let shown = a.show(&first);
    assert_eq!(issues(&snapshot)[0]["unconfirmed"], shown["unconfirmed"]);
}

#[test]
fn snapshot_never_loses_a_claim_confirmed_during_its_read() {
    for point in ["projection.read", "pending.after-list"] {
        let sandbox = crate::sandbox();
        let (a, first) = first_issue(&sandbox);
        crash_after_push(&a, &["claim", &first]);
        let snapshot = snapshot_during(&sandbox, &a, point, || {
            a.bead(["sync"]);
        });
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
    let a = crate::rust_only(&sandbox, "a").initialized("ex").synced();
    let b = crate::rust_only(&sandbox, "b").synced();
    let first = a.create("First");
    b.bead(["sync"]);

    let (publish, read) = (Gate::new(&sandbox, "publish"), Gate::new(&sandbox, "read"));
    let claimer = pause_at(
        a.cmd(["claim", &first, "--json"]),
        &publish,
        "publish.before",
    );
    let reader = pause_at(a.cmd(["snapshot", "--json"]), &read, "projection.read");
    let winner_claim = reject_claim(claimer, &publish, &b, &first);
    let snapshot = resume_json(reader, &read);
    assert_eq!(snapshot["pending_ownership"], json!([]));
    let shown = issues(&snapshot);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0]["claim"], winner_claim);
    assert!(shown[0].get("unconfirmed").is_none(), "{:?}", shown[0]);
}

#[test]
fn snapshot_retries_when_journal_segments_change_during_its_read() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    a.bead(["create", "Initial A"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b").synced();
    b.bead(["create", "Initial B"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let (first_machine, second_machine) = if a.id() < b.id() { (&a, &b) } else { (&b, &a) };
    let projection = a.store().join("projection");
    if projection.exists() {
        std::fs::remove_file(&projection).unwrap();
    }

    let snapshot = snapshot_during(&sandbox, &a, "journal.before-read@nth(2)", || {
        first_machine.bead(["create", "Update first"]);
        first_machine.bead(["sync"]);
        second_machine.bead(["create", "Update second"]);
        second_machine.bead(["sync"]);
        a.bead(["sync"]);
    });
    let titles = titles(&snapshot);
    assert!(
        titles.contains(&"Update first") && titles.contains(&"Update second"),
        "expected both updates in consistent snapshot, got {titles:?}"
    );
}

#[test]
fn snapshot_propagates_lock_error_after_retries_are_exhausted() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    a.bead(["create", "First"]);

    let lock = a.store().join("lock");
    if lock.exists() {
        std::fs::remove_file(&lock).unwrap();
    }
    std::fs::create_dir(&lock).unwrap();
    let meta = a.store().join("meta.json");
    let meta_bytes = std::fs::read(&meta).unwrap();

    let points = [
        "projection.read",
        "journal.after-enumerate",
        "projection.read-index",
        "pending.after-list",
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
                        let tmp = a.store().join(format!("meta.tmp-{i}"));
                        std::fs::write(&tmp, &meta_bytes).unwrap();
                        std::fs::rename(&tmp, &meta).unwrap();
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
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    a.bead(["create", "Initial"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b").synced();
    let second = sandbox.bare("second.git");
    let second_text = second.to_str().unwrap().to_owned();
    b.bead(["create", "Pulled from B"]);
    b.bead(["sync", "--remote", &second_text]);

    // Warm the projection cache so projection.read-index fires.
    let before = a.bead(["snapshot"]).unwrap();
    assert_ne!(before["remote"].as_str(), Some(second_text.as_str()));

    let snapshot = snapshot_during(&sandbox, &a, "projection.read-index", || {
        a.bead(["sync", "--remote", &second_text]);
    });
    let expected_remote = a.bead(["info"]).unwrap()["remote"].clone();
    assert_eq!(snapshot["remote"], expected_remote);
    let titles = titles(&snapshot);
    assert!(
        titles.contains(&"Pulled from B"),
        "snapshot reported new remote without the pulled issue: {titles:?}"
    );
}

#[test]
fn snapshot_reports_unreadable_pending_file_as_io_error() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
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
    let a = Machine::new(&sandbox, "a").initialized("ex");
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

    let snapshot = snapshot_during(&sandbox, &a, "projection.read-index", || {
        a.bead(["create", "Made offline", "--offline"]);
    });
    assert_eq!(snapshot["events"], json!(2), "{snapshot:?}");
    assert_eq!(snapshot["unpublished"], json!(2), "{snapshot:?}");
    assert_eq!(issues(&snapshot).len(), 1, "{snapshot:?}");
}
