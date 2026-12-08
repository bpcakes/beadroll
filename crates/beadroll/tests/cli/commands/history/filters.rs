use super::super::fixtures::{create, machine};

#[test]
fn log_by_excludes_null_actor_fields() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Actor filter check"]);

    let by_none = a.bead(["log", "--by", "none"]).unwrap();
    assert!(
        by_none.as_array().unwrap().is_empty(),
        "null actor fields must not match 'none': {by_none:?}"
    );
}

#[test]
fn log_cursor_delta_returns_empty_then_verbose_summary_and_commit() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let issue = create(&a, &["Cursor delta target"]);

    let cursor = a.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        a.bead(["log", "--since", &cursor])
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        a.bead(["log", "-v", "--since", &cursor])
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );

    a.bead(["comments", "add", &issue, "delta check"]);
    let rows = a.bead(["log", "-v", "--since", &cursor]).unwrap();
    let entries = rows.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("delta check")),
        "{entries:?}"
    );
    assert!(
        entries[0].get("commit").is_some(),
        "verbose log must always include commit key: {entries:?}"
    );
}
