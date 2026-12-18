use beadroll_test_support::Gate;

use crate::fixtures::pending_receipts;

#[test]
fn ordinary_contention_after_a_settled_receipt_retries_the_claim() {
    let (sandbox, a) = crate::this_build_tracker("contend");
    let x = a.create("X");
    let y = a.create("Y");
    a.sync();
    let b = crate::this_build(&sandbox, "contend-b").synced();
    crate::fixtures::crash_after_push(&a, &["claim", &x]);
    a.run(["sync"]).assert_ok();
    let receipts = pending_receipts(&a);
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    let contention = Gate::new(&sandbox, "before-claim-push");
    let (claimed, ()) =
        contention.run_at("claim.before-push", a.cmd(["claim", &y, "--json"]), || {
            b.bead(["create", "B's unrelated work"]);
            b.sync();
        });
    assert!(
        !claimed.crashed(),
        "claim crashed after an ordinary refused push: {}",
        claimed.stderr
    );
    claimed.assert_ok();
    assert_eq!(
        a.show(&y)["claim"]["thread"].as_str(),
        Some("contend-thread-0001")
    );
}
