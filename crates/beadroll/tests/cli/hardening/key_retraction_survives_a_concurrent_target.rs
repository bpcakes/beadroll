use super::{dangling_pair, import_target};
use crate::fixtures::{blocking_record as record, edges};
use beadroll_test_support::{Json, converge, path_text};

#[test]
fn dep_remove_of_a_dangling_key_survives_a_concurrent_target_import() {
    let sandbox = crate::sandbox();
    let (m1, m2) = dangling_pair(&sandbox);
    let none: Vec<(String, String)> = Vec::new();
    import_target(&sandbox, &m2, &["ex-a"]);
    m1.bead(["dep", "remove", "ex-a", "ex-b"]);
    assert_eq!(edges(&m1, "ex-a"), none);
    converge(&[&m1, &m2]);
    assert_eq!(
        edges(&m1, "ex-a"),
        none,
        "the dependency m1 took back came back once the concurrent import of ex-b was merged"
    );
    let ready = m1.ready();
    assert!(ready.contains("ex-a"), "ex-a is not in {ready:?}");
    let cycles = m1.bead(["dep", "cycles"]).expect("the cycles");
    let count = cycles
        .get("count")
        .unwrap_or_else(|| panic!("no count in {cycles:?}"));
    assert_eq!(count, &Json::from(0));
}

#[test]
fn reimport_that_drops_the_dependency_survives_a_concurrent_target_import() {
    let sandbox = crate::sandbox();
    let (m1, m2) = dangling_pair(&sandbox);
    import_target(&sandbox, &m2, &[]);
    m1.bead([
        "import",
        path_text(&sandbox.records("cleared.jsonl", &[record("ex-a", &[])])),
    ]);
    converge(&[&m1, &m2]);
    assert_eq!(
        edges(&m2, "ex-a"),
        Vec::<(String, String)>::new(),
        "the re-import's retraction was undone by the concurrent import of its target"
    );
}
