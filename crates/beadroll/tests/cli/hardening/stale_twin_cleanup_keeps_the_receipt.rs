use std::fs::OpenOptions;
use std::io::Write as _;

use beadroll_store::glob_ending;

#[test]
fn damaged_twin_of_an_accepted_release_keeps_its_receipt() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "g54-twin");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "X"]).expect("the new issue");
    let x = created["id"].as_str().expect("an id").to_owned();
    a.bead(["claim", &x]);
    let crashed = a
        .cmd(["release", &x])
        .env("BEAD_FAILPOINTS", "ownership.after-confirm=exit(97)")
        .run();
    assert_eq!(
        crashed.returncode(),
        97,
        "the release did not stop after its local confirmation: {}",
        crashed.stderr
    );
    let pending = a.store().join("pending");
    assert_eq!(glob_ending(&pending, ".command").len(), 1);
    let twin = glob_ending(&pending, ".json");
    let twin = twin.first().expect("the pending twin");
    let mut file = OpenOptions::new().append(true).open(twin).unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    let retry = a.run(["release", &x, "--json"]);
    assert_eq!(
        retry.returncode(),
        0,
        "retry of the accepted release not recognised: {}",
        retry.stderr
    );
    let shown = a.show(&x);
    assert!(shown.get("claim").is_none(), "{shown:?}");
}
