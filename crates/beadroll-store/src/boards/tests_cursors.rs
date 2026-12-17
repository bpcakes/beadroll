use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use beadroll_core::board::{
    ActorMeta, BoardCaller, BoardEvent, BoardOp, DEFAULT_BOARD_REF, InboxOptions,
    encode_board_event, plan_board_inbox,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::{Deadline, ObjectFormat};

use super::tests::{install_board, test_settings};
use super::*;
use crate::settings::Settings;

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

fn id_at(ms: u64, seq: u16) -> EventId {
    let raw: u128 = (u128::from(ms) << 80)
        | (0x7u128 << 76)
        | (u128::from(seq & 0x0fff) << 64)
        | (0b10u128 << 62)
        | u128::from(seq.wrapping_add(1));
    EventId::from_u128(raw)
}

fn setup_board_store(tmp: &tempfile::TempDir) -> (Arc<Settings>, BoardStore) {
    let settings = test_settings(tmp.path());
    let (_, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefault,
    );
    (settings, *store)
}

fn append_board_event(store: &BoardStore, ev: &BoardEvent) {
    let seg_dir = store.workspace().events_dir.join(ev.replica.as_str());
    std::fs::create_dir_all(&seg_dir).unwrap();
    let seg_path = seg_dir.join("000001.jsonl");
    let mut existing = std::fs::read(&seg_path).unwrap_or_default();
    existing.extend_from_slice(&encode_board_event(ev).unwrap());
    std::fs::write(&seg_path, existing).unwrap();
}

fn append_two_threads(store: &BoardStore, base_ms: u64) -> (EventId, EventId) {
    let r = ReplicaId::parse("aaaaaaaa").unwrap();
    let t1 = id_at(base_ms - 3_600_000, 1);
    let t2 = id_at(base_ms - 1_800_000, 2);
    for (id, deps, who, body) in [
        (t1, vec![], "alice", "thread one"),
        (t2, vec![t1], "bob", "thread two"),
    ] {
        append_board_event(
            store,
            &BoardEvent {
                id,
                replica: r,
                deps,
                actor: ActorMeta::named(who),
                op: BoardOp::ThreadOpen {
                    channel: "general".to_owned(),
                    body: body.to_owned(),
                    kind: "fyi".to_owned(),
                    awaiting: vec![],
                },
            },
        );
    }
    (t1, t2)
}

#[test]
fn session_cursor_seeds_strictly_from_handle_and_never_from_sibling_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_board_store(&tmp);
    let base_ms = 100 * DAY_MS;
    let (_t1, t2) = append_two_threads(&store, base_ms);

    let proj = load_board_projection_readonly(&store).unwrap();
    let handle_caller = BoardCaller::by_handle("claude-beadroll").unwrap();
    let sess_a = BoardCaller::by_session("claude", "sess-a", "claude-beadroll").unwrap();
    let sess_b = BoardCaller::by_session("claude", "sess-b", "claude-beadroll").unwrap();

    // Readonly load never writes any cursor files into cursors/.
    let ro = load_board_cursor_readonly(&store, &proj, &sess_a, base_ms).unwrap();
    assert!(
        crate::fs::dir_entries(&cursors_dir(&store))
            .unwrap()
            .is_empty()
    );
    assert!(ro.threads.is_empty());

    // Session A delivers BOTH t1 and t2 and persists its session cursor.
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let plan_a = plan_board_inbox("team", &proj, &ro, &sess_a, None, InboxOptions::default());
    assert_eq!(plan_a.items.len(), 2);
    commit_board_inbox_delivery_locked(&lock, &proj, &sess_a, &plan_a.deltas["team"], base_ms)
        .unwrap();

    // Verify 0700 dir and 0600 file permissions.
    assert_eq!(
        std::fs::metadata(cursors_dir(&store))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(cursors_dir(&store).join(cursor_file_name(&sess_a)))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Brand-new Session B MUST NOT seed from sibling Session A; with no handle: cursor it gets
    // a fresh baseline and sees both t1 and t2.
    let cur_b = load_board_cursor_locked(&lock, &proj, &sess_b, base_ms).unwrap();
    let plan_b = plan_board_inbox(
        "team",
        &proj,
        &cur_b,
        &sess_b,
        None,
        InboxOptions::default(),
    );
    assert_eq!(plan_b.items.len(), 2);

    // Now persist handle:claude-beadroll having seen ONLY t1 (limit = 1).
    let cur_h = load_board_cursor_locked(&lock, &proj, &handle_caller, base_ms).unwrap();
    let plan_h = plan_board_inbox(
        "team",
        &proj,
        &cur_h,
        &handle_caller,
        None,
        InboxOptions {
            limit: 1,
            body_budget_bytes: 32 * 1024,
        },
    );
    assert_eq!(plan_h.items.len(), 1);
    commit_board_inbox_delivery_locked(
        &lock,
        &proj,
        &handle_caller,
        &plan_h.deltas["team"],
        base_ms,
    )
    .unwrap();

    // Brand-new Session C seeds strictly from handle:claude-beadroll -> sees only t2!
    let sess_c = BoardCaller::by_session("claude", "sess-c", "claude-beadroll").unwrap();
    let cur_c = load_board_cursor_locked(&lock, &proj, &sess_c, base_ms).unwrap();
    let plan_c = plan_board_inbox(
        "team",
        &proj,
        &cur_c,
        &sess_c,
        None,
        InboxOptions::default(),
    );
    assert_eq!(
        plan_c.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![t2]
    );
}

#[test]
fn stale_session_cursors_prune_after_30_days_preserving_active_and_handle_cursors() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_board_store(&tmp);
    let base_ms = 100 * DAY_MS;

    let handle_caller = BoardCaller::by_handle("claude-beadroll").unwrap();
    let sess_old = BoardCaller::by_session("claude", "sess-old", "claude-beadroll").unwrap();
    let sess_fresh = BoardCaller::by_session("claude", "sess-fresh", "claude-beadroll").unwrap();
    let lock = store.lock_ws(Deadline::Never, None).unwrap();

    save_board_cursor_locked(
        &lock,
        &beadroll_core::board::BoardCursor::empty(&handle_caller, base_ms),
    )
    .unwrap();
    save_board_cursor_locked(
        &lock,
        &beadroll_core::board::BoardCursor::empty(&sess_old, base_ms),
    )
    .unwrap();
    save_board_cursor_locked(
        &lock,
        &beadroll_core::board::BoardCursor::empty(&sess_fresh, base_ms + SESSION_CURSOR_MAX_AGE_MS),
    )
    .unwrap();

    // At +30 days exact, sess-old is NOT pruned; at +30 days + 1 ms, ONLY sess-old is pruned.
    assert_eq!(
        prune_stale_session_cursors_locked(&lock, base_ms + SESSION_CURSOR_MAX_AGE_MS).unwrap(),
        0
    );
    assert!(
        cursors_dir(&store)
            .join(cursor_file_name(&sess_old))
            .exists()
    );

    let pruned =
        prune_stale_session_cursors_locked(&lock, base_ms + SESSION_CURSOR_MAX_AGE_MS + 1).unwrap();
    assert_eq!(pruned, 1);
    assert!(
        !cursors_dir(&store)
            .join(cursor_file_name(&sess_old))
            .exists()
    );
    assert!(
        cursors_dir(&store)
            .join(cursor_file_name(&sess_fresh))
            .exists()
    );
    assert!(
        cursors_dir(&store)
            .join(cursor_file_name(&handle_caller))
            .exists()
    );
}

#[test]
fn cursor_store_rejects_symlink_dir_and_corrupt_cursor_json() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_board_store(&tmp);
    let proj = load_board_projection_readonly(&store).unwrap();
    let georg = BoardCaller::by_handle("georg").unwrap();

    // Corrupt cursor JSON surfaces a Config error instead of silently losing state.
    let dir = cursors_dir(&store);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(cursor_file_name(&georg)), b"{not json").unwrap();
    let err = load_board_cursor_readonly(&store, &proj, &georg, 10 * DAY_MS).unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err:?}");

    // Symlink cursors/ directory is rejected on both read and write.
    std::fs::remove_dir_all(&dir).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    assert!(load_board_cursor_readonly(&store, &proj, &georg, 10 * DAY_MS).is_err());
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let empty = beadroll_core::board::BoardCursor::empty(&georg, 10 * DAY_MS);
    assert!(save_board_cursor_locked(&lock, &empty).is_err());
}
