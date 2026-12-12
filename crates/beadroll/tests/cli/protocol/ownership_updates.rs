use beadroll_test_support::{Json, Machine, Sandbox, code};

use crate::commands::fixtures::published_issue;

fn claimed_issue(sandbox: &Sandbox) -> (Machine, Machine, String) {
    let (a, key) = published_issue(sandbox);
    a.bead(["claim", &key]);
    let b = Machine::new(sandbox, "root2-b").synced();
    (a, b, key)
}

#[track_caller]
fn assert_no_claims(machine: &Machine) {
    let listed = machine.bead(["claims"]).expect("the claims");
    assert_eq!(listed["claims"], Json::Array(Vec::new()));
}

#[test]
fn forced_close_through_update_publishes_like_forced_close() {
    let sandbox = crate::sandbox();
    let (a, b, key) = claimed_issue(&sandbox);
    let close = ["update", &key, "--status", "closed", "--force"];
    let updated = b.bead(close).expect("the updated issue");
    let result = &updated[0];
    assert_eq!(result["status"].as_str(), Some("closed"));
    assert!(result.get("claim").is_none(), "{result:?}");
    a.bead(["sync"]);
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
    let proc = a.run([
        "update",
        &key,
        &child,
        "--claim",
        "--parent",
        &child,
        "--title",
        "must not persist",
        "--json",
    ]);
    assert_eq!(proc.returncode(), 1, "{}", proc.stderr);
    assert_eq!(code(&proc), "CYCLE");
    assert_eq!(a.export(), before);
    assert_no_claims(&a);
    let c = Machine::new(&sandbox, "root2-c").synced();
    assert_no_claims(&c);
}

#[test]
fn failed_claim_does_not_publish_bundled_field_edit() {
    let sandbox = crate::sandbox();
    let (a, b, key) = claimed_issue(&sandbox);
    let proc = b.run([
        "update",
        &key,
        "--claim",
        "--title",
        "must not persist",
        "--json",
    ]);
    assert_eq!(code(&proc), "ALREADY_CLAIMED");
    b.bead(["sync"]);
    a.bead(["sync"]);
    for machine in [&a, &b] {
        assert_eq!(machine.show(&key)["title"].as_str(), Some("root re-audit"));
    }
}
