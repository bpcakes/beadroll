use std::path::{Path, PathBuf};

use beadroll_test_support::{
    Json, Machine, PublishedPair, copy_tree, json, json_line, json_lines, json_member,
};

use super::{pair, set_up};
use crate::fixtures::{events, last_own_segment, retitle, side_files};

struct ForeignFile {
    path: PathBuf,
    original: Vec<u8>,
}

impl ForeignFile {
    fn from_peer(s: &PublishedPair, source: &Path) -> Self {
        let relative = source
            .strip_prefix(s.a.store())
            .expect("a file in the store");
        let path = s.b.store().join(relative);
        let original = bytes(source);
        assert_eq!(bytes(&path), original, "the peer holds the published bytes");
        Self { path, original }
    }

    fn segment(s: &PublishedPair) -> Self {
        Self::from_peer(s, &last_own_segment(&s.a))
    }

    #[track_caller]
    fn assert_fork_repaired(&self, machine: &Machine, damaged: &[u8]) {
        let result = machine.bead(["sync"]).expect("bead sync prints a record");
        let relative = self
            .path
            .strip_prefix(machine.store())
            .expect("a file in the store");
        let published = relative.to_str().expect("a UTF-8 path");
        assert_eq!(json_member(&result, "forked_journals"), &json!([published]));
        assert_eq!(
            bytes(&self.path),
            self.original,
            "the remote's copy did not win"
        );
        let kept = side_files(&self.path, ".fork-");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(bytes(&kept[0]), damaged);
    }
}

fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn damage_title(path: &Path, title: &str) -> String {
    let mut rows = events(path);
    retitle(rows.last_mut().expect("the segment's last event"), title);
    let damaged = json_lines(&rows);
    std::fs::write(path, &damaged).expect("the rewritten copy");
    damaged
}

#[test]
fn invalid_own_remote_record_must_not_disable_sync() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, Machine::new);
    a.bead(["sync"]);
    crate::fixtures::append_bytes(&last_own_segment(&a), b"null\n");
    let info = a.bead(["info"]).expect("bead info prints a record");
    let integrity = json_member(&info, "integrity");
    let rows = integrity.as_array().map(<[Json]>::len);
    assert_eq!(rows, Some(1), "{}", json_line(integrity));
    assert_eq!(
        json_member(&a.show(&key), "title"),
        &json!("storage survivor")
    );
    let synced = a.bead(["sync"]).expect("bead sync prints a record");
    assert_eq!(json_member(&synced, "integrity"), &json!(1));
    let again = a.run(["sync", "--json"]);
    assert_eq!(
        again.returncode(),
        0,
        "a previously quarantined malformed record now disables sync:\n{}",
        again.stderr
    );
}

#[test]
fn repair_preserves_a_complete_record_that_only_lacks_newline() {
    let sandbox = crate::sandbox();
    let (a, _) = set_up(&sandbox, Machine::new);
    let expected = a.export();
    let segment = last_own_segment(&a);
    let mut stripped = bytes(&segment);
    while stripped.last() == Some(&b'\n') {
        stripped.pop();
    }
    std::fs::write(&segment, stripped).expect("the segment without its newline");
    assert_eq!(a.export(), expected);
    a.bead(["create", "after missing separator"]);
    a.bead(["sync"]);
    let listed = a.list(&[]);
    assert_eq!(json_member(&listed, "total"), &json!(2));
    let torn = side_files(&segment, ".torn-");
    assert!(torn.is_empty(), "{torn:?}");
    let info = a.bead(["info"]).expect("bead info prints a record");
    assert_eq!(json_member(&info, "integrity"), &json!([]));
}

#[test]
fn repair_foreign_fragment_before_publish_retains_authoritative_events() {
    let s = pair(Machine::new);
    let file = ForeignFile::segment(&s);
    crate::fixtures::append_bytes(&file.path, br#"{"v":1,"id":"unfinished"#);
    let before = s.a.export();
    let result = s.b.bead(["sync"]).expect("bead sync prints a record");
    assert_eq!(json_member(&result, "integrity"), &json!(0));
    assert_eq!(s.a.export(), before);
    assert_eq!(s.b.export(), before);
    assert_eq!(bytes(&file.path), file.original);
    let torn = side_files(&file.path, ".torn-");
    assert_eq!(torn.len(), 1, "{torn:?}");
    let synced = s.a.bead(["sync"]).expect("bead sync prints a record");
    assert_eq!(json_member(&synced, "integrity"), &json!(0));
}

#[test]
fn rewritten_foreign_file_preserves_local_backup_and_published_bytes() {
    let s = pair(Machine::new);
    let file = ForeignFile::segment(&s);
    let published = || s.sandbox.published_bytes(&s.b, &file.path);
    assert_eq!(published(), file.original);
    let damaged = damage_title(&file.path, "damaged local foreign title");
    file.assert_fork_repaired(&s.b, damaged.as_bytes());
    assert_eq!(
        published(),
        file.original,
        "sync replaced the good remote copy"
    );
    let synced = s.a.bead(["sync"]).expect("bead sync prints a record");
    assert_eq!(json_member(&synced, "integrity"), &json!(0));
    assert_eq!(s.a.export(), s.b.export());
}

#[test]
fn a_file_forked_twice_keeps_both_copies_whatever_the_event_clock() {
    let s = pair(crate::rust_only);
    let file = ForeignFile::segment(&s);
    let pinned = "clock@always=at(1800000000000000000)";
    for n in 1..=2 {
        damage_title(&file.path, &format!("changed here {n}"));
        let synced =
            s.b.cmd(["sync", "--json"])
                .env("BEAD_FAILPOINTS", pinned)
                .run();
        assert_eq!(synced.returncode(), 0, "{n}: {}", synced.stderr);
        assert_eq!(
            bytes(&file.path),
            file.original,
            "{n}: the remote's copy did not win"
        );
    }
    let kept = side_files(&file.path, ".fork-");
    assert_eq!(kept.len(), 2, "{kept:?}");
}

#[test]
fn rewritten_confirmed_attempt_is_replaced_by_the_remote_copy_and_kept_beside_it() {
    let s = pair(Machine::new);
    s.a.bead(["claim", &s.key]);
    s.b.bead(["sync"]);
    let claims = s.a.store().join("events").join(s.a.id()).join("claims");
    let accepted = beadroll_test_support::files_ending(&claims, ".json")
        .expect("a's attempts")
        .pop()
        .expect("the claim's attempt");
    let file = ForeignFile::from_peer(&s, &accepted);
    let mut changed = file.original.clone();
    changed.extend_from_slice(b"\n");
    std::fs::write(&file.path, &changed).expect("the changed copy");
    file.assert_fork_repaired(&s.b, &changed);
    assert!(
        s.b.show(&s.key).get("claim").is_some(),
        "the accepted claim was lost"
    );
}

#[test]
fn copied_identity_divergence_across_rotation_refuses_remote_change() {
    let PublishedPair {
        sandbox,
        mut a,
        key,
        ..
    } = pair(Machine::new);
    let mut twin = Machine::new(&sandbox, "identity-twin");
    copy_tree(a.home(), twin.home());
    a.extra.insert("BEAD_ROTATE_BYTES".into(), "1".into());
    twin.extra
        .insert("BEAD_ROTATE_BYTES".into(), "9999999".into());
    twin.bead(["update", &key, "--title", "twin branch", "--offline"]);
    a.bead(["update", &key, "--title", "original branch", "--offline"]);
    a.bead(["sync"]);
    let tip = sandbox.remote_journal();
    let attempted = twin.run(["sync", "--json"]);
    attempted.assert_exit(1).assert_error_code("JOURNAL_FORK");
    assert_eq!(twin.show(&key)["title"], json!("twin branch"));
    assert_eq!(sandbox.remote_journal(), tip);
    assert_eq!(
        json_member(&a.show(&key), "title"),
        &json!("original branch")
    );
}
