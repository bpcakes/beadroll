use std::path::PathBuf;

use beadroll_test_support::{Json, Machine, Sandbox, parse_json, sync_in_order};

use crate::commands::fixtures::published_issue;
use crate::fixtures::{confirmed_attempts, crash_after_confirm, pending_receipts};

fn claimed_issue(sandbox: &Sandbox) -> (Machine, Machine, String) {
    let (a, key) = published_issue(sandbox);
    a.bead(["claim", &key]);
    let b = Machine::new(sandbox, "root2-b").synced();
    (a, b, key)
}

#[track_caller]
fn assert_no_claims(machine: &Machine) {
    let listed = machine.expect_json(["claims"]);
    assert_eq!(listed["claims"], Json::Array(Vec::new()));
}

#[test]
fn forced_close_through_update_publishes_like_forced_close() {
    let sandbox = crate::sandbox();
    let (a, b, key) = claimed_issue(&sandbox);
    let close = ["update", &key, "--status", "closed", "--force"];
    let updated = b.expect_json(close);
    let result = &updated[0];
    assert_eq!(result["status"].as_str(), Some("closed"));
    assert!(result.get("claim").is_none(), "{result:?}");
    a.sync();
    assert_eq!(
        a.show(&key)["status"].as_str(),
        Some("closed"),
        "forced update close was never published"
    );
}

#[test]
fn claim_update_cycle_validation_is_atomic_for_all_targets() {
    let sandbox = crate::sandbox();
    let (a, key) = published_issue(&sandbox);
    let child = a.create_with("child", &["--parent", &key]);
    let before = a.export();
    let proc = a.run_json([
        "update",
        &key,
        &child,
        "--claim",
        "--parent",
        &child,
        "--title",
        "must not persist",
    ]);
    proc.assert_exit(1).assert_error_code("CYCLE");
    assert_eq!(a.export(), before);
    assert_no_claims(&a);
    let c = Machine::new(&sandbox, "root2-c").synced();
    assert_no_claims(&c);
}

#[test]
fn failed_claim_does_not_publish_bundled_field_edit() {
    let sandbox = crate::sandbox();
    let (a, b, key) = claimed_issue(&sandbox);
    let proc = b.run_json(["update", &key, "--claim", "--title", "must not persist"]);
    proc.assert_error_code("ALREADY_CLAIMED");
    sync_in_order(&[&b, &a]);
    for machine in [&a, &b] {
        assert_eq!(machine.show(&key)["title"].as_str(), Some("root re-audit"));
    }
}

#[test]
fn a_copied_close_event_does_not_supersede_the_claim_that_published_it() {
    let (_sandbox, a) = crate::this_build_tracker("copied-close");
    let key = a.create("claim and close");
    let close = ["update", &key, "--claim", "--status", "closed"];
    crash_after_confirm(a.cmd(close));
    let receipts = pending_receipts(&a);
    assert_eq!(receipts.len(), 1);
    let [attempt]: [PathBuf; 1] = confirmed_attempts(&a).try_into().unwrap();
    let contents = std::fs::read_to_string(&attempt).unwrap();
    let second = contents.lines().nth(1).unwrap();
    let event = parse_json(second).unwrap();
    let id = event["id"].as_str().unwrap();
    let copy = attempt.with_file_name(format!("{id}.json"));
    std::fs::write(&copy, format!("{second}\n")).unwrap();

    a.run_json(close).assert_error_code("UNRESOLVED");
    assert_eq!(pending_receipts(&a), receipts);
    std::fs::remove_file(copy).unwrap();
    a.run_json(close).assert_ok();
    assert!(pending_receipts(&a).is_empty());
}

#[test]
fn claiming_close_through_update_does_not_publish_a_second_time() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let b = crate::this_build(&sandbox, "b").synced();
    let unclaimed = a.create("unclaimed close");
    let held = a.create("already held close");
    a.bead(["claim", &held]);

    for (key, failpoint) in [
        (&unclaimed, "fetch.result@nth(2)=error(REMOTE_UNREACHABLE)"),
        (&held, "fetch.result@nth(2)=exit(97)"),
    ] {
        let updated = a
            .cmd(["update", key, "--claim", "--status", "closed"])
            .failpoints(failpoint)
            .expect_json();
        let result = &updated[0];
        assert_eq!(result["status"].as_str(), Some("closed"), "{result:?}");
        assert!(result.get("claim").is_none(), "{result:?}");
        assert!(
            result.get("unpublished").is_none(),
            "already-published update --claim --status closed reported unpublished: {result:?}"
        );
        assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new());
        assert!(a.info().get("unpublished").is_none());
        b.sync();
        assert_eq!(b.show(key)["status"].as_str(), Some("closed"));
    }
}
