use beadroll_test_support::{Json, Machine, PublishedPair, code, executable, json_member};

use crate::fixtures::{pending_attempts, pending_ids};

#[test]
fn rejected_fences_leave_attempt_pending_and_excluded() {
    let s = PublishedPair::for_claim_update(crate::sandbox(), Machine::new);
    crate::fixtures::crash_before_push(s.a.cmd(["claim", &s.key]));
    let before = pending_ids(&s.a);
    assert_eq!(before.len(), 1);
    let hook = s.sandbox.origin().join("hooks").join("pre-receive");
    executable(&hook, "#!/bin/sh\nexit 1\n");
    let refused = s.a.run(["sync", "--json"]);
    assert_eq!(refused.returncode(), 1, "{}", refused.stdout);
    assert_eq!(code(&refused), "REMOTE_REFUSED");
    assert_eq!(pending_ids(&s.a), before);
    assert!(s.a.show(&s.key).get("claim").is_none());
    assert_eq!(s.a.show(&s.key)["title"].as_str(), Some("before"));
    std::fs::remove_file(&hook).unwrap();
    s.a.bead(["sync"]);
    assert!(
        pending_attempts(&s.a).is_empty(),
        "the attempt file is removed once settled: {:?}",
        pending_attempts(&s.a)
    );
    assert_eq!(pending_ids(&s.a), Vec::<String>::new());
    assert!(s.a.show(&s.key).get("claim").is_none());
}

#[test]
fn kill_during_local_confirmation_does_not_leave_partial_atomic_update() {
    let s = PublishedPair::for_claim_update(crate::sandbox(), crate::rust_only);
    let update = [
        "update",
        &s.key,
        "--claim",
        "--title",
        "after",
        "--add-label",
        "accepted",
        "--json",
    ];
    let process =
        s.a.cmd(update)
            .env("BEAD_FAILPOINTS", "atomic-write:claims/@always=sigkill")
            .run();
    assert_eq!(
        process.returncode(),
        -9,
        "confirmation fault boundary was not reached: {}",
        process.stderr
    );
    let partial = s.a.show(&s.key);
    s.b.bead(["sync"]);
    let remote = s.b.show(&s.key);
    s.a.bead(["sync"]);
    let recovered = s.a.show(&s.key);
    assert_eq!(recovered["title"].as_str(), Some("after"));
    assert_eq!(
        json_member(&recovered, "labels"),
        &Json::Array(vec![Json::from("accepted")])
    );
    assert_eq!(
        json_member(&recovered, "claim"),
        json_member(&remote, "claim")
    );
    PublishedPair::assert_atomic_update(&partial);
    assert_eq!(
        s.a.bead(["info"]).unwrap()["integrity"],
        Json::Array(Vec::new()),
        "a half-written attempt file must never be read as events"
    );
}
