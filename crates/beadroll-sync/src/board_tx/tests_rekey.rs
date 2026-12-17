use std::path::Path;

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, MessageAwaitDelta, encode_board_event,
};
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{
    BoardStore, ForceMode, PublishedState, UncertainPush, append_board_events_locked, layout,
    rekey_stage_dir_name, uuid7,
};

use super::{BoardStateValidator, BoardWriteMode, emit_board_event, rekey_board};
use crate::Error;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, default_join_req, detached_settings, init_remote, init_sha1_checkout,
};
use crate::board_sync::{
    BoardPublication, NoopBoardValidator, exchange_board, init_board, join_board, pull_board,
};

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

fn reopen_with_failpoints(
    home: &Path,
    checkout: &Path,
    orig: &BoardStore,
    failpoints: Option<&str>,
) -> BoardStore {
    let settings = detached_settings(home, checkout, failpoints);
    BoardStore::open(
        settings,
        orig.dir_name(),
        &orig.initial_binding().generation,
    )
    .unwrap()
}

struct ForkedOwnFixture {
    _dir: TestDir,
    checkout: std::path::PathBuf,
    home_a: std::path::PathBuf,
    store_a: Box<BoardStore>,
    shared_replica: beadroll_core::id::ReplicaId,
    remote_div_id: EventId,
    local_thread: EventId,
    local_reply: EventId,
}

fn setup_forked_own_replica() -> ForkedOwnFixture {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home_a = dir.path().join("home-a");
    let home_b = dir.path().join("home-b");
    let init_a = init_board(
        detached_settings(&home_a, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let join_b = join_board(
        detached_settings(&home_b, &checkout, None),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    let shared_replica = init_a.store.initial_binding().replica;
    let actor = ActorMeta::named("alice");

    let shared_root = emit_board_event(
        &init_a.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "shared root"), ())),
    )
    .unwrap()
    .event_id;
    pull_board(
        &join_b.store,
        &mut BoardStateValidator::new(),
        Deadline::Never,
    )
    .unwrap();

    let remote_div_id = uuid7(&join_b.store.workspace().settings.clock);
    let remote_div_line = encode_board_event(&BoardEvent {
        id: remote_div_id,
        replica: shared_replica,
        deps: vec![shared_root],
        actor: ActorMeta::named("bob"),
        op: reply_op(shared_root, "remote branch", None),
    })
    .unwrap();
    let b_shared_seg = join_b
        .store
        .dir()
        .join(layout::EVENTS)
        .join(shared_replica.as_str())
        .join("000001.jsonl");
    let mut bytes = std::fs::read(&b_shared_seg).unwrap();
    bytes.extend_from_slice(&remote_div_line);
    std::fs::write(&b_shared_seg, bytes).unwrap();
    exchange_board(
        &join_b.store,
        &mut BoardStateValidator::new(),
        None,
        Deadline::Never,
    )
    .unwrap();

    let local_thread = emit_board_event(
        &init_a.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("beta", "local offline thread"), ())),
    )
    .unwrap()
    .event_id;
    let local_reply = emit_board_event(
        &init_a.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| {
            Ok((
                reply_op(local_thread, "local offline reply", Some(local_thread)),
                (),
            ))
        },
    )
    .unwrap()
    .event_id;

    ForkedOwnFixture {
        _dir: dir,
        checkout,
        home_a,
        store_a: init_a.store,
        shared_replica,
        remote_div_id,
        local_thread,
        local_reply,
    }
}

#[test]
fn rekey_recovers_own_segment_fork_and_survives_before_and_after_commit_crashes() {
    let f = setup_forked_own_replica();

    let fork_err =
        pull_board(&f.store_a, &mut BoardStateValidator::new(), Deadline::Never).unwrap_err();
    assert!(matches!(fork_err, Error::JournalFork(_)));

    // 1. Crash BEFORE binding.json commit leaves old binding intact and cleans `.rekey-*` on next lock_ws.
    let pre_crash_store = reopen_with_failpoints(
        &f.home_a,
        &f.checkout,
        &f.store_a,
        Some("rekey.before-commit@nth(1)=error(IO)"),
    );
    assert!(rekey_board(&pre_crash_store, ForceMode::Safe, Deadline::Never).is_err());
    {
        let ws_lock = f.store_a.lock_ws(Deadline::Never, None).unwrap();
        assert_eq!(ws_lock.binding().replica, f.shared_replica);
    }
    let has_rekey_dir = std::fs::read_dir(f.store_a.dir())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(layout::BOARD_REKEY_PREFIX)
        });
    assert!(
        !has_rekey_dir,
        "uncommitted .rekey-* must be swept on lock_ws"
    );

    // 2. Crash AFTER binding.json commit leaves `.rekey-<new>/` on disk; next lock_ws promotes it!
    let post_crash_store = reopen_with_failpoints(
        &f.home_a,
        &f.checkout,
        &f.store_a,
        Some("rekey.after-commit@nth(1)=error(IO)"),
    );
    assert!(rekey_board(&post_crash_store, ForceMode::Safe, Deadline::Never).is_err());
    let promoted_replica = {
        let ws_lock = f.store_a.lock_ws(Deadline::Never, None).unwrap();
        ws_lock.binding().replica
    };
    assert_ne!(promoted_replica, f.shared_replica);
    assert!(
        !f.store_a
            .dir()
            .join(rekey_stage_dir_name(promoted_replica))
            .exists(),
        "committed .rekey-* must be promoted and removed on next lock_ws"
    );

    let ex = exchange_board(
        &f.store_a,
        &mut BoardStateValidator::new(),
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(ex.publication, BoardPublication::Confirmed);
    let proj = ex.state.projection();
    assert!(proj.message(f.remote_div_id).is_some());
    assert!(proj.message(f.local_thread).is_none());
    assert!(proj.message(f.local_reply).is_none());
    assert!(
        proj.messages()
            .values()
            .any(|m| m.body == "local offline thread")
    );
    assert!(
        proj.messages()
            .values()
            .any(|m| m.body == "local offline reply")
    );
    assert!(!proj.has_chain_break(promoted_replica));
}

#[test]
fn rekey_handles_uncertain_push_guard_and_remote_own_chain_break_without_segment_fork() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let settings = detached_settings(&home, &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let old_replica = init.store.initial_binding().replica;
    let actor = ActorMeta::named("alice");

    // Write 1 normal event and publish, then inject a remote own chain_break (empty deps) with NO segment fork.
    let first = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "first"), ())),
    )
    .unwrap();
    let broken_id = uuid7(&init.store.workspace().settings.clock);
    let broken_line = encode_board_event(&BoardEvent {
        id: broken_id,
        replica: old_replica,
        deps: Vec::new(),
        actor: actor.clone(),
        op: open_op("alpha", "remote own chain break"),
    })
    .unwrap();
    {
        let ws_lock = init.store.lock_ws(Deadline::Never, None).unwrap();
        append_board_events_locked(&ws_lock, &[broken_line]).unwrap();
    }
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert!(matches!(
        exchange_board(
            &init.store,
            &mut BoardStateValidator::new(),
            None,
            Deadline::Never,
        ),
        Err(ref fail) if matches!(fail.error, Error::JournalFork(_))
    ));

    // Inject an in-flight uncertain-push.json matching current remote tip: Safe rekey refuses, Force succeeds.
    let tip = crate::board_sync::tests_support::remote_tip(
        &remote,
        beadroll_core::board::DEFAULT_BOARD_REF,
    )
    .unwrap();
    {
        let ws_lock = init.store.lock_ws(Deadline::Never, None).unwrap();
        ws_lock
            .write_uncertain_push(&UncertainPush {
                binding_epoch: first.binding.binding_epoch,
                endpoint: first.binding.endpoint.clone(),
                fetched_tip: Some(tip),
                commit_oid: Oid::parse(&"f".repeat(40)).unwrap(),
                commit_published: PublishedState::empty_for(&first.binding),
            })
            .unwrap();
    }
    let refused = rekey_board(&init.store, ForceMode::Safe, Deadline::Never).unwrap_err();
    assert!(matches!(
        refused,
        Error::Store(beadroll_store::Error::Config(_))
    ));

    let forced = rekey_board(&init.store, ForceMode::Force, Deadline::Never).unwrap();
    assert_ne!(forced.new_replica, old_replica);
    assert!(forced.reemitted.is_empty());
    assert!(
        UncertainPush::read(init.store.dir()).unwrap().is_none(),
        "Force rekey must clear uncertain-push.json"
    );
    assert!(
        !init
            .store
            .dir()
            .join(layout::EVENTS)
            .join(forced.new_replica.as_str())
            .exists(),
        "rekey with no unpublished events should not create empty replica dir"
    );

    // Next online write under new_replica succeeds cleanly.
    let after = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "after rekey"), ())),
    )
    .unwrap();
    assert_eq!(after.publication, BoardPublication::Confirmed);
    assert_eq!(after.binding.replica, forced.new_replica);
}
