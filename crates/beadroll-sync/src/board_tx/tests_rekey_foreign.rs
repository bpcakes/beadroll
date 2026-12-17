use std::io::Write as _;
use std::path::Path;

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_BOARD_REF, DEFAULT_THREAD_KIND, MessageAwaitDelta,
    encode_board_event,
};
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{ForceMode, layout, load_board_projection_readonly, uuid7};
use beadroll_test_support::git_command;

use super::{BoardStateValidator, BoardWriteMode, emit_board_event, rekey_board};
use crate::Error;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout, remote_tip,
};
use crate::board_sync::{BoardPublication, exchange_board, init_board, join_board, pull_board};

fn open_op(channel: &str, body: &str) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: channel.to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: Vec::new(),
    }
}

fn reply_op(thread_uid: EventId, body: &str, reply_to: Option<EventId>) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to,
        await_delta: MessageAwaitDelta::default(),
    }
}

fn run_remote_git(remote: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut cmd = git_command();
    cmd.arg("--git-dir")
        .arg(remote)
        .env("GIT_AUTHOR_NAME", "bead")
        .env("GIT_AUTHOR_EMAIL", "bead@localhost")
        .env("GIT_COMMITTER_NAME", "bead")
        .env("GIT_COMMITTER_EMAIL", "bead@localhost")
        .args(args);
    let out = if let Some(bytes) = input {
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    } else {
        cmd.output().unwrap()
    };
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn rewrite_remote_with_two_replicas(
    remote: &Path,
    rep_a: &str,
    bytes_a: &[u8],
    rep_b: &str,
    bytes_b: &[u8],
) {
    let old_tip = remote_tip(remote, DEFAULT_BOARD_REF).unwrap();
    let manifest_out = git_command()
        .arg("--git-dir")
        .arg(remote)
        .args(["show", &format!("{old_tip}:manifest.json")])
        .output()
        .unwrap();
    assert!(manifest_out.status.success());
    let manifest_oid = run_remote_git(
        remote,
        &["hash-object", "-w", "--stdin"],
        Some(&manifest_out.stdout),
    );
    let blob_a = run_remote_git(remote, &["hash-object", "-w", "--stdin"], Some(bytes_a));
    let blob_b = run_remote_git(remote, &["hash-object", "-w", "--stdin"], Some(bytes_b));
    let tree_a = run_remote_git(
        remote,
        &["mktree"],
        Some(format!("100644 blob {blob_a}\t000001.jsonl\n").as_bytes()),
    );
    let tree_b = run_remote_git(
        remote,
        &["mktree"],
        Some(format!("100644 blob {blob_b}\t000001.jsonl\n").as_bytes()),
    );
    let mut entries = [
        format!("040000 tree {tree_a}\t{rep_a}\n"),
        format!("040000 tree {tree_b}\t{rep_b}\n"),
    ];
    entries.sort();
    let events_tree = run_remote_git(remote, &["mktree"], Some(entries.concat().as_bytes()));
    let root_tree = run_remote_git(
        remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {events_tree}\tevents\n100644 blob {manifest_oid}\tmanifest.json\n"
            )
            .as_bytes(),
        ),
    );
    let commit = run_remote_git(
        remote,
        &[
            "commit-tree",
            &root_tree,
            "-p",
            old_tip.as_str(),
            "-m",
            "forked foreign",
        ],
        None,
    );
    run_remote_git(remote, &["update-ref", DEFAULT_BOARD_REF, &commit], None);
}

struct ForeignForkFixture {
    _dir: TestDir,
    store_a: Box<beadroll_store::BoardStore>,
    t1: EventId,
    f2_alt_id: EventId,
    c_unrelated: EventId,
}

fn seed_before_foreign_fork(
    store_a: &beadroll_store::BoardStore,
    store_b: &beadroll_store::BoardStore,
) -> (EventId, Vec<u8>) {
    let t1 = emit_board_event(
        store_b,
        &ActorMeta::named("bob"),
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "surviving root"), ())),
    )
    .unwrap()
    .event_id;
    let b_seg = store_b
        .dir()
        .join(layout::EVENTS)
        .join(store_b.initial_binding().replica.as_str())
        .join("000001.jsonl");
    let b_prefix_bytes = std::fs::read(&b_seg).unwrap();

    emit_board_event(
        store_b,
        &ActorMeta::named("bob"),
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((reply_op(t1, "will vanish", None), ())),
    )
    .unwrap();
    let t_gone = emit_board_event(
        store_b,
        &ActorMeta::named("bob"),
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("doomed", "thread that will vanish"), ())),
    )
    .unwrap()
    .event_id;

    pull_board(store_a, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    emit_board_event(
        store_a,
        &ActorMeta::named("alice"),
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((reply_op(t1, "alice on surviving t1", None), ())),
    )
    .unwrap();
    emit_board_event(
        store_a,
        &ActorMeta::named("alice"),
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((reply_op(t_gone, "alice on doomed thread", None), ())),
    )
    .unwrap();
    (t1, b_prefix_bytes)
}

fn setup_foreign_fork_fixture() -> ForeignForkFixture {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let init_a = init_board(
        detached_settings(&dir.path().join("home-a"), &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let join_b = join_board(
        detached_settings(&dir.path().join("home-b"), &checkout, None),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    let join_c = join_board(
        detached_settings(&dir.path().join("home-c"), &checkout, None),
        default_join_req(&remote, &checkout),
    )
    .unwrap();

    let (t1, mut b_forked) = seed_before_foreign_fork(&init_a.store, &join_b.store);
    let f2_alt_id = uuid7(&join_c.store.workspace().settings.clock);
    let f2_alt_line = encode_board_event(&BoardEvent {
        id: f2_alt_id,
        replica: join_b.store.initial_binding().replica,
        deps: vec![t1],
        actor: ActorMeta::named("bob"),
        op: reply_op(t1, "alternate branch", None),
    })
    .unwrap();
    b_forked.extend_from_slice(&f2_alt_line);

    let c_unrelated = emit_board_event(
        &join_c.store,
        &ActorMeta::named("carol"),
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("gamma", "unrelated concurrent thread"), ())),
    )
    .unwrap()
    .event_id;
    let c_seg = join_c
        .store
        .dir()
        .join(layout::EVENTS)
        .join(join_c.store.initial_binding().replica.as_str())
        .join("000001.jsonl");
    let c_bytes = std::fs::read(&c_seg).unwrap();
    rewrite_remote_with_two_replicas(
        &remote,
        join_b.store.initial_binding().replica.as_str(),
        &b_forked,
        join_c.store.initial_binding().replica.as_str(),
        &c_bytes,
    );

    ForeignForkFixture {
        _dir: dir,
        store_a: init_a.store,
        t1,
        f2_alt_id,
        c_unrelated,
    }
}

#[test]
fn rekey_after_foreign_fork_preserves_maximal_past_and_quarantines_vanished_targets() {
    let f = setup_foreign_fork_fixture();

    let pulled = pull_board(&f.store_a, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    assert!(!pulled.state.projection().pending().is_empty());

    assert!(matches!(
        exchange_board(
            &f.store_a,
            &mut BoardStateValidator::new(),
            None,
            Deadline::Never,
        ),
        Err(ref fail) if matches!(fail.error, Error::JournalFork(_))
    ));

    let rekeyed = rekey_board(&f.store_a, ForceMode::Safe, Deadline::Never).unwrap();
    assert_eq!(rekeyed.reemitted.len(), 1);
    assert_eq!(rekeyed.quarantined.len(), 1);
    let recovered_id = rekeyed.reemitted[0].new_id;

    let proj = load_board_projection_readonly(&f.store_a).unwrap();
    assert!(
        proj.pending().is_empty(),
        "old stranded suffix must be stripped"
    );
    assert_eq!(proj.ancestry().deps_of(recovered_id), Some(&[f.t1][..]));
    assert!(!proj.ancestry().reaches(recovered_id, f.f2_alt_id));
    assert!(!proj.ancestry().reaches(recovered_id, f.c_unrelated));
    assert_eq!(
        proj.message(recovered_id).unwrap().body,
        "alice on surviving t1"
    );

    let old_dir = f
        .store_a
        .dir()
        .join(layout::EVENTS)
        .join(rekeyed.old_replica.as_str());
    let has_quarantine = std::fs::read_dir(&old_dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".fork-"));
    assert!(
        has_quarantine,
        "vanished target must be quarantined in *.fork-*"
    );

    let ex = exchange_board(
        &f.store_a,
        &mut BoardStateValidator::new(),
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(ex.publication, BoardPublication::Confirmed);
}
