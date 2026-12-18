use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{
    BoardMeta, BoardStore, ForceMode, ForgetTarget, UncertainPush, boards_root, forget_board,
};
use beadroll_test_support::{Gate, plumbing_in};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout, remote_tip,
};
use super::*;
use crate::error::Error;

#[test]
fn unlocked_push_racing_offline_append_never_marks_appended_bytes_published() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let seg = append_line(&init.store, r#"{"v":2,"id":"first"}"#);

    let gate = Gate::from_path(root.join("push-before"));
    let fp = gate.at("push.before");
    let settings_push = detached_settings(&home, &checkout, Some(&fp));
    let store_push = BoardStore::open_alias(Arc::clone(&settings_push), "company").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);

    let handle = std::thread::spawn(move || {
        let res = exchange_board(&store_push, &mut NoopBoardValidator, None, Deadline::Never);
        done_bg.store(true, Ordering::SeqCst);
        res
    });

    let offline_len = gate
        .meet(&|| done.load(Ordering::SeqCst), || {
            assert!(UncertainPush::read(init.store.dir()).unwrap().is_some());
            let ws_lock = init
                .store
                .lock_ws(Deadline::after(Duration::from_secs(2)), None)
                .expect("ws.lock must be unlocked during Step 3 push");
            append_line(ws_lock.store(), r#"{"v":2,"id":"raced-offline"}"#);
            std::fs::metadata(&seg).unwrap().len()
        })
        .expect("push thread missed push.before gate");

    let outcome = handle.join().unwrap().unwrap();
    assert_eq!(outcome.publication, BoardPublication::Confirmed);
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);

    let meta = BoardMeta::read(init.store.dir()).unwrap();
    let rel = format!("events/{}/000001.jsonl", init.binding.replica);
    let published_len = meta
        .published_state
        .unwrap()
        .segments
        .get(&rel)
        .unwrap()
        .len;
    assert!(
        published_len < offline_len,
        "concurrent offline append must never be marked published ({published_len} vs {offline_len})"
    );

    assert!(
        forget_board(
            &settings,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err()
    );

    let second =
        exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert_eq!(second.pushed, 1);
    let meta2 = BoardMeta::read(init.store.dir()).unwrap();
    assert_eq!(
        meta2
            .published_state
            .unwrap()
            .segments
            .get(&rel)
            .unwrap()
            .len,
        offline_len
    );
}

#[test]
fn worker_and_seeded_exchange_racing_rebind_never_push_to_stale_endpoint() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote_old = init_remote(root, "old", ObjectFormat::Sha1);
    let remote_new = init_remote(root, "new", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    init_board(
        Arc::clone(&settings),
        default_init_req(&remote_old, &checkout),
    )
    .unwrap();
    plumbing_in(
        &remote_old,
        &[
            "push",
            remote_new.to_str().unwrap(),
            &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
        ],
        None,
    );
    let old_tip_before = remote_tip(&remote_old, DEFAULT_BOARD_REF).unwrap();
    let worker_store = BoardStore::open_alias(Arc::clone(&settings), "company").unwrap();
    let stale_seed = pull_board(&worker_store, &mut NoopBoardValidator, Deadline::Never)
        .unwrap()
        .seeded_tip();

    let rebound = rebind_board(
        Arc::clone(&settings),
        BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: remote_new.to_str().unwrap().to_owned(),
            caller_cwd: checkout,
            ssh_command: SshCommandUpdate::Keep,
            force: ForceMode::Safe,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap();
    assert_eq!(rebound.binding.binding_epoch, 2);

    append_line(&worker_store, r#"{"v":2,"id":"after-rebind"}"#);
    let ex = exchange_board(
        &worker_store,
        &mut NoopBoardValidator,
        Some(stale_seed),
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(ex.binding.binding_epoch, 2);
    assert_eq!(ex.binding.endpoint, rebound.binding.endpoint);
    assert_eq!(
        remote_tip(&remote_old, DEFAULT_BOARD_REF).unwrap(),
        old_tip_before
    );
    assert_eq!(remote_tip(&remote_new, DEFAULT_BOARD_REF).unwrap(), ex.tip);
}

#[test]
fn fetch_racing_forget_and_rejoin_creates_zero_zombie_dir_and_zero_aba_reuse() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let old_dir = init.store.dir().to_path_buf();
    let old_gen = init.binding.generation;
    let stale_reader = BoardStore::open_alias(Arc::clone(&settings), "company").unwrap();

    // Forget old store completely, then join again -> fresh generation, new directory.
    forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap();
    assert!(!old_dir.exists());

    let rejoined = join_board(Arc::clone(&settings), default_join_req(&remote, &checkout)).unwrap();
    assert!(!rejoined.reattached);
    assert_ne!(rejoined.binding.generation, old_gen);
    assert_ne!(rejoined.store.dir(), old_dir.as_path());

    let pull_err = pull_board(&stale_reader, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(pull_err, Error::Store(beadroll_store::Error::NotJoined(_))),
        "{pull_err}"
    );
    let ex_err = exchange_board(
        &stale_reader,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert!(
        matches!(
            ex_err.error,
            Error::Store(beadroll_store::Error::NotJoined(_))
        ),
        "{:?}",
        ex_err.error
    );
    assert!(
        !old_dir.exists(),
        "stale handle must never recreate a zombie dir"
    );
    let dirs: Vec<_> = std::fs::read_dir(boards_root(&settings).unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .collect();
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].path(), rejoined.store.dir());
}

#[test]
fn cancel_before_push_start_clears_uncertain_push_via_uncancelled_step4_and_init_preflights_alias()
{
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let remote_other = init_remote(root, "other", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();

    // Preflight rejects an already-registered alias BEFORE pushing anything to remote_other!
    let mut dup_req = default_init_req(&remote_other, &checkout);
    dup_req.alias = Some("company".to_owned());
    let dup_err = init_board(Arc::clone(&settings), dup_req).unwrap_err();
    assert!(
        matches!(dup_err, Error::Store(beadroll_store::Error::Config(_))),
        "{dup_err}"
    );
    assert_eq!(remote_tip(&remote_other, DEFAULT_BOARD_REF), None);

    // Cancel arriving at `push.before` (after Step 2 wrote uncertain-push.json, before push starts)
    // must still clear uncertain-push.json via Step 4's uncancelled cleanup budget.
    append_line(&init.store, r#"{"v":2,"id":"cancel-before-start"}"#);
    let gate = Gate::from_path(root.join("cancel-gate"));
    let fp = gate.at("push.before");
    let cancel = Arc::new(beadroll_git::Cancel::new().unwrap());
    let mut base = (*detached_settings(&home, &checkout, Some(&fp))).clone();
    base.git = base.git.with_deadline(Deadline::Never, Arc::clone(&cancel));
    let settings_cancel = Arc::new(base);
    let store_cancel = BoardStore::open_alias(Arc::clone(&settings_cancel), "company").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = std::thread::spawn(move || {
        let res = exchange_board(
            &store_cancel,
            &mut NoopBoardValidator,
            None,
            Deadline::Never,
        );
        done_bg.store(true, Ordering::SeqCst);
        res
    });

    gate.meet(&|| done.load(Ordering::SeqCst), || {
        assert!(UncertainPush::read(init.store.dir()).unwrap().is_some());
        cancel.cancel();
    })
    .expect("push thread missed cancel gate");

    let failed = handle.join().unwrap().unwrap_err();
    assert_eq!(failed.publication, BoardPublication::Unconfirmed);
    assert!(
        matches!(failed.error, Error::Store(beadroll_store::Error::Cancelled)),
        "{:?}",
        failed.error
    );
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);

    let home_other = root.join("home-other");
    let settings_other = detached_settings(&home_other, &checkout, None);
    init_board(
        Arc::clone(&settings_other),
        default_init_req(&remote_other, &checkout),
    )
    .unwrap();
    let wrong_rebind = rebind_board(
        Arc::clone(&settings),
        BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: remote_other.to_str().unwrap().to_owned(),
            caller_cwd: checkout.clone(),
            ssh_command: SshCommandUpdate::Keep,
            force: ForceMode::Safe,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap_err();
    assert!(
        matches!(wrong_rebind, Error::WorkspaceMismatch { .. }),
        "{wrong_rebind}"
    );
    assert_retained_rejoin_on_mirror_bumps_epoch(
        &settings,
        &remote,
        root,
        &checkout,
        &init.binding,
    );
}

#[test]
fn concurrent_rebind_during_probe_reprobes_with_new_epoch_and_updates_ssh_command() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote_a = init_remote(root, "ra", ObjectFormat::Sha1);
    let remote_b = init_remote(root, "rb", ObjectFormat::Sha1);
    let remote_c = init_remote(root, "rc", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    init_board(
        Arc::clone(&settings),
        default_init_req(&remote_a, &checkout),
    )
    .unwrap();
    for mirror in [&remote_b, &remote_c] {
        plumbing_in(
            &remote_a,
            &[
                "push",
                mirror.to_str().unwrap(),
                &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
            ],
            None,
        );
    }

    let gate = Gate::from_path(root.join("rebind-probe-gate"));
    let fp = gate.at("fetch.fetched");
    let settings_paused = detached_settings(&home, &checkout, Some(&fp));
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let remote_c_bg = remote_c.clone();
    let checkout_bg = checkout.clone();

    let handle = std::thread::spawn(move || {
        let res = rebind_board(
            settings_paused,
            BoardRebindRequest {
                alias: "company".to_owned(),
                new_remote: remote_c_bg.to_str().unwrap().to_owned(),
                caller_cwd: checkout_bg,
                ssh_command: SshCommandUpdate::Keep,
                force: ForceMode::Safe,
                lock_deadline: Deadline::Never,
            },
        );
        done_bg.store(true, Ordering::SeqCst);
        res
    });

    gate.meet(&|| done.load(Ordering::SeqCst), || {
        let mid = rebind_board(
            Arc::clone(&settings),
            BoardRebindRequest {
                alias: "company".to_owned(),
                new_remote: remote_b.to_str().unwrap().to_owned(),
                caller_cwd: checkout.clone(),
                ssh_command: SshCommandUpdate::Set("ssh -F /dev/null".to_owned()),
                force: ForceMode::Safe,
                lock_deadline: Deadline::Never,
            },
        )
        .unwrap();
        assert_eq!(mid.binding.binding_epoch, 2);
        assert_eq!(mid.binding.ssh_command.as_deref(), Some("ssh -F /dev/null"));
    })
    .expect("rebind probe thread missed fetch.fetched gate");

    let final_out = handle.join().unwrap().unwrap();
    assert_eq!(final_out.binding.binding_epoch, 3);
    assert_eq!(
        final_out.binding.ssh_command.as_deref(),
        Some("ssh -F /dev/null")
    );
    let cleared = rebind_board(
        Arc::clone(&settings),
        BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: remote_c.to_str().unwrap().to_owned(),
            caller_cwd: checkout,
            ssh_command: SshCommandUpdate::Clear,
            force: ForceMode::Safe,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap();
    assert_eq!(cleared.binding.binding_epoch, 4);
    assert_eq!(cleared.binding.ssh_command, None);
    let meta = BoardMeta::read(
        BoardStore::open_alias(Arc::clone(&settings), "company")
            .unwrap()
            .dir(),
    )
    .unwrap();
    assert_eq!(meta.published_state.unwrap().pin.ssh_command, None);
}

fn assert_retained_rejoin_on_mirror_bumps_epoch(
    settings: &Arc<beadroll_store::Settings>,
    remote: &std::path::Path,
    root: &std::path::Path,
    checkout: &std::path::Path,
    prior: &beadroll_store::BoardBinding,
) {
    let remote_mirror = init_remote(root, "mirror", ObjectFormat::Sha1);
    plumbing_in(
        remote,
        &[
            "push",
            remote_mirror.to_str().unwrap(),
            &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
        ],
        None,
    );
    beadroll_store::leave_alias(settings, "company", Deadline::Never, None).unwrap();
    let rejoined = join_board(
        Arc::clone(settings),
        default_join_req(&remote_mirror, checkout),
    )
    .unwrap();
    assert!(rejoined.reattached);
    assert_eq!(rejoined.binding.generation, prior.generation);
    assert_eq!(rejoined.binding.binding_epoch, 2);
}

#[test]
fn pull_board_with_lock_wait_merges_when_fetch_exceeds_per_lock_budget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&home_b, &checkout, None);

    let init_a = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let join_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    let _ = append_line(&init_a.store, r#"{"v":2,"id":"slow-fetch-event"}"#);
    exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();

    // Pause inside `fetch.fetched` longer than the 40ms per-lock wait budget so a single shared
    // pre-fetch deadline would have expired before post-fetch `ws.lock`.
    let gate = Gate::from_path(root.join("slow-fetch-gate"));
    let fp = gate.at("fetch.fetched");
    let settings_b_slow = detached_settings(&home_b, &checkout, Some(&fp));
    let store_b = BoardStore::open_alias(settings_b_slow, "company").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);

    let handle = std::thread::spawn(move || {
        let res =
            pull_board_with_lock_wait(&store_b, &mut NoopBoardValidator, Duration::from_millis(40));
        done_bg.store(true, Ordering::SeqCst);
        res
    });

    gate.meet(&|| done.load(Ordering::SeqCst), || {
        std::thread::sleep(Duration::from_millis(120));
    })
    .expect("pull thread missed fetch.fetched gate");

    let pulled = handle.join().unwrap().unwrap();
    assert_eq!(pulled.pulled, 1);
    assert!(
        !join_b
            .store
            .dir()
            .join(beadroll_store::layout::BOARD_PUBLICATION_DIRTY)
            .exists(),
        "post-fetch ws.lock must succeed and leave no publication-dirty marker"
    );
}
