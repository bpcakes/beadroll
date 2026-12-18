use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, DEFAULT_BOARD_REF, encode_board_event};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_test_support::{Gate, wait_until};
use rustix::fs::AtFlags;

use super::tests::{install_board, test_settings_with_failpoints};
use super::*;
use crate::settings::Settings;

fn id_at(ms: u64, seq: u16) -> EventId {
    let raw: u128 = (u128::from(ms) << 80)
        | (0x7u128 << 76)
        | (u128::from(seq & 0x0fff) << 64)
        | (0b10u128 << 62)
        | u128::from(seq.wrapping_add(1));
    EventId::from_u128(raw)
}

fn setup_store(
    tmp: &tempfile::TempDir,
    build: Option<&str>,
    failpoints: Option<&str>,
) -> (Arc<Settings>, BoardStore) {
    let base = test_settings_with_failpoints(tmp.path(), failpoints);
    let mut owned = (*base).clone();
    owned.build = build.map(str::to_owned);
    let settings = Arc::new(owned);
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

fn write_segment(store: &BoardStore, replica: ReplicaId, name: &str, bytes: &[u8]) {
    let seg_dir = store.workspace().events_dir.join(replica.as_str());
    std::fs::create_dir_all(&seg_dir).unwrap();
    std::fs::write(seg_dir.join(name), bytes).unwrap();
}

#[test]
fn board_projection_cache_hits_writes_without_fsync_and_validates_same_tick_content_sum() {
    let tmp = tempfile::tempdir().unwrap();
    let (settings, store) = setup_store(
        &tmp,
        Some("build-v1"),
        Some("atomic-flushed:board-projection@always=sleep(0);journal.before-read@always=sleep(0)"),
    );
    let r = ReplicaId::parse("aaaaaaaa").unwrap();
    let t1 = id_at(10_000, 1);
    let ev1 = BoardEvent {
        id: t1,
        replica: r,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: "first".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec![],
        },
    };
    let line1 = encode_board_event(&ev1).unwrap();
    write_segment(&store, r, "000001.jsonl", &line1);

    // Backdate segment mtime so the cache file written next is strictly newer (settled).
    let seg_path = store
        .workspace()
        .events_dir
        .join(r.as_str())
        .join("000001.jsonl");
    let past = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
    };
    rustix::fs::utimensat(rustix::fs::CWD, &seg_path, &past, AtFlags::empty()).unwrap();

    // 1. Readonly path replays without creating board-projection or temp files.
    let ro = load_board_projection_readonly(&store).unwrap();
    assert_eq!(ro.threads().len(), 1);
    assert!(!board_projection_path(&store).exists());
    assert_eq!(settings.failpoints.hits("journal.before-read"), 1);

    // 2. Locked load replays and writes 0600 board-projection WITHOUT fsync.
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let locked = load_board_projection_locked(&lock).unwrap();
    assert_eq!(locked, ro);
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);
    assert!(board_projection_path(&store).exists());
    assert_eq!(
        std::fs::metadata(board_projection_path(&store))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        settings.failpoints.hits("atomic-flushed:board-projection"),
        0
    );

    // 3. Subsequent readonly and locked loads HIT the cache (zero journal reads!).
    let ro_hit = load_board_projection_readonly(&store).unwrap();
    assert_eq!(ro_hit, ro);
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);
    let locked_hit = load_board_projection_locked(&lock).unwrap();
    assert_eq!(locked_hit, ro);
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);
}

#[test]
fn board_projection_unsettled_cache_runs_content_sum_while_settled_trusts_file_key() {
    let tmp = tempfile::tempdir().unwrap();
    let (settings, store) = setup_store(
        &tmp,
        Some("build-v1"),
        Some("journal.before-read@always=sleep(0)"),
    );
    let r = ReplicaId::parse("aaaaaaaa").unwrap();
    let t1 = id_at(12_000, 1);
    let line1 = encode_board_event(&BoardEvent {
        id: t1,
        replica: r,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: "first".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap();
    write_segment(&store, r, "000001.jsonl", &line1);
    let seg_path = store
        .workspace()
        .events_dir
        .join(r.as_str())
        .join("000001.jsonl");
    let past = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
    };
    rustix::fs::utimensat(rustix::fs::CWD, &seg_path, &past, AtFlags::empty()).unwrap();
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let locked = load_board_projection_locked(&lock).unwrap();
    assert_eq!(settings.failpoints.hits("journal.before-read"), 1);

    // Construct a cache whose FileKey is IDENTICAL to the untouched segment on disk but whose
    // stored ContentSum is deliberately wrong: settled cache (mtime > seg) hits by FileKey, while
    // unsettled same-tick cache (mtime == seg) runs ContentSum and catches the mismatch!
    let key = crate::memo::FileKey::of(&seg_path).unwrap();
    let bad_sum = beadroll_core::projection::sum(b"definitely-wrong-content");
    let forged = super::projection::encode_forged_cache_for_test(
        "build-v1",
        &format!("{}/000001.jsonl", r.as_str()),
        key,
        bad_sum,
        &locked,
    );
    std::fs::write(board_projection_path(&store), &forged).unwrap();
    rustix::fs::utimensat(
        rustix::fs::CWD,
        board_projection_path(&store),
        &past,
        AtFlags::empty(),
    )
    .unwrap();
    let replayed = load_board_projection_readonly(&store).unwrap();
    assert_eq!(replayed.message(t1).unwrap().body, "first");
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);

    let seg_meta = std::fs::metadata(&seg_path).unwrap();
    let settled_sec = std::os::unix::fs::MetadataExt::ctime(&seg_meta)
        .max(std::os::unix::fs::MetadataExt::mtime(&seg_meta))
        + 10;
    let newer = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: settled_sec,
            tv_nsec: 0,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: settled_sec,
            tv_nsec: 0,
        },
    };
    rustix::fs::utimensat(
        rustix::fs::CWD,
        board_projection_path(&store),
        &newer,
        AtFlags::empty(),
    )
    .unwrap();
    let hit_settled = load_board_projection_readonly(&store).unwrap();
    assert_eq!(hit_settled.message(t1).unwrap().body, "first");
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);
}

#[test]
fn board_projection_recovers_from_corrupt_cache_and_invalidates_valid_cache_on_build_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let (settings_v1, store_v1) = setup_store(
        &tmp,
        Some("build-v1"),
        Some("journal.before-read@always=sleep(0)"),
    );
    let r = ReplicaId::parse("aaaaaaaa").unwrap();
    let t1 = id_at(15_000, 1);
    let line1 = encode_board_event(&BoardEvent {
        id: t1,
        replica: r,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: "hello".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap();
    write_segment(&store_v1, r, "000001.jsonl", &line1);

    // Seed a VALID build-v1 cache and confirm build-v1 hits it cleanly.
    let seg_path = store_v1
        .workspace()
        .events_dir
        .join(r.as_str())
        .join("000001.jsonl");
    let past = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
    };
    rustix::fs::utimensat(rustix::fs::CWD, &seg_path, &past, AtFlags::empty()).unwrap();
    {
        let lock_v1 = store_v1.lock_ws(Deadline::Never, None).unwrap();
        let _ = load_board_projection_locked(&lock_v1).unwrap();
        assert_eq!(settings_v1.failpoints.hits("journal.before-read"), 1);
        let _ = load_board_projection_locked(&lock_v1).unwrap();
        assert_eq!(settings_v1.failpoints.hits("journal.before-read"), 1);
    }

    // Starting from that VALID build-v1 cache, build-v2 MUST miss and replay from the journal.
    let base_v2 =
        test_settings_with_failpoints(tmp.path(), Some("journal.before-read@always=sleep(0)"));
    let mut owned_v2 = (*base_v2).clone();
    owned_v2.build = Some("build-v2".to_owned());
    let settings_v2 = Arc::new(owned_v2);
    let store_v2 = BoardStore::open(
        Arc::clone(&settings_v2),
        store_v1.dir_name(),
        &store_v1.initial_binding().generation,
    )
    .unwrap();
    {
        let lock_v2 = store_v2.lock_ws(Deadline::Never, None).unwrap();
        let rebuilt = load_board_projection_locked(&lock_v2).unwrap();
        assert_eq!(rebuilt.message(t1).unwrap().body, "hello");
        assert_eq!(settings_v2.failpoints.hits("journal.before-read"), 1);
        // Once rebuilt for build-v2, subsequent build-v2 loads hit the cache!
        let hit_v2 = load_board_projection_locked(&lock_v2).unwrap();
        assert_eq!(hit_v2.message(t1).unwrap().body, "hello");
        assert_eq!(settings_v2.failpoints.hits("journal.before-read"), 1);
    }

    // Independent corrupt-cache fallback: readonly falls back without overwriting the corrupt file.
    std::fs::write(board_projection_path(&store_v2), b"corrupt cache bytes").unwrap();
    let recovered = load_board_projection_readonly(&store_v2).unwrap();
    assert_eq!(recovered.message(t1).unwrap().body, "hello");
    assert_eq!(settings_v2.failpoints.hits("journal.before-read"), 2);
    assert_eq!(
        std::fs::read(board_projection_path(&store_v2)).unwrap(),
        b"corrupt cache bytes"
    );
}

#[test]
fn board_projection_strips_torn_tail_and_rejects_symlink_segments() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_store(&tmp, Some("build-v1"), None);
    let r = ReplicaId::parse("aaaaaaaa").unwrap();
    let t1 = id_at(20_000, 1);
    let mut data = encode_board_event(&BoardEvent {
        id: t1,
        replica: r,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: "clean".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap();
    data.extend_from_slice(br#"{"v":2,"truncated":true"#);
    write_segment(&store, r, "000001.jsonl", &data);

    // Torn tail is stripped on replay and NOT cached until repaired.
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let proj = load_board_projection_locked(&lock).unwrap();
    assert_eq!(proj.threads().len(), 1);
    assert!(proj.diagnostics().is_empty());
    assert!(!board_projection_path(&store).exists());

    // Symlink segment file is rejected.
    let outside = tmp.path().join("outside.jsonl");
    std::fs::write(&outside, b"").unwrap();
    let seg_dir = store.workspace().events_dir.join(r.as_str());
    std::os::unix::fs::symlink(&outside, seg_dir.join("000002.jsonl")).unwrap();
    assert!(load_board_projection_readonly(&store).is_err());
    std::fs::remove_file(seg_dir.join("000002.jsonl")).unwrap();

    // Symlink replica directory is also rejected consistently.
    let outside_dir = tmp.path().join("outside_replica");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, store.workspace().events_dir.join("bbbbbbbb"))
        .unwrap();
    assert!(load_board_projection_readonly(&store).is_err());
}

#[test]
fn board_projection_loads_many_replicas_with_bounded_file_descriptors() {
    let tmp = tempfile::tempdir().unwrap();
    let (_settings, store) = setup_store(&tmp, Some("build-v1"), None);
    // 300 distinct replicas exceeds macOS's default RLIMIT_NOFILE=256 if replica fds stay open.
    for i in 0..300u32 {
        let replica = ReplicaId::parse(&format!("{i:08x}")).unwrap();
        let tid = id_at(30_000 + u64::from(i), (i & 0x0fff) as u16);
        let line = encode_board_event(&BoardEvent {
            id: tid,
            replica,
            deps: vec![],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadOpen {
                channel: "general".to_owned(),
                body: format!("thread {i}"),
                kind: "fyi".to_owned(),
                awaiting: vec![],
            },
        })
        .unwrap();
        write_segment(&store, replica, "000001.jsonl", &line);
    }

    let open_fd_count = || -> usize {
        let dir = if std::path::Path::new("/proc/self/fd").is_dir() {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        std::fs::read_dir(dir).unwrap().count()
    };
    let fds_before = open_fd_count();
    let pinned = super::projection::pin_board_events(store.workspace()).unwrap();
    let fds_while_pinned = open_fd_count();
    // Holding O(num_replicas) FDs would raise open FDs by >= 300; O(1) keeps it tiny.
    assert!(
        fds_while_pinned.saturating_sub(fds_before) < 64,
        "pin_board_events leaked FDs: before={fds_before} while_pinned={fds_while_pinned}"
    );
    drop(pinned);

    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let loaded = load_board_projection_locked(&lock).unwrap();
    assert_eq!(loaded.threads().len(), 300);
    let cached = load_board_projection_readonly(&store).unwrap();
    assert_eq!(cached.threads().len(), 300);
}

fn open_line(id: EventId, replica: ReplicaId, body: &str) -> Vec<u8> {
    encode_board_event(&BoardEvent {
        id,
        replica,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: body.to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap()
}

#[test]
fn readonly_projection_retries_when_committed_rekey_or_segment_unlink_races() {
    let tmp = tempfile::tempdir().unwrap();
    let gate_rekey = Gate::from_path(tmp.path().join("ro-rekey-gate"));
    let fp_rekey = format!(
        "projection.before-readonly-attempt@nth(2)={}",
        gate_rekey.action()
    );
    let (_settings, store) = setup_store(&tmp, Some("build-v1"), Some(&fp_rekey));
    let rep = store.initial_binding().replica;
    let tid = id_at(40_000, 1);
    write_segment(&store, rep, "000001.jsonl", &open_line(tid, rep, "live"));

    // 1. Attempt 1 sees active `.rekey-<rep>`, backs off, and attempt 2 pauses at the gate while
    //    promotion removes `.rekey-<rep>`; readonly load must retry cleanly and succeed.
    let stage_dir = store.dir().join(rekey_stage_dir_name(rep));
    std::fs::create_dir(&stage_dir).unwrap();
    let ready_rekey = gate_rekey.ready();
    let go_rekey = tmp.path().join("ro-rekey-gate.go");
    let finisher = std::thread::spawn(move || {
        wait_until("readonly retry gate", Duration::from_secs(10), || {
            ready_rekey.exists()
        });
        std::fs::remove_dir(&stage_dir).unwrap();
        std::fs::write(&go_rekey, b"").unwrap();
    });
    let proj = load_board_projection_readonly(&store).unwrap();
    finisher.join().unwrap();
    assert_eq!(proj.threads().len(), 1);

    // 2. Concurrent segment unlink + binding epoch bump while paused at `journal.before-read`
    //    returns ENOENT on attempt 1; readonly load must detect the transition, retry, and load.
    let gate_read = Gate::from_path(tmp.path().join("ro-read-gate"));
    let fp_read = format!("journal.before-read@nth(1)={}", gate_read.action());
    let read_settings = test_settings_with_failpoints(tmp.path(), Some(&fp_read));
    let read_store = BoardStore::open(
        Arc::clone(&read_settings),
        store.dir_name(),
        &store.initial_binding().generation,
    )
    .unwrap();
    let seg_old = store
        .workspace()
        .events_dir
        .join(rep.as_str())
        .join("000001.jsonl");
    let new_rep = ReplicaId::parse("12345678").unwrap();
    let tid_new = id_at(40_001, 2);
    let line_new = open_line(tid_new, new_rep, "rekeyed");
    let ready_read = gate_read.ready();
    let go_read = tmp.path().join("ro-read-gate.go");
    let bg_store = BoardStore::open(
        test_settings_with_failpoints(tmp.path(), None),
        store.dir_name(),
        &store.initial_binding().generation,
    )
    .unwrap();
    let mutator = std::thread::spawn(move || {
        wait_until("journal.before-read gate", Duration::from_secs(10), || {
            ready_read.exists()
        });
        let mut tlock = bg_store.lock_transport(Deadline::Never, None).unwrap();
        let mut wlock = bg_store.lock_ws(Deadline::Never, None).unwrap();
        std::fs::remove_file(&seg_old).unwrap();
        write_segment(&bg_store, new_rep, "000001.jsonl", &line_new);
        let mut next = wlock.binding().clone();
        next.replica = new_rep;
        next.binding_epoch += 1;
        wlock.replace_binding(&mut tlock, next).unwrap();
        std::fs::write(&go_read, b"").unwrap();
    });
    let after = load_board_projection_readonly(&read_store).unwrap();
    mutator.join().unwrap();
    assert!(after.message(tid_new).is_some());
    assert!(after.message(tid).is_none());
}
