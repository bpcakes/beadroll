use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use beadroll_core::board::{
    ActorMeta, BoardCaller, BoardCursor, BoardEvent, BoardInboxDelta, BoardJournal, BoardOp,
    DEFAULT_THREAD_KIND, encode_board_event,
};
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{
    BoardStore, ForceMode, LockState, append_board_events_locked, layout,
    load_board_projection_locked_into, uuid7,
};
use beadroll_test_support::{Gate, wait_until};

use super::{
    BoardStateValidator, BoardWriteMode, commit_board_inbox, emit_board_event, rekey_board,
};
use crate::Error;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, detached_settings, init_remote, init_sha1_checkout,
};
use crate::board_sync::{exchange_board, init_board, pull_board};
use crate::tx::{DropProbe, with_board_lock_deferred};

struct BoardObservation {
    lock: PathBuf,
    projection_states: Arc<Mutex<Vec<LockState>>>,
    journal_states: Arc<Mutex<Vec<LockState>>>,
}

thread_local! {
    static BOARD_OBSERVATION: RefCell<Option<BoardObservation>> = const { RefCell::new(None) };
}

pub(crate) fn board_drop_probe(store: &BoardStore) -> Option<DropProbe> {
    BOARD_OBSERVATION.with_borrow(|slot| {
        slot.as_ref()
            .filter(|obs| obs.lock == store.dir().join("lock"))
            .map(|obs| DropProbe::new(obs.lock.clone(), Arc::clone(&obs.projection_states)))
    })
}

pub(crate) fn board_journal_drop_probe(store: &BoardStore) -> Option<DropProbe> {
    BOARD_OBSERVATION.with_borrow(|slot| {
        slot.as_ref()
            .filter(|obs| obs.lock == store.dir().join("lock"))
            .map(|obs| DropProbe::new(obs.lock.clone(), Arc::clone(&obs.journal_states)))
    })
}

struct Observing;

impl Drop for Observing {
    fn drop(&mut self) {
        BOARD_OBSERVATION.with_borrow_mut(|slot| *slot = None);
    }
}

pub(super) struct ObservedBoardDrops {
    pub(super) projections: Vec<LockState>,
    pub(super) journals: Vec<LockState>,
}

pub(super) fn observe_board_all<T>(
    store: &BoardStore,
    body: impl FnOnce() -> T,
) -> (T, ObservedBoardDrops) {
    let projection_states = Arc::new(Mutex::new(Vec::new()));
    let journal_states = Arc::new(Mutex::new(Vec::new()));
    BOARD_OBSERVATION.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "board drop observations must not nest");
        *slot = Some(BoardObservation {
            lock: store.dir().join("lock"),
            projection_states: Arc::clone(&projection_states),
            journal_states: Arc::clone(&journal_states),
        });
    });
    let _guard = Observing;
    let result = body();
    let projections = projection_states.lock().unwrap().clone();
    let journals = journal_states.lock().unwrap().clone();
    (
        result,
        ObservedBoardDrops {
            projections,
            journals,
        },
    )
}

pub(super) fn observe_board<T>(
    store: &BoardStore,
    body: impl FnOnce() -> T,
) -> (T, Vec<LockState>) {
    let (result, drops) = observe_board_all(store, body);
    assert!(
        drops.journals.iter().all(|s| *s == LockState::Unlocked),
        "board journal dropped under ws.lock: {:?}",
        drops.journals
    );
    (result, drops.projections)
}

fn setup_board(failpoints: Option<&str>) -> (TestDir, Box<BoardStore>) {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let settings = detached_settings(&home, &checkout, failpoints);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    (dir, init.store)
}

fn open_op(body: &str) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: "alpha".to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: Vec::new(),
    }
}

#[test]
fn board_drop_probe_detects_direct_projection_drop_inside_ws_lock() {
    let (_dir, store) = setup_board(None);
    let ((), states) = observe_board(&store, || {
        let mut journal = BoardJournal::new();
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let (proj, _) = load_board_projection_locked_into(&ws_lock, &mut journal).unwrap();
        let probe = board_drop_probe(&store).unwrap();
        drop(proj);
        drop(probe);
    });
    assert_eq!(states, [LockState::Locked]);
}

#[test]
fn deferred_board_lock_drops_projection_and_replay_journal_strictly_after_ws_lock_release() {
    let (_dir, store) = setup_board(None);
    let (res, drops) = observe_board_all(&store, || {
        with_board_lock_deferred(&store, Deadline::Never, None, |ws_lock, deferred| {
            let guard = deferred.board_projection_locked(ws_lock)?;
            drop(guard);
            Ok::<(), Error>(())
        })
    });
    res.unwrap();
    assert_eq!(drops.projections, [LockState::Unlocked]);
    assert_eq!(drops.journals, [LockState::Unlocked]);
}

#[test]
fn pull_and_exchange_with_state_validator_drop_board_projection_after_unlocking() {
    let (_dir, store) = setup_board(None);
    let actor = ActorMeta::named("alice");

    let (post, post_states) = observe_board(&store, || {
        emit_board_event(
            &store,
            &actor,
            BoardWriteMode::Online,
            Deadline::Never,
            |_, _| Ok((open_op("hello"), ())),
        )
    });
    post.unwrap();
    assert!(!post_states.is_empty());
    assert!(
        post_states.iter().all(|s| *s == LockState::Unlocked),
        "online emit dropped a projection under ws.lock: {post_states:?}"
    );

    let ((), pull_states) = observe_board(&store, || {
        let pulled = pull_board(&store, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
        assert_eq!(pulled.state.projection().threads().len(), 1);
    });
    assert_eq!(pull_states, [LockState::Unlocked]);

    let ((), ex_states) = observe_board(&store, || {
        let exchanged = exchange_board(
            &store,
            &mut BoardStateValidator::new(),
            None,
            Deadline::Never,
        )
        .unwrap();
        assert_eq!(exchanged.state.projection().threads().len(), 1);
    });
    assert_eq!(ex_states, [LockState::Unlocked]);
}

#[test]
fn failed_exchange_on_own_chain_break_and_failed_write_drop_projection_after_unlocking() {
    let (_dir, store) = setup_board(None);
    let actor = ActorMeta::named("alice");
    let first = emit_board_event(
        &store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("first"), ())),
    )
    .unwrap();

    // Failed build closure inside mutate_board must still drop projection after ws.lock release.
    let (build_err, build_states) = observe_board(&store, || {
        emit_board_event(
            &store,
            &actor,
            BoardWriteMode::Offline,
            Deadline::Never,
            |_, _| Err::<(BoardOp, ()), Error>(Error::Validation("rejected".to_owned())),
        )
    });
    assert!(matches!(build_err, Err(Error::Validation(_))));
    assert_eq!(build_states, [LockState::Unlocked]);

    // Append an own-replica event with empty deps (broken chain: does not reach `first.event_id`).
    let broken_id = uuid7(&store.workspace().settings.clock);
    assert_ne!(broken_id, first.event_id);
    let broken_line = encode_board_event(&BoardEvent {
        id: broken_id,
        replica: store.initial_binding().replica,
        deps: Vec::new(),
        actor: actor.clone(),
        op: open_op("broken chain"),
    })
    .unwrap();
    {
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        append_board_events_locked(&ws_lock, &[broken_line]).unwrap();
    }

    let (ex_err, ex_states) = observe_board(&store, || {
        exchange_board(
            &store,
            &mut BoardStateValidator::new(),
            None,
            Deadline::Never,
        )
    });
    assert!(matches!(ex_err, Err(ref f) if matches!(f.error, Error::JournalFork(_))));
    assert_eq!(ex_states, [LockState::Unlocked]);

    // Also test unplaced own predecessor (missing dependency) fails Exchange and drops outside lock.
    let (_dir2, store2) = setup_board(None);
    let missing_dep = EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_0099);
    let stranded_id = uuid7(&store2.workspace().settings.clock);
    let stranded_line = encode_board_event(&BoardEvent {
        id: stranded_id,
        replica: store2.initial_binding().replica,
        deps: vec![missing_dep],
        actor,
        op: open_op("stranded"),
    })
    .unwrap();
    {
        let ws_lock = store2.lock_ws(Deadline::Never, None).unwrap();
        append_board_events_locked(&ws_lock, &[stranded_line]).unwrap();
    }
    let (stranded_err, stranded_states) = observe_board(&store2, || {
        exchange_board(
            &store2,
            &mut BoardStateValidator::new(),
            None,
            Deadline::Never,
        )
    });
    assert!(matches!(stranded_err, Err(ref f) if matches!(f.error, Error::JournalFork(_))));
    assert_eq!(stranded_states, [LockState::Unlocked]);
}

#[test]
fn rekey_drops_surviving_and_refreshed_board_projections_after_unlocking() {
    let (_dir, store) = setup_board(None);
    let actor = ActorMeta::named("alice");
    emit_board_event(
        &store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("offline"), ())),
    )
    .unwrap();

    let (rekeyed, drops) = observe_board_all(&store, || {
        rekey_board(&store, ForceMode::Safe, Deadline::Never)
    });
    rekeyed.unwrap();
    assert!(!drops.projections.is_empty());
    assert!(!drops.journals.is_empty());
    assert!(
        drops.projections.iter().all(|s| *s == LockState::Unlocked),
        "rekey dropped a projection under ws.lock: {:?}",
        drops.projections
    );
    assert!(
        drops.journals.iter().all(|s| *s == LockState::Unlocked),
        "rekey dropped a board journal under ws.lock: {:?}",
        drops.journals
    );
}

#[test]
fn mid_replay_segment_read_error_still_drops_partial_board_journal_outside_ws_lock() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let rep_dir = init
        .store
        .dir()
        .join(layout::EVENTS)
        .join(init.store.initial_binding().replica.as_str());
    std::fs::create_dir_all(&rep_dir).unwrap();
    let id1 = uuid7(&init.store.workspace().settings.clock);
    let line1 = encode_board_event(&BoardEvent {
        id: id1,
        replica: init.store.initial_binding().replica,
        deps: Vec::new(),
        actor: ActorMeta::named("alice"),
        op: open_op("seg1"),
    })
    .unwrap();
    let seg2 = rep_dir.join("000002.jsonl");
    std::fs::write(rep_dir.join("000001.jsonl"), &line1).unwrap();
    std::fs::write(&seg2, b"{\"v\":2}\n").unwrap();

    // Pause right before reading segment #2 and unlink it so open fails AFTER segment #1 has
    // already been populated into `BoardJournal`: the partial journal MUST still drop Unlocked!
    let gate = Gate::from_path(dir.path().join("mid-read-gate"));
    let fp = format!("journal.before-read@nth(2)={}", gate.action());
    let gated_store = BoardStore::open(
        detached_settings(&home, &checkout, Some(&fp)),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();

    let gate_ready = gate.ready();
    let gate_go = dir.path().join("mid-read-gate.go");
    let seg2_bg = seg2;
    let remover = std::thread::spawn(move || {
        wait_until("mid-read gate", Duration::from_secs(10), || {
            gate_ready.exists()
        });
        std::fs::remove_file(&seg2_bg).unwrap();
        std::fs::write(&gate_go, b"").unwrap();
    });

    let (res, drops) = observe_board_all(&gated_store, || {
        with_board_lock_deferred(&gated_store, Deadline::Never, None, |ws_lock, deferred| {
            let _ = deferred.board_projection_locked(ws_lock)?;
            Ok::<(), Error>(())
        })
    });
    remover.join().unwrap();

    assert!(res.is_err(), "expected missing second segment read error");
    assert_eq!(drops.journals, [LockState::Unlocked]);
}

#[test]
fn commit_board_inbox_drops_projection_and_journal_outside_ws_lock_on_miss_and_error() {
    let (_dir, store) = setup_board(None);
    let actor = ActorMeta::named("alice");
    let emitted = emit_board_event(
        &store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("inbox item"), ())),
    )
    .unwrap();
    assert!(
        emitted
            .short_id
            .as_deref()
            .is_some_and(|s| s.starts_with("msg-"))
    );

    // Remove the projection cache to force a cold replay journal load under commit_board_inbox.
    let _ = std::fs::remove_file(beadroll_store::board_projection_path(&store));
    let caller = BoardCaller::by_handle("bob").unwrap();
    let seed = BoardCursor::empty(&caller, 1_765_000_000_000);
    let delta = BoardInboxDelta::default();

    let (ok_res, ok_drops) = observe_board_all(&store, || {
        commit_board_inbox(
            &store,
            &caller,
            &seed,
            &delta,
            1_765_000_000_500,
            Deadline::Never,
            None,
        )
    });
    assert_eq!(ok_res.unwrap().last_used_ms, 1_765_000_000_500);
    assert_eq!(ok_drops.projections, [LockState::Unlocked]);
    assert_eq!(ok_drops.journals, [LockState::Unlocked]);

    // Mismatched caller triggers an error inside commit_board_inbox_delivery_locked; both
    // BoardProjection and cold-loaded BoardJournal must still drop outside ws.lock.
    let _ = std::fs::remove_file(beadroll_store::board_projection_path(&store));
    let other_caller = BoardCaller::by_handle("carol").unwrap();
    let (err_res, err_drops) = observe_board_all(&store, || {
        commit_board_inbox(
            &store,
            &other_caller,
            &seed,
            &delta,
            1_765_000_001_000,
            Deadline::Never,
            None,
        )
    });
    assert!(err_res.is_err());
    assert_eq!(err_drops.projections, [LockState::Unlocked]);
    assert_eq!(err_drops.journals, [LockState::Unlocked]);
}
