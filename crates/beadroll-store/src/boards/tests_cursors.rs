use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use beadroll_core::board::{
    ActorMeta, BoardCaller, BoardEvent, BoardOp, DEFAULT_BOARD_REF, InboxLimit, InboxOptions,
    ThreadStatus, encode_board_event, plan_board_inbox,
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
    commit_board_inbox_delivery_locked(&lock, &proj, &sess_a, &ro, &plan_a.deltas["team"], base_ms)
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
            limit: InboxLimit::from_cli(1),
            body_budget_bytes: 32 * 1024,
        },
    );
    assert_eq!(plan_h.items.len(), 1);
    commit_board_inbox_delivery_locked(
        &lock,
        &proj,
        &handle_caller,
        &cur_h,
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

#[test]
fn first_ever_commit_preserves_plan_time_baseline_across_concurrent_offline_post_and_resolve() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_board_store(&tmp);
    let base_ms = 100 * DAY_MS;
    let (t1, t2) = append_two_threads(&store, base_ms);
    let proj_at_plan = load_board_projection_readonly(&store).unwrap();
    let georg = BoardCaller::by_handle("georg").unwrap();

    // First-ever load creates an in-memory seed cursor without writing to disk.
    let seed = load_board_cursor_readonly(&store, &proj_at_plan, &georg, base_ms).unwrap();
    let plan = plan_board_inbox(
        "team",
        &proj_at_plan,
        &seed,
        &georg,
        None,
        InboxOptions {
            limit: InboxLimit::from_cli(1),
            body_budget_bytes: 32 * 1024,
        },
    );
    assert_eq!(
        plan.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![t1]
    );

    // Before commit: (1) a 2-day-old offline post from another replica syncs in, and
    // (2) unrendered thread t2 is resolved concurrently.
    let r2 = ReplicaId::parse("bbbbbbbb").unwrap();
    let offline_old = id_at(base_ms - 2 * DAY_MS, 9);
    let resolve_t2 = id_at(base_ms - 1_000, 10);
    append_board_event(
        &store,
        &BoardEvent {
            id: offline_old,
            replica: r2,
            deps: vec![],
            actor: ActorMeta::named("carol"),
            op: BoardOp::ThreadOpen {
                channel: "ops".to_owned(),
                body: "late offline post".to_owned(),
                kind: "fyi".to_owned(),
                awaiting: vec![],
            },
        },
    );
    append_board_event(
        &store,
        &BoardEvent {
            id: resolve_t2,
            replica: r2,
            deps: vec![t2],
            actor: ActorMeta::named("bob"),
            op: BoardOp::ThreadStatus {
                thread_uid: t2,
                status: ThreadStatus::Resolved,
                reason: None,
            },
        },
    );

    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let fresh_proj = load_board_projection_locked(&lock).unwrap();
    let committed = commit_board_inbox_delivery_locked(
        &lock,
        &fresh_proj,
        &georg,
        &seed,
        &plan.deltas["team"],
        base_ms,
    )
    .unwrap();
    // Preserving the plan-time seed prevents both offline_old and t2 from being swallowed.
    let next = plan_board_inbox(
        "team",
        &fresh_proj,
        &committed,
        &georg,
        None,
        InboxOptions::default(),
    );
    let next_ids: Vec<EventId> = next.items.iter().map(|i| i.event_id).collect();
    assert!(next_ids.contains(&offline_old), "{next_ids:?}");
    assert!(next_ids.contains(&t2), "{next_ids:?}");
}

#[test]
fn automatic_session_cursor_pruning_throttles_to_once_per_day() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_board_store(&tmp);
    let base_ms = 100 * DAY_MS;
    let (_t1, _t2) = append_two_threads(&store, base_ms);
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let proj = load_board_projection_locked(&lock).unwrap();

    let georg = BoardCaller::by_handle("georg").unwrap();
    let sess_stale_1 = BoardCaller::by_session("claude", "old-1", "claude-beadroll").unwrap();
    let sess_stale_2 = BoardCaller::by_session("claude", "old-2", "claude-beadroll").unwrap();
    save_board_cursor_locked(
        &lock,
        &beadroll_core::board::BoardCursor::empty(&sess_stale_1, base_ms),
    )
    .unwrap();

    // Commit at day +31 triggers the first automatic prune -> removes old-1 and stamps .last-prune.
    let day31 = base_ms + SESSION_CURSOR_MAX_AGE_MS + DAY_MS;
    let seed = load_board_cursor_locked(&lock, &proj, &georg, day31).unwrap();
    let delta = beadroll_core::board::BoardInboxDelta::default();
    commit_board_inbox_delivery_locked(&lock, &proj, &georg, &seed, &delta, day31).unwrap();
    assert!(
        !cursors_dir(&store)
            .join(cursor_file_name(&sess_stale_1))
            .exists()
    );

    // Plant another stale session cursor and commit 1 hour later: throttled, so old-2 stays.
    save_board_cursor_locked(
        &lock,
        &beadroll_core::board::BoardCursor::empty(&sess_stale_2, base_ms),
    )
    .unwrap();
    let plus_1h = day31 + 3_600_000;
    commit_board_inbox_delivery_locked(&lock, &proj, &georg, &seed, &delta, plus_1h).unwrap();
    assert!(
        cursors_dir(&store)
            .join(cursor_file_name(&sess_stale_2))
            .exists()
    );

    // Commit 24 hours later -> throttle elapsed, old-2 is now pruned automatically.
    let plus_24h = day31 + DAY_MS;
    commit_board_inbox_delivery_locked(&lock, &proj, &georg, &seed, &delta, plus_24h).unwrap();
    assert!(
        !cursors_dir(&store)
            .join(cursor_file_name(&sess_stale_2))
            .exists()
    );

    // Non-canonical JSON filename (backup.json) MUST NOT be deleted by pruning, and a future-dated
    // .last-prune stamp MUST NOT suppress pruning after clock rollback.
    let backup = cursors_dir(&store).join("backup.json");
    let stale_bytes = beadroll_core::board::BoardCursor::empty(&sess_stale_1, base_ms)
        .encode()
        .unwrap();
    std::fs::write(&backup, stale_bytes).unwrap();
    save_board_cursor_locked(
        &lock,
        &beadroll_core::board::BoardCursor::empty(&sess_stale_2, base_ms),
    )
    .unwrap();
    let future_stamp = (plus_24h + 365 * DAY_MS).to_string();
    std::fs::write(cursors_dir(&store).join(".last-prune"), future_stamp).unwrap();
    let dead_pid = crate::fs::abandoned::testing::ended(crate::fs::abandoned::testing::process());
    let dead_tmp = cursors_dir(&store).join(format!(".deadbeefdeadbeef.json.{dead_pid}-1.tmp"));
    let live_tmp = cursors_dir(&store).join(format!(
        ".deadbeefdeadbeef.json.{}-1.tmp",
        std::process::id()
    ));
    let unrelated = cursors_dir(&store).join(format!(".backup.json.{dead_pid}-1.tmp"));
    std::fs::write(&unrelated, b"untouched").unwrap();
    std::fs::write(&dead_tmp, b"partial").unwrap();
    std::fs::write(&live_tmp, b"active").unwrap();
    commit_board_inbox_delivery_locked(&lock, &proj, &georg, &seed, &delta, plus_24h).unwrap();
    assert!(backup.exists(), "unrelated JSON file must never be pruned");
    assert!(
        !cursors_dir(&store)
            .join(cursor_file_name(&sess_stale_2))
            .exists(),
        "future-dated .last-prune must be treated as stale"
    );
    assert!(!dead_tmp.exists(), "abandoned dead-pid temp must be swept");
    assert!(live_tmp.exists(), "live-pid temp must not be swept");
    assert!(unrelated.exists(), "unknown targets must not be swept");
}

#[test]
fn empty_delta_commit_persists_seeded_baseline_for_unrendered_board() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_board_store(&tmp);
    let t0 = 100 * DAY_MS;
    let (t1, _t2) = append_two_threads(&store, t0);
    let proj = load_board_projection_readonly(&store).unwrap();
    let georg = BoardCaller::by_handle("georg").unwrap();

    // Multi-board plan where "team" gets an empty delta (e.g. another board filled --limit),
    // yet plan.deltas still contains "team" so committing it persists the t0 creation baseline.
    let seed = load_board_cursor_readonly(&store, &proj, &georg, t0).unwrap();
    let plan = beadroll_core::board::plan_multi_board_inbox(
        &[beadroll_core::board::BoardInboxInput {
            board_alias: "team",
            projection: &proj,
            cursor: &seed,
            caller: &georg,
        }],
        None,
        InboxOptions::default(),
    );
    assert!(plan.deltas.contains_key("team"));

    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let empty_delta = beadroll_core::board::BoardInboxDelta::default();
    commit_board_inbox_delivery_locked(&lock, &proj, &georg, &seed, &empty_delta, t0).unwrap();

    // Two days later, t1 (from t0 - 1h) MUST still be unseen instead of re-seeded into baseline!
    let t0_plus_2d = t0 + 2 * DAY_MS;
    let reloaded = load_board_cursor_locked(&lock, &proj, &georg, t0_plus_2d).unwrap();
    let later = plan_board_inbox(
        "team",
        &proj,
        &reloaded,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(later.items.iter().any(|i| i.event_id == t1));
}

#[test]
fn cursor_directory_rolls_back_a_failed_creation_and_repairs_existing_permissions() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("cursors");
    let faults = crate::testing::failpoints("dir-flush:cursors@always=errno(EIO)");
    let open = || super::io::open_or_create_private_subdir_nofollow(tmp.path(), "cursors", &faults);
    assert!(matches!(open(), Err(Error::Io(_))));
    assert!(!dir.exists());
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_fd, opened) = open().unwrap();
    assert_eq!(opened, dir);
    assert_eq!(
        std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(faults.hits("dir-flush:cursors"), 1);
}
