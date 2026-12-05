use beadroll_test_support::{Machine, printed_id};

#[test]
fn list_receipt_does_not_block_claims() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "g55-shape");
    a.bead(["init", "--prefix", "ex"]);
    let x = printed_id(a.bead(["create", "X"]));
    let y = printed_id(a.bead(["create", "Y"]));
    a.bead(["sync"]);
    let pending = a.store().join("pending");
    if !pending.is_dir() {
        std::fs::create_dir(&pending).unwrap();
    }
    let receipt = pending.join("01900000-0000-7000-8000-0000000000bb.command");
    std::fs::write(&receipt, "[]").unwrap();
    assert_eq!(a.run(["sync"]).returncode(), 0);
    assert!(receipt.exists());
    let claim = a
        .cmd(["claim", &x, "--json"])
        .thread("g55-other-thread")
        .run();
    assert!(!claim.crashed(), "{}", claim.stderr);
    assert_eq!(claim.returncode(), 0, "{}", claim.stderr);
    let mine = a.run(["claim", &y, "--json"]);
    assert_eq!(mine.returncode(), 0, "{}", mine.stderr);
    assert!(
        !receipt.exists(),
        "the receipt that is not an object was kept"
    );
}
