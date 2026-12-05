use beadroll_store::glob_ending;
use beadroll_test_support::{Gate, beside, printed_id};

use crate::hardening::{TrackerSetup, rust_tracker_machine};

#[test]
fn ordinary_contention_after_a_settled_receipt_retries_the_claim() {
    let sandbox = crate::sandbox();
    let a = rust_tracker_machine(&sandbox, "g09-contend", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    let y = printed_id(a.bead(["create", "Y"]));
    a.bead(["sync"]);
    let b = rust_tracker_machine(&sandbox, "g09-contend-b", TrackerSetup::Sync);
    let lost = a
        .cmd(["claim", &x])
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(lost.returncode(), 99, "{}", lost.stderr);
    assert_eq!(a.run(["sync"]).returncode(), 0);
    let receipts = glob_ending(&a.store().join("pending"), ".command");
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    let contention = Gate::new(&sandbox, "g09-before-claim-push");
    let failpoints = format!("claim.before-push={}", contention.action());
    let (claimed, contended) = beside(
        || {
            let claim = a.cmd(["claim", &y, "--json"]);
            claim.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| {
            contention.meet(finished, || {
                b.bead(["create", "B's unrelated work"]);
                b.bead(["sync"]);
            })
        },
    );
    assert!(contended.is_some(), "the contention was not injected");
    assert!(
        !claimed.crashed(),
        "claim crashed after an ordinary refused push: {}",
        claimed.stderr
    );
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    assert_eq!(
        a.show(&y)["claim"]["thread"].as_str(),
        Some("g09-contend-thread-0001")
    );
}
