use std::path::{Path, PathBuf};

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_BOARD_REF, DEFAULT_THREAD_KIND, encode_board_event,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::ObjectFormat;
use beadroll_store::{layout, uuid7_at_millis};
use beadroll_test_support::board::{rewrite_board_segments, run_remote_git};
use beadroll_test_support::{Json, Machine, parse_json, path_text};

use super::{make_bare_remote, read_all_threads_canonical, remote_ref_oid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RekeyFault {
    BeforeCommitCrash,
    AfterCommitCrash,
    AfterCommitError,
    AfterPromoteSegmentsCrash,
    BeforeCleanupCrash,
    AfterRetireStageCrash,
    MidCleanupCrash,
}

impl RekeyFault {
    const ALL: [Self; 7] = [
        Self::BeforeCommitCrash,
        Self::AfterCommitCrash,
        Self::AfterCommitError,
        Self::AfterPromoteSegmentsCrash,
        Self::BeforeCleanupCrash,
        Self::AfterRetireStageCrash,
        Self::MidCleanupCrash,
    ];

    const fn spec(self) -> &'static str {
        match self {
            Self::BeforeCommitCrash => "rekey.before-commit=exit(98)",
            Self::AfterCommitCrash => "rekey.after-commit=exit(98)",
            Self::AfterCommitError => "rekey.after-commit=error(IO)",
            Self::AfterPromoteSegmentsCrash => "rekey.after-promote-segments=exit(98)",
            Self::BeforeCleanupCrash => "rekey.before-cleanup=exit(98)",
            Self::AfterRetireStageCrash => "rekey.after-retire-stage=exit(98)",
            Self::MidCleanupCrash => "rekey.mid-cleanup=exit(98)",
        }
    }

    const fn commits_new_replica(self) -> bool {
        !matches!(self, Self::BeforeCommitCrash)
    }

    const fn retires_to_done_dir(self) -> bool {
        matches!(self, Self::AfterRetireStageCrash | Self::MidCleanupCrash)
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            std::fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

pub(super) fn read_binding_replica(store_dir: &Path) -> String {
    let text = std::fs::read_to_string(store_dir.join(layout::BOARD_BINDING)).unwrap();
    let doc = parse_json(&text).unwrap();
    doc["replica"].as_str().unwrap().to_owned()
}

pub(super) fn rekey_dir_names(store_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(store_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(layout::BOARD_REKEY_PREFIX))
        .collect();
    names.sort();
    names
}

pub(super) fn seg1_path(store_dir: &Path, replica: &str) -> PathBuf {
    store_dir
        .join(layout::EVENTS)
        .join(replica)
        .join("000001.jsonl")
}

pub(super) fn open_event_line(
    replica: &str,
    deps: Vec<EventId>,
    who: &str,
    ch: &str,
    body: &str,
) -> Vec<u8> {
    let rep = ReplicaId::parse(replica).unwrap();
    let id = uuid7_at_millis(1_770_000_000_000);
    encode_board_event(&BoardEvent {
        id,
        replica: rep,
        deps,
        actor: ActorMeta::named(who),
        op: BoardOp::ThreadOpen {
            channel: ch.to_owned(),
            body: body.to_owned(),
            kind: DEFAULT_THREAD_KIND.to_owned(),
            awaiting: Vec::new(),
        },
    })
    .unwrap()
}

fn assert_rekey_post_fault_state(
    fault: RekeyFault,
    run: &beadroll_test_support::Run,
    store_dir: &Path,
    old_replica: &str,
) {
    if fault == RekeyFault::AfterCommitError {
        run.assert_ok();
        let doc = parse_json(&run.stdout).unwrap();
        assert_eq!(doc["completion"].as_str(), Some("pending_recovery"));
        assert_eq!(doc["reemitted"].as_i64(), Some(2));
        assert!(parse_json(&run.stderr).is_ok(), "stderr={}", run.stderr);
    } else {
        run.assert_exit(98);
    }

    let current_replica = read_binding_replica(store_dir);
    let stage_dirs = rekey_dir_names(store_dir);
    assert!(
        !stage_dirs.is_empty(),
        "{fault:?} should leave a rekey staging/cleanup dir on disk"
    );
    if fault.commits_new_replica() {
        assert_ne!(current_replica, old_replica, "{fault:?}");
    } else {
        assert_eq!(current_replica, old_replica, "{fault:?}");
    }
    if fault.retires_to_done_dir() {
        assert!(
            stage_dirs
                .iter()
                .all(|name| name.starts_with(layout::BOARD_REKEY_CLEANUP_PREFIX)),
            "{fault:?}: expected .rekey-done-* dirs, got {stage_dirs:?}"
        );
    }
    if fault == RekeyFault::AfterPromoteSegmentsCrash {
        assert!(
            seg1_path(store_dir, &current_replica).is_file(),
            "promoted new replica segment must already exist"
        );
    }
}

fn assert_rekey_recovered(
    b: &Machine,
    cwd: &Path,
    store_dir: &Path,
    old_replica: &str,
    fault: RekeyFault,
) {
    if fault == RekeyFault::BeforeCommitCrash {
        // Subsequent command sweeps uncommitted .rekey-* without changing binding; clean rekey then commits.
        let post_sweep = b
            .cmd([
                "board",
                "post",
                "ops/recovery",
                "post after uncommitted crash",
                "--offline",
                "--as",
                "bob",
            ])
            .cwd(cwd)
            .expect_json();
        assert_eq!(post_sweep["publication"].as_str(), Some("unconfirmed"));
        assert!(rekey_dir_names(store_dir).is_empty());
        assert_eq!(read_binding_replica(store_dir), old_replica);

        let rekeyed = b
            .cmd(["board", "rekey", "--board", "team"])
            .cwd(cwd)
            .expect_json();
        assert_eq!(rekeyed["completion"].as_str(), Some("complete"));
        assert_eq!(rekeyed["reemitted"].as_i64(), Some(3));
    } else if matches!(
        fault,
        RekeyFault::AfterCommitCrash | RekeyFault::AfterPromoteSegmentsCrash
    ) {
        // An immediate offline write after post-commit crash finishes promotion under ws.lock.
        let post_after = b
            .cmd([
                "board",
                "post",
                "ops/recovery",
                "post after committed crash",
                "--offline",
                "--as",
                "bob",
            ])
            .cwd(cwd)
            .expect_json();
        assert_eq!(post_after["publication"].as_str(), Some("unconfirmed"));
        assert!(rekey_dir_names(store_dir).is_empty());
    }

    let synced = b
        .cmd(["board", "sync", "--board", "team"])
        .cwd(cwd)
        .expect_json();
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));
    assert!(rekey_dir_names(store_dir).is_empty());
    assert_ne!(read_binding_replica(store_dir), old_replica);

    let threads = read_all_threads_canonical(b, cwd);
    let bodies: Vec<String> = threads
        .iter()
        .flat_map(|(_, t)| {
            t["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["body"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut expected = vec![
        "shared root thread",
        "remote colliding event",
        "offline post after rejoin",
        "offline reply after rejoin",
    ];
    match fault {
        RekeyFault::BeforeCommitCrash => expected.push("post after uncommitted crash"),
        RekeyFault::AfterCommitCrash | RekeyFault::AfterPromoteSegmentsCrash => {
            expected.push("post after committed crash");
        }
        RekeyFault::AfterCommitError
        | RekeyFault::BeforeCleanupCrash
        | RekeyFault::AfterRetireStageCrash
        | RekeyFault::MidCleanupCrash => {}
    }
    for marker in expected {
        let count = bodies.iter().filter(|body| body.as_str() == marker).count();
        assert_eq!(
            count, 1,
            "{fault:?}: expected 1x {marker:?}, got {bodies:?}"
        );
    }
}

struct CollisionFixture {
    root: PathBuf,
    cwd: PathBuf,
    remote: PathBuf,
    a: Machine,
    b: Machine,
    store_dir_b: PathBuf,
    colliding_replica: String,
    fork_tip: String,
}

fn write_offline_and_inject_collision(
    b: &Machine,
    cwd: &Path,
    remote: &Path,
    a_seg: &Path,
    rep_a: &str,
    colliding_replica: &str,
    shared_uid: EventId,
) -> String {
    let off_post = b
        .cmd([
            "board",
            "post",
            "beta",
            "offline post after rejoin",
            "--offline",
            "--as",
            "bob",
        ])
        .cwd(cwd)
        .expect_json();
    let off_tid = off_post["id"].as_str().unwrap().to_owned();
    b.cmd([
        "board",
        "reply",
        off_tid.as_str(),
        "offline reply after rejoin",
        "--offline",
        "--as",
        "bob",
    ])
    .cwd(cwd)
    .expect_json();

    let a_bytes = std::fs::read(a_seg).unwrap();
    let remote_collision = open_event_line(
        colliding_replica,
        vec![shared_uid],
        "mallory",
        "ops",
        "remote colliding event",
    );
    rewrite_board_segments(
        remote,
        "test rewrite board replicas",
        &[
            (rep_a, &[&a_bytes]),
            (colliding_replica, &[&remote_collision]),
        ],
    );
    remote_ref_oid(remote)
}

fn setup_rejoined_collision(sandbox: &beadroll_test_support::Sandbox) -> CollisionFixture {
    let root = sandbox.root().join("board-rekey-crash-sweep");
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let remote = make_bare_remote(&root, "rekey-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let a = crate::this_build(sandbox, "rk-a");
    let b = crate::this_build(sandbox, "rk-b");

    let init_a = a
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", "team", "--handle", "alice",
        ])
        .cwd(&cwd)
        .expect_json();
    let rep_a = init_a["replica"].as_str().unwrap().to_owned();
    let dir_a = a
        .home()
        .join(layout::BOARDS)
        .join(init_a["dir"].as_str().unwrap());
    let shared = a
        .cmd([
            "board",
            "post",
            "alpha",
            "shared root thread",
            "--as",
            "alice",
        ])
        .cwd(&cwd)
        .expect_json();
    let shared_uid = EventId::parse(shared["uid"].as_str().unwrap()).unwrap();

    // `leave --forget` -> `join` creates a fresh ABA-free generation store directory.
    let join1 = b
        .cmd([
            "board", "join", remote_str, "--alias", "team", "--handle", "bob",
        ])
        .cwd(&cwd)
        .expect_json();
    let dir1 = join1["dir"].as_str().unwrap().to_owned();
    let forgot = b
        .cmd(["board", "leave", "team", "--forget"])
        .cwd(&cwd)
        .expect_json();
    assert_eq!(forgot["forgotten"], Json::Bool(true));
    assert!(!b.home().join(layout::BOARDS).join(&dir1).exists());

    let join2 = b
        .cmd([
            "board", "join", remote_str, "--alias", "team", "--handle", "bob",
        ])
        .cwd(&cwd)
        .expect_json();
    let dir2 = join2["dir"].as_str().unwrap().to_owned();
    let colliding_replica = join2["replica"].as_str().unwrap().to_owned();
    assert_ne!(dir2, dir1, "rejoin after forget must mint a new generation");
    let store_dir_b = b.home().join(layout::BOARDS).join(&dir2);

    let fork_tip = write_offline_and_inject_collision(
        &b,
        &cwd,
        &remote,
        &seg1_path(&dir_a, &rep_a),
        &rep_a,
        &colliding_replica,
        shared_uid,
    );

    CollisionFixture {
        root,
        cwd,
        remote,
        a,
        b,
        store_dir_b,
        colliding_replica,
        fork_tip,
    }
}

#[test]
fn leave_forget_rejoin_offline_collision_and_all_rekey_crash_failpoints_recover() {
    let sandbox = crate::sandbox();
    let fix = setup_rejoined_collision(&sandbox);

    fix.b
        .cmd(["board", "sync", "--board", "team"])
        .cwd(&fix.cwd)
        .run_json()
        .assert_exit(1)
        .assert_error_code("JOURNAL_FORK");

    let home_a_snap = fix.root.join("home-a-snap");
    let home_b_snap = fix.root.join("home-b-snap");
    copy_dir_recursive(fix.a.home(), &home_a_snap);
    copy_dir_recursive(fix.b.home(), &home_b_snap);

    for fault in RekeyFault::ALL {
        std::fs::remove_dir_all(fix.a.home()).unwrap();
        copy_dir_recursive(&home_a_snap, fix.a.home());
        std::fs::remove_dir_all(fix.b.home()).unwrap();
        copy_dir_recursive(&home_b_snap, fix.b.home());
        run_remote_git(
            &fix.remote,
            &["update-ref", DEFAULT_BOARD_REF, &fix.fork_tip],
            None,
        );

        let run = fix
            .b
            .cmd(["board", "rekey", "--board", "team"])
            .cwd(&fix.cwd)
            .failpoints(fault.spec())
            .run_json();
        assert_rekey_post_fault_state(fault, &run, &fix.store_dir_b, &fix.colliding_replica);
        assert_rekey_recovered(
            &fix.b,
            &fix.cwd,
            &fix.store_dir_b,
            &fix.colliding_replica,
            fault,
        );
        let peer_sync = fix
            .a
            .cmd(["board", "sync", "--board", "team"])
            .cwd(&fix.cwd)
            .expect_json();
        assert_eq!(
            peer_sync["publication"].as_str(),
            Some("confirmed"),
            "{fault:?}: peer sync failed: {peer_sync:?}"
        );
        assert_eq!(
            read_all_threads_canonical(&fix.a, &fix.cwd),
            read_all_threads_canonical(&fix.b, &fix.cwd),
            "{fault:?}: independent peer state diverged after recovery"
        );
    }
}
