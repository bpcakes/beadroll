use beadroll_test_support::{Json, Machine, json, path_text};

use super::{assert_rejected_import, assert_validation};
use crate::commands::fixtures::record;
use crate::fixtures::comment_texts;

fn shapes() -> [(&'static str, Json); 6] {
    [
        ("list of strings", json!(["text"])),
        ("object", json!({"id": 1})),
        ("number", json!(5)),
        ("string", json!("abc")),
        ("true", json!(true)),
        ("list holding null", json!([null])),
    ]
}

fn with_comments(key: &str, title: &str, comments: Json) -> Json {
    record(key, title, json!({"comments": comments}))
}

#[test]
fn wrong_comment_shapes_fail_the_import_with_validation() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "comments").initialized("ex");
    let good = record("ex-good", "good", json!({}));
    for (name, comments) in shapes() {
        let bad = with_comments("ex-bad", name, comments);
        assert_rejected_import(&sandbox, &m, name, &[good.clone(), bad]);
    }
    let listed = m.bead(["list", "--all", "--limit", "0"]).unwrap();
    assert_eq!(listed["total"].as_i64(), Some(0), "{listed:?}");
    let comment = json!({
        "id": 7,
        "author": "a",
        "text": "kept",
        "created_at": "2026-01-01T00:00:00Z",
    });
    let kept = with_comments("ex-good", "good", json!([comment]));
    let ok = sandbox.records("ok.jsonl", &[kept]);
    let imported = m.bead(["import", path_text(&ok)]).unwrap();
    assert_eq!(imported["imported"].as_i64(), Some(1), "{imported:?}");
    assert_eq!(comment_texts(&m.show("ex-good")), ["kept"]);
}

#[test]
fn init_import_with_wrong_comment_shape_is_validation() {
    let sandbox = crate::sandbox();
    let bad = with_comments("bx-bad", "t", json!(["x"]));
    let path = sandbox.records("init.jsonl", &[bad]);
    let m = Machine::new(&sandbox, "comments-init");
    let proc = m.run([
        "init",
        "--prefix",
        "bx",
        "--import",
        path_text(&path),
        "--json",
    ]);
    assert_validation(&proc, "init --import with comments as a list of strings");
}
