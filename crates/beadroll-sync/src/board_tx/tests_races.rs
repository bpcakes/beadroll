use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{
    ActorMeta, BOARD_MAX_EVENT_BYTES, BoardEvent, BoardJournal, BoardOp, DEFAULT_THREAD_KIND,
    ThreadStatus, encode_board_event,
};
use beadroll_core::code::Code;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::{Cancel, Deadline, ObjectFormat};
use beadroll_store::{BoardStore, ForceMode, load_board_projection_readonly};
use beadroll_test_support::{Gate, wait_until};

use super::write::{is_pre_write_pull_fallback, publish_after_append_for_test};
use super::{
    BoardStateValidator, BoardTxPlan, BoardWriteMode, build_board_event_batch, emit_board_event,
    mutate_board, plan_thread_status, rekey_board,
};
use crate::Error;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, default_join_req, detached_settings, init_remote, init_sha1_checkout,
};
use crate::board_sync::{BoardPublication, init_board, join_board, pull_board};

fn open_op(body: &str) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: "alpha".to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: Vec::new(),
    }
}

#[test]
fn concurrent_rekey_between_append_and_exchange_never_returns_confirmed_for_old_id() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let settings = detached_settings(&home, &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let actor = ActorMeta::named("alice");

    // Step 1: Durably append event E on replica R1 (simulating append_under_ws_lock completing).
    let appended = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("concurrent write"), ())),
    )
    .unwrap();
    let old_id = appended.event_id;
    let old_binding = appended.binding;

    // Step 2: Before Exchange runs, another worker rekeys R1 -> R2, re-emitting E as E' and
    // archiving E from R1.
    let rekeyed = rekey_board(&init.store, ForceMode::Safe, Deadline::Never).unwrap();
    assert_ne!(rekeyed.new_replica, old_binding.replica);
    assert_eq!(rekeyed.reemitted.len(), 1);
    assert_eq!(rekeyed.reemitted[0].old_id, old_id);
    assert_ne!(rekeyed.reemitted[0].new_id, old_id);

    // Step 3: Writer A resumes Exchange after the concurrent rekey. Exchange succeeds on R2,
    // publishing E', but Writer A MUST NOT return `Confirmed` for vanished `old_id`.
    let outcome = publish_after_append_for_test(&init.store, old_id, old_binding, ());
    assert_eq!(outcome.event_id, Some(old_id));
    assert_eq!(outcome.publication, BoardPublication::Unknown);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.code == Code::SyncConflict && w.message.contains("concurrently rekeyed")),
        "expected concurrent rekey SyncConflict warning, got {:?}",
        outcome.warnings
    );
}

#[test]
fn interrupted_exchange_after_concurrent_rekey_downgrades_confirmed_to_unknown() {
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

    // Step 1: Durably append event E on replica R1 offline.
    let appended = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("concurrent write interrupted"), ())),
    )
    .unwrap();
    let old_id = appended.event_id;
    let old_binding = appended.binding;

    // Step 2: Concurrent worker rekeys R1 -> R2 (re-emitting E as E' on R2, NOT yet pushed).
    let rekeyed = rekey_board(&init.store, ForceMode::Safe, Deadline::Never).unwrap();
    assert_ne!(rekeyed.new_replica, old_binding.replica);

    // Step 3: Writer A resumes Exchange with a Cancel token triggered right at `push.after-ok`.
    // Exchange pushes R2's commit and then fails with `BoardExchangeFailure { publication: Confirmed }`
    // on cancellation; Writer A MUST downgrade Confirmed -> Unknown with SyncConflict warning!
    let gate = Gate::from_path(dir.path().join("push-gate"));
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut settings =
        (*detached_settings(&home, &checkout, Some(&gate.at("push.after-ok")))).clone();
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
    let gate_go = dir.path().join("push-gate.go");
    let cancel_bg = Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        wait_until("push.after-ok gate", Duration::from_secs(10), || {
            gate_ready.exists()
        });
        cancel_bg.cancel();
        std::fs::write(&gate_go, b"").unwrap();
    });

    let outcome = publish_after_append_for_test(&cancel_store, old_id, old_binding, ());
    stopper.join().unwrap();

    assert_eq!(outcome.event_id, Some(old_id));
    assert_eq!(outcome.binding.replica, rekeyed.new_replica);
    assert_eq!(outcome.publication, BoardPublication::Unknown);
    assert!(
        outcome
            .publish_error
            .as_ref()
            .is_some_and(Error::interrupted),
        "expected cancellation publish_error, got {:?}",
        outcome.publish_error
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.code == Code::SyncConflict && w.message.contains("concurrently rekeyed")),
        "expected concurrent rekey SyncConflict warning, got {:?}",
        outcome.warnings
    );
}

#[test]
fn endpoint_validation_timeout_never_enables_offline_fallback() {
    let rev_parse_timeout =
        Error::Store(beadroll_store::Error::Git(beadroll_git::Error::Timeout {
            command: "rev-parse".to_owned(),
            seconds: "5".to_owned(),
        }));
    assert!(!is_pre_write_pull_fallback(&rev_parse_timeout));

    let fetch_timeout = Error::Store(beadroll_store::Error::Git(beadroll_git::Error::Timeout {
        command: "fetch".to_owned(),
        seconds: "5".to_owned(),
    }));
    assert!(is_pre_write_pull_fallback(&fetch_timeout));

    // Real end-to-end check: block `git rev-parse --resolve-git-dir` on an unread FIFO until the
    // short git deadline fires; mutate_board must fail and append NOTHING.
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let init = init_board(
        detached_settings(&home, &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();

    let stall_fifo = dir.path().join("stall.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&stall_fifo)
            .status()
            .unwrap()
            .success()
    );
    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let real_git = std::process::Command::new("which")
        .arg("git")
        .output()
        .unwrap();
    assert!(real_git.status.success());
    let real_git_path = String::from_utf8(real_git.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let wrapper = fake_bin.join("git");
    let script = format!(
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n\
           if [ \"$arg\" = \"--resolve-git-dir\" ]; then\n\
             exec 3<> \"{}\"\n\
             read _ <&3\n\
             exit 1\n\
           fi\n\
         done\n\
         exec \"{real_git_path}\" \"$@\"\n",
        stall_fifo.display()
    );
    std::fs::write(&wrapper, script).unwrap();
    let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&wrapper, perms).unwrap();

    let mut stalled_settings = (*detached_settings(&home, &checkout, None)).clone();
    let cur_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![fake_bin];
    paths.extend(std::env::split_paths(&cur_path));
    let joined_path = std::env::join_paths(paths).unwrap();
    let mut vars = stalled_settings.git.vars().clone();
    vars.insert(OsString::from("PATH"), joined_path);
    stalled_settings.git = stalled_settings.git.with_vars(vars).unwrap().with_deadline(
        Deadline::after(Duration::from_millis(150)),
        Arc::new(Cancel::new().unwrap()),
    );

    let stalled_store = BoardStore::open(
        Arc::new(stalled_settings),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();

    let err = emit_board_event(
        &stalled_store,
        &ActorMeta::named("alice"),
        BoardWriteMode::Online,
        Deadline::after(Duration::from_secs(5)),
        |_, _| Ok((open_op("must not append"), ())),
    )
    .unwrap_err();
    assert!(err.interrupted(), "unexpected error: {err:?}");
    let proj = load_board_projection_readonly(&init.store).unwrap();
    assert!(
        proj.threads().is_empty(),
        "endpoint validation deadline must not fall back to local append"
    );
}

#[test]
fn online_noop_after_offline_mutation_publishes_pending_local_write() {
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
    let actor = ActorMeta::named("alice");

    let opened = emit_board_event(
        &init_a.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("resolve me"), ())),
    )
    .unwrap();
    let tid = opened.event_id;

    // Resolve offline first -> Unconfirmed locally, still Open on remote.
    let resolved_offline = mutate_board(
        &init_a.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |proj, _| match plan_thread_status(proj, tid, ThreadStatus::Resolved, None)? {
            Some(op) => Ok(BoardTxPlan::Emit { op, output: true }),
            None => Ok(BoardTxPlan::NoOp { output: false }),
        },
    )
    .unwrap();
    assert!(resolved_offline.value);
    assert_eq!(resolved_offline.publication, BoardPublication::Unconfirmed);

    // Repeating resolve online hits NoOp, detects unpublished local state, and publishes via Exchange!
    let resolved_online_noop = mutate_board(
        &init_a.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |proj, _| match plan_thread_status(proj, tid, ThreadStatus::Resolved, None)? {
            Some(op) => Ok(BoardTxPlan::Emit { op, output: true }),
            None => Ok(BoardTxPlan::NoOp { output: false }),
        },
    )
    .unwrap();
    assert!(!resolved_online_noop.value);
    assert_eq!(resolved_online_noop.event_id, None);
    assert_eq!(
        resolved_online_noop.publication,
        BoardPublication::Confirmed
    );

    // Peer B pulls and confirms the resolve is actually published on the remote.
    let pulled_b = pull_board(
        &join_b.store,
        &mut BoardStateValidator::new(),
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(
        pulled_b.state.projection().thread(tid).unwrap().status(),
        ThreadStatus::Resolved
    );
}

#[test]
fn line_too_large_with_multiple_deps_compacts_via_automatic_checkpoint() {
    let mut journal = BoardJournal::new();
    for idx in 0..900u32 {
        let r = ReplicaId::from_u32(0x3000_0000 + idx);
        let raw = ((1_700_000_000_000u128) << 80)
            | (0x7u128 << 76)
            | (0b10u128 << 62)
            | u128::from(idx + 1);
        let id = EventId::from_u128(raw);
        let line = encode_board_event(&BoardEvent {
            id,
            replica: r,
            deps: vec![],
            actor: ActorMeta::named("bob"),
            op: open_op("seed"),
        })
        .unwrap();
        journal.add_segment(&line, r, "s");
    }
    let proj = journal.replay();
    assert_eq!(proj.placed_frontier().len(), 900);

    // 40,000 `\x01` control chars -> 40,000 bytes (<= 65,536 B body cap!), JSON-escaped to 6 bytes
    // each (\u0001) = 240,000 B + 900*39 B deps = ~275 KiB (> 262,144 B), whereas with 1 checkpoint
    // dep it is ~240.3 KiB (<= 262,144 B)!
    let heavy_body = "\u{0001}".repeat(40_000);
    let own = ReplicaId::from_u32(0xaaaa_1234);
    let mut seq = 10_000u64;
    let batch = build_board_event_batch(
        &proj,
        own,
        &ActorMeta::named("alice"),
        open_op(&heavy_body),
        || {
            seq += 1;
            let raw = ((1_700_000_100_000u128) << 80)
                | (0x7u128 << 76)
                | (0b10u128 << 62)
                | u128::from(seq);
            EventId::from_u128(raw)
        },
    )
    .unwrap();
    assert_eq!(batch.checkpoints.len(), 1);
    assert_eq!(batch.lines.len(), 2);
    assert!(batch.lines.iter().all(|l| l.len() <= BOARD_MAX_EVENT_BYTES));
}
