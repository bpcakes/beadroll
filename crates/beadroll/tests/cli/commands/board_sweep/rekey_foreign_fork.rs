use std::path::PathBuf;

use beadroll_git::ObjectFormat;
use beadroll_store::layout;
use beadroll_test_support::board::rewrite_board_segments;
use beadroll_test_support::{Machine, Sandbox, json_find, parse_json, path_text};

use super::rekey_recovery::{open_event_line, read_binding_replica, rekey_dir_names, seg1_path};
use super::{make_bare_remote, read_all_threads_canonical};

struct ForeignForkFixture {
    cwd: PathBuf,
    remote: PathBuf,
    rep_c: String,
    c_original: PathBuf,
    t_gone_uid: String,
    a: Machine,
    b: Machine,
    store_a: PathBuf,
    old_rep_a: String,
    t1_uid: String,
}

fn join_replica_and_store(machine: &Machine, cwd: &PathBuf, remote_str: &str) -> (String, PathBuf) {
    let joined = machine
        .cmd(["board", "join", remote_str, "--alias", "team"])
        .cwd(cwd)
        .expect_json();
    let replica = joined["replica"].as_str().unwrap().to_owned();
    let store = machine
        .home()
        .join(layout::BOARDS)
        .join(joined["dir"].as_str().unwrap());
    (replica, store)
}

fn setup_foreign_fork(sandbox: &Sandbox) -> ForeignForkFixture {
    let root = sandbox.root().join("board-rekey-foreign-fork");
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let remote = make_bare_remote(&root, "foreign-fork.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let a = crate::this_build(sandbox, "ff-a");
    let b = crate::this_build(sandbox, "ff-b");
    let c = crate::this_build(sandbox, "ff-c");
    let d = crate::this_build(sandbox, "ff-d");

    let init_a = a
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", "team", "--handle", "alice",
        ])
        .cwd(&cwd)
        .expect_json();
    let old_rep_a = init_a["replica"].as_str().unwrap().to_owned();
    let store_a = a
        .home()
        .join(layout::BOARDS)
        .join(init_a["dir"].as_str().unwrap());
    let (rep_b, store_b) = join_replica_and_store(&b, &cwd, remote_str);
    let (rep_c, store_c) = join_replica_and_store(&c, &cwd, remote_str);
    let (rep_d, store_d) = join_replica_and_store(&d, &cwd, remote_str);

    let t1 = b
        .cmd(["board", "post", "alpha", "surviving root", "--as", "bob"])
        .cwd(&cwd)
        .expect_json();
    let t1_id = t1["id"].as_str().unwrap().to_owned();
    let t1_uid = t1["uid"].as_str().unwrap().to_owned();
    let b_bytes = std::fs::read(seg1_path(&store_b, &rep_b)).unwrap();

    let t_gone = c
        .cmd([
            "board",
            "post",
            "doomed",
            "thread that will vanish",
            "--offline",
            "--as",
            "carol",
        ])
        .cwd(&cwd)
        .expect_json();
    let t_gone_id = t_gone["id"].as_str().unwrap().to_owned();
    c.cmd(["board", "sync"]).cwd(&cwd).expect_json();

    a.cmd(["board", "sync"]).cwd(&cwd).expect_json();
    for (id, body) in [
        (t1_id.as_str(), "alice reply on surviving t1"),
        (t_gone_id.as_str(), "alice reply on doomed thread"),
    ] {
        a.cmd(["board", "reply", id, body, "--offline", "--as", "alice"])
            .cwd(&cwd)
            .expect_json();
    }

    d.cmd([
        "board",
        "post",
        "gamma",
        "unrelated concurrent thread",
        "--offline",
        "--as",
        "dave",
    ])
    .cwd(&cwd)
    .expect_json();
    let d_bytes = std::fs::read(seg1_path(&store_d, &rep_d)).unwrap();
    let c_forked = open_event_line(&rep_c, Vec::new(), "carol", "alt", "alternate branch");
    rewrite_board_segments(
        &remote,
        "test rewrite board replicas",
        &[
            (&rep_b, &[&b_bytes]),
            (&rep_c, &[&c_forked]),
            (&rep_d, &[&d_bytes]),
        ],
    );

    ForeignForkFixture {
        cwd,
        remote,
        c_original: seg1_path(&store_c, &rep_c),
        rep_c,
        t_gone_uid: t_gone["uid"].as_str().unwrap().to_owned(),
        a,
        b,
        store_a,
        old_rep_a,
        t1_uid,
    }
}

#[test]
fn rekey_after_foreign_fork_preserves_surviving_causal_past_and_quarantines_vanished_targets() {
    let sandbox = crate::sandbox();
    let fix = setup_foreign_fork(&sandbox);

    fix.a
        .cmd(["board", "sync"])
        .cwd(&fix.cwd)
        .run_json()
        .assert_exit(1)
        .assert_error_code("JOURNAL_FORK");

    fix.a
        .cmd(["board", "rekey", "--board", "team"])
        .cwd(&fix.cwd)
        .failpoints("rekey.after-promote-segments=exit(98)")
        .run_json()
        .assert_exit(98);

    let synced_a = fix.a.cmd(["board", "sync"]).cwd(&fix.cwd).expect_json();
    assert_eq!(synced_a["publication"].as_str(), Some("confirmed"));
    assert!(rekey_dir_names(&fix.store_a).is_empty());
    let new_rep_a = read_binding_replica(&fix.store_a);
    assert_ne!(new_rep_a, fix.old_rep_a);

    // Surviving causal past: re-emitted reply depends ONLY on t1_uid (never widened!).
    let reemitted_raw = std::fs::read_to_string(seg1_path(&fix.store_a, &new_rep_a)).unwrap();
    let reemitted_lines: Vec<&str> = reemitted_raw.lines().collect();
    assert_eq!(reemitted_lines.len(), 1, "{reemitted_raw}");
    let reemitted_ev = parse_json(reemitted_lines[0]).unwrap();
    assert_eq!(
        reemitted_ev["data"]["body"].as_str(),
        Some("alice reply on surviving t1")
    );
    let deps: Vec<&str> = reemitted_ev["deps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        deps,
        vec![fix.t1_uid.as_str()],
        "re-emitted event must preserve only surviving past without widening: {reemitted_ev:?}"
    );

    // Vanished target reply was written to the dedicated *-quarantined artifact, old canonical segment is gone.
    let old_dir = fix.store_a.join(layout::EVENTS).join(&fix.old_rep_a);
    assert!(
        !seg1_path(&fix.store_a, &fix.old_rep_a).exists(),
        "old canonical segment should be retired after rekey cleanup"
    );
    let quarantine_files: Vec<PathBuf> = std::fs::read_dir(&old_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(".fork-") && name.ends_with("-quarantined"))
        })
        .collect();
    assert_eq!(
        quarantine_files.len(),
        1,
        "expected dedicated -quarantined artifact in {old_dir:?}, got {quarantine_files:?}"
    );
    let quarantined_raw = std::fs::read_to_string(&quarantine_files[0]).unwrap();
    let quarantined_lines: Vec<&str> = quarantined_raw.lines().collect();
    assert_eq!(
        quarantined_lines.len(),
        1,
        "expected exactly one quarantined event: {quarantined_raw}"
    );
    let quarantined_ev = parse_json(quarantined_lines[0]).unwrap();
    assert_eq!(
        quarantined_ev["data"]["body"].as_str(),
        Some("alice reply on doomed thread"),
        "unexpected quarantined event: {quarantined_ev:?}"
    );
    assert!(!quarantined_raw.contains("alice reply on surviving t1"));

    let doctor_a = fix
        .a
        .cmd(["board", "doctor", "--board", "team"])
        .cwd(&fix.cwd)
        .expect_json();
    assert_eq!(
        json_find(&doctor_a["checks"], "name", "pending")["status"].as_str(),
        Some("ok"),
        "expected zero stranded pending events after rekey: {doctor_a:?}"
    );
    assert_eq!(
        json_find(&doctor_a["checks"], "name", "chain")["status"].as_str(),
        Some("ok"),
        "expected intact chain after rekey: {doctor_a:?}"
    );

    fix.b.cmd(["board", "sync"]).cwd(&fix.cwd).expect_json();
    let state_a = read_all_threads_canonical(&fix.a, &fix.cwd);
    let state_b = read_all_threads_canonical(&fix.b, &fix.cwd);
    assert_eq!(state_a, state_b);
    let rendered = format!("{state_a:?}");
    assert!(rendered.contains("alice reply on surviving t1"));
    assert!(rendered.contains("alternate branch"));
    assert!(rendered.contains("unrelated concurrent thread"));
    assert!(!rendered.contains("thread that will vanish"));
    assert!(!rendered.contains("alice reply on doomed thread"));
}

#[test]
fn crash_after_displacement_does_not_allow_a_different_question_to_inherit_an_answer() {
    let sandbox = crate::sandbox();
    let fix = setup_foreign_fork(&sandbox);
    fix.a
        .cmd(["board", "rekey"])
        .cwd(&fix.cwd)
        .failpoints("rekey.before-commit=exit(98)")
        .run_json()
        .assert_exit(98);
    assert_eq!(read_binding_replica(&fix.store_a), fix.old_rep_a);
    assert!(!rekey_dir_names(&fix.store_a).is_empty());

    let replacement = std::fs::read_to_string(&fix.c_original)
        .unwrap()
        .replace("thread that will vanish", "replacement question");
    rewrite_board_segments(
        &fix.remote,
        "reuse the displaced thread ID",
        &[(&fix.rep_c, &[replacement.as_bytes()])],
    );
    for command in ["sync", "rekey", "read"] {
        let run = fix.a.cmd(["board", command]).cwd(&fix.cwd).run_json();
        run.assert_exit(1).assert_error_code("JOURNAL_FORK");
        assert!(run.stderr.contains(&fix.t_gone_uid), "{run:?}");
        assert!(!run.stderr.contains("replacement question"));
    }
    assert!(rekey_dir_names(&fix.store_a).is_empty());
    assert_eq!(read_binding_replica(&fix.store_a), fix.old_rep_a);

    let fresh = crate::this_build(&sandbox, "ff-fresh");
    join_replica_and_store(&fresh, &fix.cwd, path_text(&fix.remote));
    let thread = fresh
        .cmd(["board", "read", "--local", "--thread", &fix.t_gone_uid])
        .cwd(&fix.cwd)
        .expect_json();
    let messages = thread["thread"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["body"].as_str(), Some("replacement question"));
}
