use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_store::{Endpoint, claim_files, read_attempt};
use beadroll_sync::{Error, Tx, locked, synchronise};
use beadroll_test_support::{Machine, git, json, json_line};

use super::damage_tip;
use crate::support::{Gate, actor, alongside, sandbox, text, workspace};

fn pending_twin(store: &Path, accepted: &Path) -> PathBuf {
    let pending = store.join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let twin = pending.join(accepted.file_name().unwrap());
    std::fs::copy(accepted, &twin).unwrap();
    twin
}

#[test]
fn a_retry_reports_only_its_final_confirmations_and_all_incoming_events() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "owned here"]).unwrap()["id"]);
    a.bead(["claim", &key]);
    a.bead(["release", &key]);
    b.bead(["sync"]);
    a.bead(["create", "local edit", "--offline"]);
    b.bead(["create", "before the first merge"]);

    let publishing = Gate::new(&sandbox, "publishing");
    let backoff = Gate::new(&sandbox, "backoff");
    let faults = format!(
        "publish.before={};backoff={}",
        publishing.action(),
        backoff.action()
    );
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let attempts = claim_files(&ws).unwrap();
    let attempt = |op: &str| {
        attempts
            .iter()
            .find(|path| read_attempt(path, None)[0]["op"].as_str() == Some(op))
            .unwrap()
    };
    let first = attempt("claim");
    let last = attempt("release");
    let first_id = text(&read_attempt(first, None)[0]["id"]);
    let last_id = text(&read_attempt(last, None)[0]["id"]);
    assert_ne!(first_id, last_id);
    let first_pending = pending_twin(&ws.dir, first);

    let (result, met) = alongside(
        || synchronise(&ws, &Endpoint::at(sandbox.origin())),
        |done| {
            let published = publishing.meet(done, || {
                assert!(
                    !first_pending.exists(),
                    "the first merge confirmed its twin"
                );
                b.bead(["create", "after the first merge"]);
            });
            let retried = backoff.meet(done, || pending_twin(&ws.dir, last));
            (published, retried)
        },
    );
    assert!(
        met.0.is_some() && met.1.is_some(),
        "both round boundaries were reached"
    );
    let synced = result.unwrap();
    assert_eq!((synced.attempts, synced.pulled, synced.pushed), (2, 2, 1));
    assert_eq!(synced.confirmed, [last_id]);
    assert!(
        !met.1.unwrap().exists(),
        "the final merge confirmed its twin"
    );
    assert_eq!(ws.settings.failpoints.hits("publish.before"), 2);
    assert_eq!(ws.settings.failpoints.hits("backoff"), 1);
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export());
}

#[test]
fn a_rebuilt_round_reports_the_rename_its_first_merge_made() {
    let sandbox = sandbox();
    let (mut m1, m2) = (Machine::new(&sandbox, "m1"), Machine::new(&sandbox, "m2"));
    m1.extra.insert("BEAD_ROTATE_BYTES".into(), "1".into());
    m1.bead(["init", "--prefix", "ex"]);
    m2.bead(["sync"]);
    let record = json!({
        "id": "ex-a", "title": "A", "status": "open", "priority": 2, "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    });
    let path = sandbox.root().join("ext.jsonl");
    std::fs::write(&path, json_line(&record) + "\n").unwrap();
    let path = path.to_str().expect("a UTF-8 path");
    m1.bead(["import", path]);
    m1.bead(["create", "later"]);
    m2.bead(["import", path, "--offline"]);
    let origin = sandbox.origin().to_str().unwrap();
    let tip = git(
        ["--git-dir", origin, "rev-parse", "refs/beads/journal"],
        None,
    );
    let listed = git(
        [
            "--git-dir",
            origin,
            "ls-tree",
            "-r",
            "--name-only",
            tip.trim(),
        ],
        None,
    );
    let last = (listed.lines())
        .filter(|path| path.ends_with(".jsonl") && !path.contains("/claims/"))
        .max()
        .expect("m1's last segment")
        .to_owned();
    let blob = git(
        [
            "--git-dir",
            origin,
            "rev-parse",
            &format!("{}:{last}", tip.trim()),
        ],
        None,
    );
    let import = (listed.lines())
        .filter(|path| path.ends_with(".jsonl") && !path.contains("/claims/") && *path != last)
        .find(|path| {
            git(
                [
                    "--git-dir",
                    origin,
                    "show",
                    &format!("{}:{path}", tip.trim()),
                ],
                None,
            )
            .contains("ex-a")
        })
        .expect("m1's import segment")
        .to_owned();
    let ws = workspace(&m2, sandbox.origin(), &[]);
    let sync_git = ws.dir.join("sync.git");
    let fetch = [
        "--git-dir",
        sync_git.to_str().unwrap(),
        "fetch",
        "-q",
        origin,
        "+refs/beads/journal:refs/beads/held",
    ];
    git(fetch, None);
    damage_tip(&sync_git, blob.trim());
    let retry = Gate::new(&sandbox, "retry");
    let faults = format!(
        "fetch.fetched@nth(2)={};backoff@always=skip",
        retry.action()
    );
    let ws = workspace(&m2, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (result, met) = alongside(
        || synchronise(&ws, &Endpoint::at(sandbox.origin())),
        |done| {
            retry.meet(done, || {
                (ws.dir.join(&import).exists(), ws.dir.join(&last).exists())
            })
        },
    );
    assert_eq!(
        met,
        Some((true, false)),
        "the first merge wrote before it failed"
    );
    let synced = result.expect("the rebuilt round succeeds");
    assert!(
        synced.sync_repo_rebuilt.is_some(),
        "the merge found sync.git damaged"
    );
    reports_the_copy_that_gave_way(&m2, sandbox.origin(), &synced.renamed);
}

#[test]
fn a_retried_round_reports_against_the_keys_the_sync_began_with() {
    let sandbox = sandbox();
    let (m1, m2, m3) = (
        Machine::new(&sandbox, "m1"),
        Machine::new(&sandbox, "m2"),
        Machine::new(&sandbox, "m3"),
    );
    m1.bead(["init", "--prefix", "ex"]);
    m2.bead(["sync"]);
    m3.bead(["sync"]);
    let record = json!({
        "id": "ex-a", "title": "A", "status": "open", "priority": 2, "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    });
    let path = sandbox.root().join("ext.jsonl");
    std::fs::write(&path, json_line(&record) + "\n").unwrap();
    let path = path.to_str().expect("a UTF-8 path");
    m3.bead(["import", path, "--offline"]);
    m2.bead(["import", path, "--offline"]);
    let publishing = Gate::new(&sandbox, "publishing");
    let backoff = Gate::new(&sandbox, "backoff");
    let faults = format!(
        "publish.before={};backoff={}",
        publishing.action(),
        backoff.action()
    );
    let ws = workspace(&m2, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (result, met) = alongside(
        || synchronise(&ws, &Endpoint::at(sandbox.origin())),
        |done| {
            let published = publishing.meet(done, || m3.bead(["sync"]));
            let retried = backoff.meet(done, || m2.bead(["sync"]));
            (published, retried)
        },
    );
    assert!(
        met.0.is_some() && met.1.is_some(),
        "both round boundaries were reached"
    );
    let synced = result.expect("the retried round succeeds");
    reports_the_copy_that_gave_way(&m2, sandbox.origin(), &synced.renamed);
}

#[test]
fn a_merge_that_fails_before_writing_keeps_the_keys_the_sync_began_with() {
    let sandbox = sandbox();
    let (m1, m2, m3) = (
        Machine::new(&sandbox, "m1"),
        Machine::new(&sandbox, "m2"),
        Machine::new(&sandbox, "m3"),
    );
    m1.bead(["init", "--prefix", "ex"]);
    m2.bead(["sync"]);
    m3.bead(["sync"]);
    let record = json!({
        "id": "ex-a", "title": "A", "status": "open", "priority": 2, "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    });
    let path = sandbox.root().join("ext.jsonl");
    std::fs::write(&path, json_line(&record) + "\n").unwrap();
    let path = path.to_str().expect("a UTF-8 path");
    m3.bead(["import", path]);
    m2.bead(["import", path, "--offline"]);
    let origin = sandbox.origin().to_str().unwrap();
    let tip = git(
        ["--git-dir", origin, "rev-parse", "refs/beads/journal"],
        None,
    );
    let listed = git(
        [
            "--git-dir",
            origin,
            "ls-tree",
            "-r",
            "--name-only",
            tip.trim(),
        ],
        None,
    );
    let ours = |path: &&str| path.ends_with(".jsonl") && !path.contains("/claims/");
    let segments: Vec<&str> = listed.lines().filter(ours).collect();
    let ws = workspace(&m2, sandbox.origin(), &[]);
    let sync_git = ws.dir.join("sync.git");
    git(
        [
            "--git-dir",
            sync_git.to_str().unwrap(),
            "fetch",
            "-q",
            origin,
            "+refs/beads/journal:refs/beads/held",
        ],
        None,
    );
    let m3_segment = (segments.iter())
        .find(|path| !ws.dir.join(path).exists())
        .expect("a segment m2 lacks");
    let blob = git(
        [
            "--git-dir",
            origin,
            "rev-parse",
            &format!("{}:{m3_segment}", tip.trim()),
        ],
        None,
    );
    damage_tip(&sync_git, blob.trim());
    let retry = Gate::new(&sandbox, "retry");
    let faults = format!(
        "fetch.fetched@nth(2)={};backoff@always=skip",
        retry.action()
    );
    let ws = workspace(&m2, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (result, met) = alongside(
        || synchronise(&ws, &Endpoint::at(sandbox.origin())),
        |done| retry.meet(done, || m2.bead(["sync"])),
    );
    assert!(met.is_some(), "the rebuilt round fetched");
    let synced = result.expect("the rebuilt round succeeds");
    assert!(
        synced.sync_repo_rebuilt.is_some(),
        "the first merge found sync.git damaged"
    );
    reports_the_copy_that_gave_way(&m2, sandbox.origin(), &synced.renamed);
}

#[test]
fn a_key_restored_between_rounds_without_a_rename_is_reported() {
    let sandbox = sandbox();
    let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "the issue"]).unwrap()["id"]);
    b.bead(["sync"]);
    let origin = sandbox.origin().to_str().unwrap();
    let tip = git(
        ["--git-dir", origin, "rev-parse", "refs/beads/journal"],
        None,
    );
    let listed = git(
        [
            "--git-dir",
            origin,
            "ls-tree",
            "-r",
            "--name-only",
            tip.trim(),
        ],
        None,
    );
    let ws = workspace(&b, sandbox.origin(), &[]);
    let segment = (listed.lines())
        .filter(|path| path.ends_with(".jsonl") && !path.contains("/claims/"))
        .find(|path| std::fs::read_to_string(ws.dir.join(path)).is_ok_and(|t| t.contains(&key)))
        .expect("a's segment")
        .to_owned();
    let forged = format!("{key}-forged");
    let held = std::fs::read_to_string(ws.dir.join(&segment)).unwrap();
    let rewritten = held.replace(
        &format!("\"key\":\"{key}\""),
        &format!("\"key\":\"{forged}\""),
    );
    assert_ne!(rewritten, held, "the create names the key");
    std::fs::write(ws.dir.join(&segment), rewritten).unwrap();
    assert_eq!(text(&b.show(&forged)["title"]), "the issue");
    let sync_git = ws.dir.join("sync.git");
    let fetch = [
        "--git-dir",
        sync_git.to_str().unwrap(),
        "fetch",
        "-q",
        origin,
        "+refs/beads/journal:refs/beads/held",
    ];
    git(fetch, None);
    let blob = git(
        [
            "--git-dir",
            origin,
            "rev-parse",
            &format!("{}:{segment}", tip.trim()),
        ],
        None,
    );
    damage_tip(&sync_git, blob.trim());
    let retry = Gate::new(&sandbox, "retry");
    let faults = format!(
        "fetch.fetched@nth(2)={};backoff@always=skip",
        retry.action()
    );
    let ws = workspace(&b, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (result, met) = alongside(
        || synchronise(&ws, &Endpoint::at(sandbox.origin())),
        |done| retry.meet(done, || b.bead(["sync"])),
    );
    assert!(met.is_some(), "the rebuilt round fetched");
    let synced = result.expect("the rebuilt round succeeds");
    assert!(
        synced.sync_repo_rebuilt.is_some(),
        "the first merge found sync.git damaged"
    );
    let back = |r: &Value| {
        r.get("from").and_then(Value::as_str) == Some(forged.as_str())
            && r.get("to").and_then(Value::as_str) == Some(key.as_str())
    };
    assert!(synced.renamed.iter().any(back), "{:?}", synced.renamed);
}

fn uid_of(machine: &Machine, origin: &Path, key: &str) -> Option<String> {
    let ws = workspace(machine, origin, &[]);
    let actor = actor(machine);
    locked(&ws, || -> Result<_, Error> {
        let mut tx = Tx::new(&ws, &actor)?;
        Ok(tx
            .state()?
            .resolve(key)
            .map(|issue| issue.uid().to_string()))
    })
    .expect("the store, read")
}

fn reports_the_copy_that_gave_way(machine: &Machine, origin: &Path, renamed: &[Value]) {
    let moved: Vec<&Value> = (renamed.iter())
        .filter(|row| row.get("from").and_then(Value::as_str) == Some("ex-a"))
        .collect();
    let [row] = moved[..] else {
        panic!("one move of ex-a: {renamed:?}");
    };
    let field = |name: &str| row.get(name).and_then(Value::as_str).unwrap_or_default();
    let (uid, to) = (field("uid"), field("to"));
    assert_ne!(to, "ex-a", "{row:?}");
    assert_eq!(uid_of(machine, origin, to).as_deref(), Some(uid), "{row:?}");
    let kept = uid_of(machine, origin, "ex-a");
    assert!(kept.is_some_and(|kept| kept != uid), "{row:?}");
}
