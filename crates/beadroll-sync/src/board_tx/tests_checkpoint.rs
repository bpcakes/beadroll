use beadroll_core::board::{
    ActorMeta, AwaitAnswerKind, BOARD_MAX_BODY_BYTES, BOARD_MAX_DEPS, BoardEvent, BoardJournal,
    BoardOp, ClearAwaiting, DEFAULT_THREAD_KIND, EncodeError, MessageAwaitDelta, RetractState,
    ThreadStatus, encode_board_event,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{append_board_events_locked, load_board_projection_readonly};

use super::{
    BoardWriteMode, ReplyAwaitMode, build_board_event_batch, emit_board_event,
    plan_ask_await_delta, plan_reply_await_delta, plan_thread_status,
};
use crate::Error;
use crate::board_sync::init_board;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, detached_settings, init_remote, init_sha1_checkout,
};

fn minted_id(millis: u64, seq: u64) -> EventId {
    let raw = ((u128::from(millis) & ((1 << 48) - 1)) << 80)
        | (0x7u128 << 76)
        | ((u128::from(seq >> 62) & 0xfff) << 64)
        | (0b10u128 << 62)
        | (u128::from(seq) & ((1 << 62) - 1));
    EventId::from_u128(raw)
}

fn rep(n: u32) -> ReplicaId {
    ReplicaId::from_u32(n)
}

fn thread_open(channel: &str, body: &str, awaiting: Vec<&str>) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: channel.to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: awaiting.into_iter().map(str::to_owned).collect(),
    }
}

fn enc(id: EventId, replica: ReplicaId, deps: Vec<EventId>, actor: &str, op: BoardOp) -> Vec<u8> {
    encode_board_event(&BoardEvent {
        id,
        replica,
        deps,
        actor: ActorMeta::named(actor),
        op,
    })
    .unwrap()
}

#[test]
fn checkpoint_exact_1024_frontier_with_own_predecessor_emits_zero() {
    let own = rep(0xaaaa_0001);
    let actor = ActorMeta::named("alice");
    let mut journal = BoardJournal::new();
    let own_id = minted_id(1_700_000_000_000, 1);
    let own_bytes = enc(
        own_id,
        own,
        vec![],
        "alice",
        thread_open("alpha", "own", vec![]),
    );
    journal.add_segment(&own_bytes, own, "own");
    for idx in 1..BOARD_MAX_DEPS {
        let r = rep(0x2000_0000 + idx as u32);
        let id = minted_id(1_700_000_000_000, (idx as u64) + 10);
        let bytes = enc(id, r, vec![], "bob", thread_open("alpha", "f", vec![]));
        journal.add_segment(&bytes, r, "f");
    }
    let proj = journal.replay();
    assert_eq!(proj.placed_frontier().len(), BOARD_MAX_DEPS);
    assert!(proj.placed_frontier().contains(&own_id));

    let mut seq = 10_000u64;
    let batch = build_board_event_batch(
        &proj,
        own,
        &actor,
        thread_open("alpha", "after 1024", vec![]),
        || {
            seq += 1;
            minted_id(1_700_000_100_000, seq)
        },
    )
    .unwrap();
    assert!(
        batch.checkpoints.is_empty(),
        "1024 frontier heads including own predecessor must emit 0 checkpoints"
    );
    assert_eq!(batch.lines.len(), 1);
    journal.add_segment(&batch.lines[0], own, "own2");
    let after = journal.replay();
    assert!(!after.has_chain_break(own));
    assert_eq!(
        after.ancestry().deps_of(batch.event_id).unwrap().len(),
        BOARD_MAX_DEPS
    );
    assert!(
        after
            .ancestry()
            .deps_of(batch.event_id)
            .unwrap()
            .contains(&own_id)
    );
}

#[test]
fn checkpoint_exact_1024_frontier_without_own_predecessor_emits_one() {
    let own = rep(0xaaaa_0001);
    let actor = ActorMeta::named("alice");
    let own_id = minted_id(1_700_000_000_000, 1);
    let own_bytes = enc(
        own_id,
        own,
        vec![],
        "alice",
        thread_open("alpha", "own", vec![]),
    );

    let mut journal = BoardJournal::new();
    journal.add_segment(&own_bytes, own, "own");
    let foreign_dep = rep(0x3000_0000);
    let child_of_own = minted_id(1_700_000_000_001, 2);
    let child_bytes = enc(
        child_of_own,
        foreign_dep,
        vec![own_id],
        "bob",
        thread_open("alpha", "depends on own", vec![]),
    );
    journal.add_segment(&child_bytes, foreign_dep, "dep");
    for idx in 1..BOARD_MAX_DEPS {
        let r = rep(0x3000_0000 + idx as u32);
        let id = minted_id(1_700_000_000_002, (idx as u64) + 10);
        let bytes = enc(id, r, vec![], "bob", thread_open("alpha", "f", vec![]));
        journal.add_segment(&bytes, r, "f");
    }
    let proj = journal.replay();
    assert_eq!(proj.placed_frontier().len(), BOARD_MAX_DEPS);
    assert!(!proj.placed_frontier().contains(&own_id));

    let mut seq = 20_000u64;
    let batch = build_board_event_batch(
        &proj,
        own,
        &actor,
        thread_open("alpha", "after 1025 union", vec![]),
        || {
            seq += 1;
            minted_id(1_700_000_200_000, seq)
        },
    )
    .unwrap();
    assert_eq!(
        batch.checkpoints.len(),
        1,
        "1024 frontier heads without own_predecessor in frontier yields union size 1025 => 1 checkpoint"
    );
    assert_eq!(batch.lines.len(), 2);
    let merged: Vec<u8> = batch.lines.iter().flatten().copied().collect();
    journal.add_segment(&merged, own, "own2");
    let after = journal.replay();
    assert!(!after.has_chain_break(own));
    let cp_id = batch.checkpoints[0];
    let cp_deps = after.ancestry().deps_of(cp_id).unwrap();
    assert_eq!(cp_deps.len(), BOARD_MAX_DEPS);
    assert!(cp_deps.contains(&own_id));
    let final_deps = after.ancestry().deps_of(batch.event_id).unwrap();
    assert_eq!(final_deps.len(), 2);
    assert!(final_deps.contains(&cp_id));
    for head in proj.placed_frontier() {
        assert!(after.ancestry().reaches(batch.event_id, *head));
    }
}

#[test]
fn multi_checkpoint_compacts_over_2050_heads_and_refuses_oversized_domain_before_disk_write() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let settings = detached_settings(&dir.path().join("home"), &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let own = init.store.initial_binding().replica;
    let actor = ActorMeta::named("alice");

    // Seed 2,050 concurrent foreign roots in events/.
    let mut all_roots = Vec::new();
    for idx in 0..2_050u32 {
        let r = rep(0x4000_0000 + idx);
        let id = minted_id(1_700_000_000_000, u64::from(idx) + 1);
        all_roots.push(id);
        let bytes = enc(id, r, vec![], "bob", thread_open("scale", "root", vec![]));
        let seg = init
            .store
            .dir()
            .join("events")
            .join(r.as_str())
            .join("000001.jsonl");
        std::fs::create_dir_all(seg.parent().unwrap()).unwrap();
        std::fs::write(&seg, &bytes).unwrap();
    }

    // Oversized body (>64 KiB) fails pre-append validation without writing orphan checkpoints!
    let oversized_body = "x".repeat(BOARD_MAX_BODY_BYTES + 1);
    let err = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((thread_open("scale", &oversized_body, vec![]), ())),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Validation(_)));
    assert!(
        !init.store.dir().join("events").join(own.as_str()).exists(),
        "failed pre-append validation must not write orphan checkpoints to disk"
    );

    // Valid post emits 2 checkpoints (2050 -> 1027 -> 4) + 1 domain event cleanly.
    let emitted = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((thread_open("scale", "compacted", vec![]), ())),
    )
    .unwrap();
    assert_eq!(emitted.checkpoints.len(), 2);

    let proj = load_board_projection_readonly(&init.store).unwrap();
    assert!(!proj.has_chain_break(own));
    assert_eq!(proj.placed_frontier(), &[emitted.event_id]);
    for root in &all_roots {
        assert!(proj.ancestry().reaches(emitted.event_id, *root));
    }
}

#[test]
fn own_predecessor_is_preserved_and_own_chain_break_or_unplaced_predecessor_refuses_append() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let settings = detached_settings(&dir.path().join("home"), &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let own = init.store.initial_binding().replica;
    let actor = ActorMeta::named("alice");

    let e1 = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((thread_open("alpha", "one", vec![]), ())),
    )
    .unwrap()
    .event_id;
    let e2 = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((thread_open("alpha", "two", vec![]), ())),
    )
    .unwrap()
    .event_id;

    let proj = load_board_projection_readonly(&init.store).unwrap();
    assert!(proj.ancestry().deps_of(e2).unwrap().contains(&e1));

    // Inject an own-replica chain break and verify emit refuses before appending.
    let broken_id = minted_id(1_700_000_500_000, 1);
    let broken_line = enc(
        broken_id,
        own,
        vec![],
        "alice",
        thread_open("alpha", "broken", vec![]),
    );
    {
        let ws_lock = init.store.lock_ws(Deadline::Never, None).unwrap();
        append_board_events_locked(&ws_lock, &[broken_line]).unwrap();
    }
    let mut planned = false;
    let err = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| {
            planned = true;
            Ok((thread_open("alpha", "blocked", vec![]), ()))
        },
    )
    .unwrap_err();
    assert!(matches!(err, Error::JournalFork(_)));
    assert!(!planned);

    let broken = load_board_projection_readonly(&init.store).unwrap();
    let err = build_board_event_batch(&broken, own, &actor, BoardOp::Checkpoint, || broken_id)
        .unwrap_err();
    assert!(matches!(err, Error::JournalFork(_)));
}

#[test]
fn request_and_status_helpers_follow_reply_ask_and_idempotency_rules() {
    let r1 = rep(0xaaaa_0001);
    let r2 = rep(0xbbbb_0002);
    let t_id = minted_id(1_700_000_000_000, 1);
    let ans_id = minted_id(1_700_000_000_010, 2);

    let mut journal = BoardJournal::new();
    let open_bytes = enc(
        t_id,
        r1,
        vec![],
        "orch",
        thread_open("alpha", "approve?", vec!["georg", "anna"]),
    );
    let georg_reply = enc(
        ans_id,
        r2,
        vec![t_id],
        "georg",
        BoardOp::MessageAdd {
            thread_uid: t_id,
            body: "approved".to_owned(),
            reply_to: None,
            await_delta: MessageAwaitDelta {
                await_answer: Some(AwaitAnswerKind::Explicit),
                await_add: Vec::new(),
                await_clear: ClearAwaiting::Keep,
            },
        },
    );
    journal.add_segment(&open_bytes, r1, "r1");
    journal.add_segment(&georg_reply, r2, "r2");
    let proj = journal.replay();

    // `anna` still has an actionable explicit tag; `orch`'s auto return is deferred while anna is pending!
    let anna_delta = plan_reply_await_delta(
        &proj,
        t_id,
        "anna",
        ReplyAwaitMode::Default,
        &["carol".to_owned()],
    )
    .unwrap();
    assert_eq!(anna_delta.await_answer, Some(AwaitAnswerKind::Explicit));
    assert_eq!(anna_delta.await_add, vec!["carol".to_owned()]);

    // `orch` has deferred Auto tag, so replying does NOT discharge it!
    let orch_delta =
        plan_reply_await_delta(&proj, t_id, "orch", ReplyAwaitMode::Default, &[]).unwrap();
    assert_eq!(orch_delta.await_answer, None);

    // Standalone `ask`: `anna` has active explicit tag from `orch` (kept + added for bob),
    // while `georg` already answered (omitted from await_replace so prior tags clear, added in await_add).
    let ask_delta =
        plan_ask_await_delta(&proj, t_id, "bob", &["anna".to_owned(), "georg".to_owned()]).unwrap();
    assert_eq!(ask_delta.await_replace, Some(vec!["anna".to_owned()]));
    assert_eq!(
        ask_delta.await_add,
        vec!["anna".to_owned(), "georg".to_owned()]
    );

    // When only the caller (`orch`) holds an explicit tag for `anna` (no other requester),
    // `ask` omits `anna` from `await_replace` and re-emits it in `await_add` so prior
    // suppressed/retracted asks by `orch` cannot resurrect on undo.
    let self_ask_delta = plan_ask_await_delta(&proj, t_id, "orch", &["anna".to_owned()]).unwrap();
    assert_eq!(self_ask_delta.await_replace, Some(Vec::new()));
    assert_eq!(self_ask_delta.await_add, vec!["anna".to_owned()]);

    // Exhausted unique-ID minter returning an existing ID fails explicitly instead of colliding.
    let exhausted = build_board_event_batch(
        &proj,
        r1,
        &ActorMeta::named("orch"),
        thread_open("alpha", "dup", vec![]),
        || t_id,
    );
    assert!(matches!(exhausted, Err(Error::Validation(_))));

    // Resolving an open thread emits ThreadStatus; reopening an already open thread is a NoOp.
    assert!(
        plan_thread_status(&proj, t_id, ThreadStatus::Open, None)
            .unwrap()
            .is_none()
    );
    assert!(
        plan_thread_status(&proj, t_id, ThreadStatus::Resolved, Some("done".to_owned()))
            .unwrap()
            .is_some()
    );

    // Retracting root blocks reply/ask/status helpers.
    let retract_id = minted_id(1_700_000_000_020, 3);
    let retract_bytes = enc(
        retract_id,
        r1,
        vec![ans_id],
        "orch",
        BoardOp::MessageRetract {
            message_uid: t_id,
            state: RetractState::Retracted,
            reason: None,
        },
    );
    journal.add_segment(&retract_bytes, r1, "r1b");
    let retracted_proj = journal.replay();
    assert!(
        plan_reply_await_delta(&retracted_proj, t_id, "anna", ReplyAwaitMode::Default, &[])
            .is_err()
    );
    assert!(plan_thread_status(&retracted_proj, t_id, ThreadStatus::Resolved, None).is_err());
}

#[test]
fn ordinary_size_compaction_checkpoint_uses_bounded_actor_metadata() {
    let own = rep(0xaaaa_0001);
    let mut journal = BoardJournal::new();
    let mut heads = Vec::new();
    for idx in 1..=4u64 {
        let r = rep(0x4000_0000 + idx as u32);
        let id = minted_id(1_700_000_000_000 + idx, idx);
        heads.push(id);
        let bytes = enc(id, r, vec![], "bob", thread_open("alpha", "head", vec![]));
        journal.add_segment(&bytes, r, "f");
    }
    let proj = journal.replay();
    let big_actor = ActorMeta {
        name: "alice".to_owned(),
        agent: None,
        thread: None,
        project: Some("p".repeat(261_840)),
    };
    assert!(matches!(
        encode_board_event(&BoardEvent {
            id: minted_id(1_700_000_100_000, 1),
            replica: own,
            deps: heads,
            actor: big_actor.clone(),
            op: BoardOp::Checkpoint,
        }),
        Err(EncodeError::LineTooLarge { .. })
    ));

    let mut seq = 50_000u64;
    let batch = build_board_event_batch(
        &proj,
        own,
        &big_actor,
        thread_open("alpha", "x", vec![]),
        || {
            seq += 1;
            minted_id(1_700_000_200_000, seq)
        },
    )
    .unwrap();
    assert_eq!(batch.checkpoints.len(), 1);
    assert_eq!(batch.lines.len(), 2);

    let cp_val = json::parse(&batch.lines[0]).unwrap();
    let cp_actor = cp_val
        .value
        .as_object()
        .unwrap()
        .get("actor")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(cp_actor.get("name").and_then(|v| v.as_str()), Some("alice"));
    assert!(!cp_actor.contains_key("project"));

    let dom_val = json::parse(&batch.lines[1]).unwrap();
    let dom_actor = dom_val
        .value
        .as_object()
        .unwrap()
        .get("actor")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        dom_actor.get("name").and_then(|v| v.as_str()),
        Some("alice")
    );
    assert_eq!(
        dom_actor.get("project").and_then(|v| v.as_str()),
        big_actor.project.as_deref()
    );
}
