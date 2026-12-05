use beadroll_test_support::{Machine, code};

#[test]
fn sync_exchanges_only_through_the_remote_and_ref_it_expects() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let info = a.bead(["info"]).unwrap();
    let remote = info["remote"].as_str().unwrap().to_owned();
    let ref_name = info["ref"].as_str().unwrap().to_owned();
    a.bead(["create", "made offline", "--offline"]);
    let published = sandbox.remote_journal();
    assert!(published.is_some());

    let elsewhere = a.run(["sync", "--json", "--expect-remote", "/elsewhere.git"]);
    assert_eq!(
        code(&elsewhere),
        "EXPECTATION_MISMATCH",
        "{}",
        elsewhere.stderr
    );
    let other_ref = a.run(["sync", "--json", "--expect-ref", "refs/beads/other"]);
    assert_eq!(
        code(&other_ref),
        "EXPECTATION_MISMATCH",
        "{}",
        other_ref.stderr
    );
    assert_eq!(sandbox.remote_journal(), published);

    let config = a.checkout().join(".beadroll.json");
    std::fs::write(&config, "{\n \"ref\": \"refs/beads/other\"\n}\n").unwrap();
    let moved = a.run([
        "sync",
        "--json",
        "--expect-remote",
        &remote,
        "--expect-ref",
        &ref_name,
    ]);
    assert_eq!(code(&moved), "EXPECTATION_MISMATCH", "{}", moved.stderr);
    assert!(
        moved.stderr.contains("refs/beads/other"),
        "{}",
        moved.stderr
    );
    assert_eq!(sandbox.remote_journal(), published);
    std::fs::remove_file(&config).unwrap();

    let synced = (a.bead([
        "sync",
        "--expect-remote",
        &remote,
        "--expect-ref",
        &ref_name,
    ]))
    .unwrap();
    assert_eq!(synced["remote"], info["remote"]);
    assert_eq!(synced["ref"], info["ref"]);
    assert_eq!(synced["pushed"].as_i64(), Some(1));
    assert_ne!(sandbox.remote_journal(), published);
}
