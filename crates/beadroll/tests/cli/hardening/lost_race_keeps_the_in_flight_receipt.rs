use beadroll_test_support::{Gate, beside};

use crate::fixtures::pending_receipts;

#[test]
fn ordinary_contention_after_a_settled_receipt_retries_the_claim() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "contend").initialized("ex");
    let x = a.create("X");
    let y = a.create("Y");
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "contend-b").synced();
    crate::fixtures::crash_after_push(&a, &["claim", &x]);
    assert_eq!(a.run(["sync"]).returncode(), 0);
    let receipts = pending_receipts(&a);
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    let contention = Gate::new(&sandbox, "before-claim-push");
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
        Some("contend-thread-0001")
    );
}
