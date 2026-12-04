//! An attempt's files, dropped when no remote took it.

use std::fs;

use beadroll_test_support::{Sandbox, built_bead};

use super::AttemptFiles;

/// A dropped attempt never leaves its receipt behind without it: the receipt goes first, so a
/// removal that fails keeps the attempt beside it, for a later fence to settle. A pair that can be
/// removed is removed whole.
#[test]
fn a_dropped_attempt_never_leaves_its_receipt_without_it() {
    let sandbox = Sandbox::new(built_bead());
    let pending = sandbox.root().join("pending");
    fs::create_dir(&pending).unwrap();
    let files = AttemptFiles {
        confirmed: sandbox.root().join("claims").join("x.json"),
        pending: pending.join("x.json"),
        receipt: pending.join("x.command"),
    };
    fs::write(&files.pending, b"{}\n").unwrap();
    // a receipt no unlink removes: a directory holding a file
    fs::create_dir(&files.receipt).unwrap();
    fs::write(files.receipt.join("held"), b"").unwrap();
    assert!(files.drop_pending().is_err());
    assert!(
        files.pending.is_file(),
        "the attempt stays with its receipt"
    );

    fs::remove_dir_all(&files.receipt).unwrap();
    fs::write(&files.receipt, b"{}").unwrap();
    files.drop_pending().unwrap();
    assert!(!files.pending.exists(), "the attempt is dropped");
    assert!(!files.receipt.exists(), "with its receipt");
}
