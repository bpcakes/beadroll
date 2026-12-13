use beadroll_sync::ROUNDS;
use beadroll_test_support::{Machine, code};

use super::{setup, setup_with, two_with};

#[test]
fn remote_rollback_and_deleted_ref_restore_from_surviving_copy() {
    let sandbox = crate::sandbox();
    let (a, _) = setup(&sandbox);
    a.bead(["sync"]);
    let old_tip = sandbox.journal_tip();
    a.bead(["create", "survives rollback"]);
    a.bead(["sync"]);
    let expected = a.export();
    sandbox.origin_git(["update-ref", "refs/beads/journal", &old_tip]);
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b").synced();
    assert_eq!(b.export(), expected);
    sandbox.origin_git(["update-ref", "-d", "refs/beads/journal"]);
    a.bead(["sync"]);
    let c = Machine::new(&sandbox, "c").synced();
    assert_eq!(c.export(), expected);
}

#[test]
fn manifest_missing_and_foreign_workspace_are_refused() {
    let sandbox = crate::sandbox();
    let (a, _) = setup(&sandbox);
    a.bead(["sync"]);
    let code_tip = sandbox.origin_git(["rev-parse", "main"]);
    sandbox.origin_git(["update-ref", "refs/beads/journal", code_tip.trim()]);
    a.run(["sync", "--json"])
        .assert_error_code("MANIFEST_MISSING");
    sandbox.origin_git(["update-ref", "-d", "refs/beads/journal"]);
    a.bead(["sync"]);
    let elsewhere = a.cmd(["sync", "--json"]);
    let elsewhere = elsewhere.env("BEAD_WORKSPACE", "a-different-workspace");
    elsewhere.run().assert_error_code("WORKSPACE_MISMATCH");
}

#[test]
fn retry_exhaustion_retains_local_edits_and_no_partial_claim() {
    let sandbox = crate::sandbox();
    let (a, key) = setup_with(&sandbox, crate::rust_only);
    two_with(&sandbox, &a, crate::rust_only);
    a.bead(["create", "unpublished edit", "--offline"]);
    let counter = sandbox.root().join("rejections");
    let path = sandbox.advance_before_push(&counter);
    let before = a.export();
    let commands: [&[&str]; 2] = [&["claim", &key, "--json"], &["sync", "--json"]];
    for (index, args) in (1..).zip(commands) {
        let command = args[0];
        let result = a
            .cmd(args)
            .env("PATH", &path)
            .env("BEAD_FAILPOINTS", "backoff@always=skip")
            .run();
        assert_eq!(
            code(&result),
            "SYNC_CONFLICT",
            "{command}: {}",
            result.stderr
        );
        let moved = std::fs::read_to_string(&counter).unwrap();
        let rounds = usize::try_from(ROUNDS).unwrap();
        assert_eq!(moved.lines().count(), rounds * index, "{command}");
        assert_eq!(a.export(), before, "{command}");
        let issue = a.show(&key);
        assert!(issue.get("claim").is_none(), "{command}: {issue:?}");
    }
    a.bead(["sync"]);
    assert_eq!(
        a.bead(["info"]).unwrap()["waiting_events"].as_i64(),
        Some(0)
    );
}
