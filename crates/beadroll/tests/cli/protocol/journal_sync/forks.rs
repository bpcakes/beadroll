use beadroll_test_support::{Json, Machine, Run, Sandbox, code, copy_tree, json_line, parse_json};

use super::{own_segment, remote_blob, setup, setup_with, two, two_with};

use crate::fixtures::{replace_foreign_key, rewrite_segment};

struct CopiedIdentity {
    twin: Machine,
    key: String,
    result: Run,
}

fn copied_identity_retitles(sandbox: &Sandbox) -> CopiedIdentity {
    let (mut a, key) = setup(sandbox);
    two(sandbox, &a);
    let mut twin = Machine::new(sandbox, "twin");
    copy_tree(a.home(), twin.home());
    a.extra.insert("BEAD_ROTATE_BYTES".into(), "1".into());
    twin.extra
        .insert("BEAD_ROTATE_BYTES".into(), "1000000".into());
    let title = ["--title", "copied identity writer", "--offline"];
    twin.bead(["update", &key].into_iter().chain(title));
    let title = ["--title", "original writer", "--offline"];
    a.bead(["update", &key].into_iter().chain(title));
    a.bead(["sync"]);
    let result = twin.run(["sync", "--json"]);
    CopiedIdentity { twin, key, result }
}

#[test]
fn bug_foreign_fork_report_must_not_replace_published_journal() {
    let sandbox = crate::sandbox();
    let (a, _) = setup(&sandbox);
    let b = two(&sandbox, &a);
    let segment = own_segment(&a);
    let path = segment.strip_prefix(a.store()).unwrap();
    let path = path.to_str().unwrap().to_owned();
    let remote_before = remote_blob(&sandbox, &path);
    let foreign = b.store().join(&path);
    rewrite_segment(&foreign, |rows| {
        retitle(rows.last_mut().unwrap(), "rewritten foreign history");
    });
    let result = b.run(["sync", "--json"]);
    if result.returncode() != 0 {
        assert_eq!(code(&result), "JOURNAL_FORK");
    } else {
        let report = parse_json(&result.stdout).unwrap();
        let forked = Json::Array(vec![Json::from(path.as_str())]);
        assert_eq!(report["forked_journals"], forked);
    }
    assert_eq!(
        remote_blob(&sandbox, &path),
        remote_before,
        "sync reported a foreign fork but then replaced the good remote copy with its local fork"
    );
    assert_eq!(a.run(["sync", "--json"]).returncode(), 0);
}

#[test]
fn a_sync_that_puts_back_a_foreign_journal_reports_the_key_it_changed() {
    let sandbox = crate::sandbox();
    let (a, key) = setup_with(&sandbox, crate::rust_only);
    let b = two_with(&sandbox, &a, crate::rust_only);
    let replacement = replace_foreign_key(&a, &b, &own_segment(&a), &key);
    assert_eq!(
        b.show(&replacement.forged)["title"],
        a.show(&key)["title"],
        "b reads the rewritten key"
    );
    let result = b.run(["sync", "--json"]);
    assert_eq!(result.returncode(), 0, "{}", result.stderr);
    let report = parse_json(&result.stdout).unwrap();
    replacement.assert_renamed(&report);
}

fn retitle(row: &mut Json, title: &str) {
    let fields = match row {
        Json::Object(row) => match row.get_mut("data") {
            Some(Json::Object(data)) => data.get_mut("fields"),
            _ => None,
        },
        _ => None,
    };
    let Some(Json::Object(fields)) = fields else {
        panic!("no data.fields in the last row");
    };
    fields.insert("title".into(), Json::from(title));
}

#[test]
fn bug_copied_machine_id_fork_across_segments_is_detected() {
    let sandbox = crate::sandbox();
    let CopiedIdentity { result, .. } = copied_identity_retitles(&sandbox);
    assert_ne!(
        result.returncode(),
        0,
        "a shared-machine causal fork split over two segments was accepted without an integrity \
         warning"
    );
    assert_eq!(code(&result), "JOURNAL_FORK");
}

#[test]
fn bug_segment_boundary_fork_must_not_erase_concurrent_title() {
    let sandbox = crate::sandbox();
    let CopiedIdentity { twin, key, result } = copied_identity_retitles(&sandbox);
    if result.returncode() != 0 {
        assert_eq!(code(&result), "JOURNAL_FORK");
        return;
    }
    let shown = twin.show(&key);
    let conflicts = shown.get("conflicts").and_then(Json::as_object);
    assert!(
        conflicts.is_some_and(|conflicts| conflicts.contains_key("title")),
        "concurrent title vanished because segment order invented ancestry: {}",
        json_line(&shown)
    );
}
