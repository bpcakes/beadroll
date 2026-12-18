use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{
    ActorMeta, BoardOp, DEFAULT_BOARD_REF, DEFAULT_THREAD_KIND, MessageAwaitDelta, RetractState,
    ThreadStatus,
};
use beadroll_core::id::EventId;
use beadroll_git::{Cancel, Deadline, ObjectFormat};
use beadroll_store::{BoardStore, ForceMode, layout, load_board_projection_readonly};
use beadroll_test_support::{Gate, git_command, wait_until};

use super::{
    BoardRekeyCompletion, BoardStateValidator, BoardWriteMode, emit_board_event, rekey_board,
};
use crate::Error;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, detached_settings, init_remote, init_sha1_checkout, remote_tip,
};
use crate::board_sync::{BoardPublication, exchange_board, init_board};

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

fn rewrite_remote_rotated_own_segments(
    remote: &Path,
    rep: &str,
    seg1_bytes: &[u8],
    seg2_bytes: &[u8],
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
    let blob1 = run_remote_git(remote, &["hash-object", "-w", "--stdin"], Some(seg1_bytes));
    let blob2 = run_remote_git(remote, &["hash-object", "-w", "--stdin"], Some(seg2_bytes));
    let rep_tree = run_remote_git(
        remote,
        &["mktree"],
        Some(
            format!("100644 blob {blob1}\t000001.jsonl\n100644 blob {blob2}\t000002.jsonl\n")
                .as_bytes(),
        ),
    );
    let events_tree = run_remote_git(
        remote,
        &["mktree"],
        Some(format!("040000 tree {rep_tree}\t{rep}\n").as_bytes()),
    );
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
            "rotated remote segments",
        ],
        None,
    );
    run_remote_git(remote, &["update-ref", DEFAULT_BOARD_REF, &commit], None);
}

#[test]
fn rekey_rotated_old_replica_crash_after_commit_still_allows_immediate_offline_write() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let old_rep = init.store.initial_binding().replica;
    let actor = ActorMeta::named("alice");

    // Local 000001.jsonl has [A, B, C]; remote has rotated [A] in 000001.jsonl and [B] in 000002.jsonl.
    let a = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "event a"), ())),
    )
    .unwrap()
    .event_id;
    let seg1_path = init
        .store
        .dir()
        .join(layout::EVENTS)
        .join(old_rep.as_str())
        .join("000001.jsonl");
    let a_bytes = std::fs::read(&seg1_path).unwrap();

    let b = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((reply_op(a, "event b", None), ())),
    )
    .unwrap()
    .event_id;
    let ab_bytes = std::fs::read(&seg1_path).unwrap();
    let b_bytes = ab_bytes[a_bytes.len()..].to_vec();

    let _c = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((reply_op(a, "event c depending on b", Some(b)), ())),
    )
    .unwrap()
    .event_id;

    rewrite_remote_rotated_own_segments(&remote, old_rep.as_str(), &a_bytes, &b_bytes);

    // Crash right after binding.json commit: staged `old_segments/000002.jsonl` MUST promote B
    // during offline recovery so re-emitted C' is placed and an immediate offline write succeeds!
    let crash_store = BoardStore::open(
        detached_settings(
            &home,
            &checkout,
            Some("rekey.after-commit@nth(1)=error(IO)"),
        ),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();
    let partial = rekey_board(&crash_store, ForceMode::Safe, Deadline::Never).unwrap();
    assert_eq!(partial.completion, BoardRekeyCompletion::PendingRecovery);
    assert_eq!(partial.reemitted.len(), 1);
    let new_c = partial.reemitted[0].new_id;

    let offline = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |proj, binding| {
            assert_eq!(binding.replica, partial.new_replica);
            assert!(proj.pending().is_empty(), "C' must not be pending");
            assert!(proj.message(b).is_some(), "rotated B must be installed");
            assert!(
                proj.message(new_c).is_some(),
                "re-emitted C' must be placed"
            );
            Ok((reply_op(a, "offline after rotated crash", Some(new_c)), ()))
        },
    )
    .unwrap();
    assert_eq!(offline.binding.replica, partial.new_replica);

    let ex = exchange_board(
        &init.store,
        &mut BoardStateValidator::new(),
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(ex.publication, BoardPublication::Confirmed);
    assert!(ex.state.projection().message(offline.event_id).is_some());
}

#[test]
fn rekey_post_commit_meta_flush_failure_returns_pending_merge() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let actor = ActorMeta::named("alice");
    let offline = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "offline before rekey"), ())),
    )
    .unwrap();

    // Fail `meta.json` flush during post-commit merge: rekey must report PendingMerge while
    // preserving the committed replica and reemitted mapping.
    let meta_fail_store = BoardStore::open(
        detached_settings(
            &home,
            &checkout,
            Some("dir-flush:meta.json@nth(1)=errno(EIO)"),
        ),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();
    let outcome = rekey_board(&meta_fail_store, ForceMode::Safe, Deadline::Never).unwrap();
    assert_eq!(outcome.completion, BoardRekeyCompletion::PendingMerge);
    assert_ne!(outcome.new_replica, offline.binding.replica);
    assert_eq!(outcome.reemitted.len(), 1);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.contains("post-commit reconciliation did not finish"))
    );

    let ex = exchange_board(
        &init.store,
        &mut BoardStateValidator::new(),
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(ex.publication, BoardPublication::Confirmed);
    assert_eq!(ex.binding.replica, outcome.new_replica);
}

#[test]
fn emit_board_event_rejects_cross_thread_reply_to_and_missing_targets_before_appending() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let actor = ActorMeta::named("alice");

    let t1 = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "thread 1"), ())),
    )
    .unwrap()
    .event_id;
    let t2 = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("beta", "thread 2"), ())),
    )
    .unwrap()
    .event_id;
    let bogus = EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_9999);

    // Cross-thread reply_to (T1 with reply_to=T2) must fail BEFORE appending anything!
    let err_cross = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((reply_op(t1, "cross-thread", Some(t2)), ())),
    )
    .unwrap_err();
    assert!(matches!(err_cross, Error::Validation(_)));

    // Missing thread status target & missing message retract target must also fail before append.
    let err_thread = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| {
            Ok((
                BoardOp::ThreadStatus {
                    thread_uid: bogus,
                    status: ThreadStatus::Resolved,
                    reason: None,
                },
                (),
            ))
        },
    )
    .unwrap_err();
    assert!(matches!(err_thread, Error::Validation(_)));

    let err_msg = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| {
            Ok((
                BoardOp::MessageRetract {
                    message_uid: bogus,
                    state: RetractState::Retracted,
                    reason: None,
                },
                (),
            ))
        },
    )
    .unwrap_err();
    assert!(matches!(err_msg, Error::Validation(_)));

    let proj = load_board_projection_readonly(&init.store).unwrap();
    assert_eq!(proj.messages().len(), 2, "no inert events may be appended");
}

#[test]
fn cancellation_during_first_segment_dir_flush_aborts_before_writing_bytes() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();

    let gate = Gate::from_path(dir.path().join("flush-gate"));
    let cancel = Arc::new(Cancel::new().unwrap());
    let fp = format!("dir-flush:000001.jsonl={}", gate.action());
    let mut settings = (*detached_settings(&home, &checkout, Some(&fp))).clone();
    settings.git = settings
        .git
        .with_deadline(Deadline::Never, Arc::clone(&cancel));
    let cancel_store = BoardStore::open(
        Arc::new(settings),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();

    let gate_ready = gate.ready();
    let gate_go = dir.path().join("flush-gate.go");
    let cancel_bg = Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        wait_until(
            "first-segment dir-flush gate",
            Duration::from_secs(10),
            || gate_ready.exists(),
        );
        cancel_bg.cancel();
        std::fs::write(&gate_go, b"").unwrap();
    });

    let err = emit_board_event(
        &cancel_store,
        &ActorMeta::named("alice"),
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "must not write"), ())),
    )
    .unwrap_err();
    stopper.join().unwrap();
    assert!(err.interrupted(), "expected Cancelled error, got {err:?}");

    let proj = load_board_projection_readonly(&init.store).unwrap();
    assert!(
        proj.threads().is_empty(),
        "pre-write cancellation must leave zero event bytes written"
    );
}

#[test]
fn cancellation_at_rekey_before_commit_aborts_without_swapping_binding() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let old_rep = init.store.initial_binding().replica;
    emit_board_event(
        &init.store,
        &ActorMeta::named("alice"),
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "offline before cancel"), ())),
    )
    .unwrap();

    let gate = Gate::from_path(dir.path().join("rekey-commit-gate"));
    let cancel = Arc::new(Cancel::new().unwrap());
    let fp = format!("rekey.before-commit={}", gate.action());
    let mut settings = (*detached_settings(&home, &checkout, Some(&fp))).clone();
    settings.git = settings
        .git
        .with_deadline(Deadline::Never, Arc::clone(&cancel));
    let cancel_store = BoardStore::open(
        Arc::new(settings),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();

    let gate_ready = gate.ready();
    let gate_go = dir.path().join("rekey-commit-gate.go");
    let cancel_bg = Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        wait_until("rekey.before-commit gate", Duration::from_secs(10), || {
            gate_ready.exists()
        });
        cancel_bg.cancel();
        std::fs::write(&gate_go, b"").unwrap();
    });

    let err = rekey_board(&cancel_store, ForceMode::Safe, Deadline::Never).unwrap_err();
    stopper.join().unwrap();
    assert!(err.interrupted(), "expected Cancelled error, got {err:?}");

    let ws_lock = init.store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, old_rep);
}
