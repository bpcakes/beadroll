use std::path::Path;

use beadroll_core::json::write;
use beadroll_test_support::{
    Json, Machine, failure_code, git, json, json_record, parse_json, printed_id, sync_in_order,
};

use crate::commands::fixtures::{count, ops};
use crate::fixtures::{COMPACT_ASCII, confirmed_attempts, crash_after_push, journal_events};

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

#[test]
fn damaged_immutable_attempt_cannot_replace_remote_transaction() {
    let sandbox = crate::sandbox();
    let [a, b, c] = sandbox.machines(["q01-a", "q01-b", "q01-c"]);
    a.bead(["init", "--prefix", "ex"]);
    let key = a.create("before");
    sync_in_order(&[&a, &b]);
    a.bead([
        "update",
        &key,
        "--claim",
        "--title",
        "accepted",
        "--add-label",
        "kept",
    ]);
    b.sync();

    let attempt = confirmed_attempts(&b)
        .into_iter()
        .find(|path| read_text(path).lines().count() == 3)
        .expect("an attempt of three lines");
    let accepted = sandbox.published_bytes(&b, &attempt);
    let text = read_text(&attempt);
    std::fs::write(
        &attempt,
        format!("{}\n", text.lines().next().expect("an attempt")),
    )
    .unwrap();

    b.run_json(["sync"]).assert_ok();
    c.sync();
    let shown = c.show(&key);
    assert_eq!(shown["title"], Json::from("accepted"), "{shown:?}");
    assert_eq!(shown.get("labels"), Some(&json!(["kept"])), "{shown:?}");
    assert_eq!(sandbox.published_bytes(&b, &attempt), accepted);
}

#[test]
fn an_incomplete_publication_cannot_cost_a_damaged_batch_its_receipt() {
    for sync_first in [false, true] {
        let (sandbox, a) = crate::this_build_tracker("incomplete-a");
        let b = crate::this_build(&sandbox, "incomplete-b");
        let keys = ["first", "second"].map(|title| a.create(title));
        a.bead(["claim", &keys[0], &keys[1]]);
        b.sync();
        let release = ["release", &keys[0], &keys[1]];
        crate::fixtures::crash_before_push(a.cmd(release));
        let [pending]: [_; 1] = crate::fixtures::pending_attempts(&a).try_into().unwrap();
        let original = read_text(&pending);
        let (first, last) = original.split_once('\n').unwrap();
        let tail = if sync_first {
            last.replacen("\"deps\":[", "\"deps\":[null,", 1)
        } else {
            "{".to_owned()
        };
        assert_ne!(last, tail);
        let dir = b.store().join("events").join(a.replica_id()).join("claims");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(pending.file_name().unwrap()),
            format!("{first}\n{tail}"),
        )
        .unwrap();
        std::fs::write(&pending, "{").unwrap();
        b.sync();
        let tip = sandbox.journal_tip();
        if sync_first {
            assert_eq!(a.expect_json(["sync"])["confirmed"], json!([]));
        }
        for _ in 0..2 {
            a.run_json(release).assert_error_code("UNRESOLVED");
            assert!(pending.with_extension("command").exists());
            assert_eq!(sandbox.journal_tip(), tip);
            assert!(keys.iter().all(|key| a.show(key).get("claim").is_some()));
        }
    }
}

#[test]
fn malformed_attempt_is_inert_as_a_whole() {
    let (_sandbox, a) = crate::tracker("q01-malformed");
    let key = a.create("survivor");
    let records = journal_events(&a);
    let created = records
        .iter()
        .find(|event| event["op"] == Json::from("create"))
        .expect("the create event");
    let created = created["id"].clone();
    let claim_id = "019a4444-0001-7000-8000-000000000001";
    let claim = json!({
        "v": 1,
        "id": claim_id,
        "replica": "c0440001",
        "deps": [(created.clone())],
        "actor": {"agent": "test", "thread": "corrupt-thread"},
        "op": "claim",
        "issue": created,
        "data": {"mode": "online", "generation": 1},
    });
    let path = a
        .store()
        .join("events")
        .join("c0440001")
        .join("claims")
        .join(format!("{claim_id}.json"));
    let folder = path.parent().expect("the attempt's folder");
    std::fs::create_dir_all(folder.parent().expect("the replica's folder")).unwrap();
    std::fs::create_dir(folder).unwrap();
    let mut bytes = write(&claim, COMPACT_ASCII).unwrap().into_bytes();
    bytes.extend_from_slice(b"\n{");
    std::fs::write(&path, bytes).unwrap();

    let shown = a.show(&key);
    assert!(
        shown.get("claim").is_none(),
        "a valid prefix of a malformed attempt became confirmed"
    );
    assert!(a.info()["integrity"].truthy());
}

#[test]
fn retry_after_accepted_claiming_parent_move_keeps_parent() {
    let (sandbox, a) = crate::tracker("q02-a");
    let first = a.create("first parent");
    let second = a.create("second parent");
    let child = printed_id(a.bead(["create", "child", "--parent", &first]));
    a.sync();
    let peer = Machine::new(&sandbox, "q02-peer").synced();

    let move_child = ["update", &child, "--claim", "--parent", &second, "--json"];
    crash_after_push(&a, &move_child);
    assert_eq!(a.show(&child)["parent"], Json::from(first.as_str()));
    let retry = a.run(move_child);
    retry.assert_ok();
    let second = Json::from(second);
    assert_eq!(a.show(&child).get("parent"), Some(&second));
    peer.sync();
    assert_eq!(peer.show(&child).get("parent"), Some(&second));
}

#[test]
fn retry_after_accepted_claiming_close_emits_one_close() {
    let (_sandbox, a) = crate::tracker("q02-close");
    let key = a.create("close once");
    a.sync();
    let close = ["update", &key, "--claim", "--status", "closed", "--json"];
    crash_after_push(&a, &close);
    let retry = a.run(close);
    retry.assert_ok();
    let closes = count(&ops(&a, &key), "close");
    assert_eq!(closes, 1, "the recovered command appended a second close");
}

#[test]
fn future_manifest_is_refused_without_remote_rewrite() {
    let (sandbox, a) = crate::tracker("q04-a");
    a.bead(["create", "published"]);
    a.sync();

    let attacker = sandbox.clone("q04-attacker", None);
    let at = Some(attacker.as_path());
    git(
        [
            "fetch",
            "-q",
            "origin",
            "refs/beads/journal:refs/remotes/origin/beads-journal",
        ],
        at,
    );
    git(
        [
            "checkout",
            "-q",
            "--detach",
            "refs/remotes/origin/beads-journal",
        ],
        at,
    );
    let store = a.store();
    let workspace = store.file_name().expect("the store's name").to_str();
    let manifest = json!({"format": 2, "workspace": (workspace.expect("a UTF-8 name"))});
    let manifest = json_record(&manifest);
    std::fs::write(attacker.join("manifest.json"), manifest).unwrap();
    std::fs::write(
        attacker.join("future-state.bin"),
        "future state must survive\n",
    )
    .unwrap();
    git(["add", "-A"], at);
    git(
        [
            "-c",
            "user.name=review",
            "-c",
            "user.email=review@example.invalid",
            "commit",
            "-q",
            "-m",
            "future tracker format",
        ],
        at,
    );
    git(
        ["push", "-q", "--force", "origin", "HEAD:refs/beads/journal"],
        at,
    );
    let future_tip = sandbox.remote_journal().expect("the future journal");

    let fresh = Machine::new(&sandbox, "q04-fresh");
    let result = fresh.run_json(["sync"]);
    let after = sandbox.remote_journal().expect("a journal");
    let listing = sandbox.origin_git(["ls-tree", "-r", "--name-only", after.as_str()]);
    let names: Vec<_> = listing.lines().collect();
    let shown = sandbox.origin_git(["show", format!("{after}:manifest.json").as_str()]);
    let manifest = parse_json(&shown).expect("the manifest is JSON");
    assert_eq!(
        (result.returncode(), failure_code(&result).as_deref()),
        (1, Some("FORMAT_UNSUPPORTED")),
        "future format was not refused as such: {}{}",
        result.stdout,
        result.stderr
    );
    assert_eq!(after, future_tip, "sync rewrote the future-format head");
    assert_eq!(manifest["format"], Json::from(2));
    assert!(names.contains(&"future-state.bin"), "{names:?}");
}
