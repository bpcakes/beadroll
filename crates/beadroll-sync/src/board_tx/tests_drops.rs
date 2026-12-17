use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, encode_board_event,
};
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{
    BoardStore, ForceMode, LockState, append_board_events_locked, load_board_projection_locked,
    uuid7,
};

use super::{BoardStateValidator, BoardWriteMode, emit_board_event, rekey_board};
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
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let proj = load_board_projection_locked(&ws_lock).unwrap();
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
