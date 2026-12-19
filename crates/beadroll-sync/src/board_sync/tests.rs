use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, ForceMode, ForgetTarget, PublishedState, Settings,
    UncertainPush, forget_board, git_blob_oid_of_path, layout, leave_alias,
};
use beadroll_test_support::{
    git_command, git_on_path, plumbing_in, replace_loose_object, shell_quoted, unpack_objects,
};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout, remote_tip,
};
use super::*;
use crate::error::Error;
use crate::link::{MergeProgress, SyncDirection};

#[derive(Debug)]
struct DropOrderToken {
    store_ws_locked_on_drop: Arc<AtomicBool>,
    lock_path: PathBuf,
}

impl Drop for DropOrderToken {
    fn drop(&mut self) {
        let lock = beadroll_store::LockedFile::open_until(
            &self.lock_path,
            beadroll_store::LockCreate::ExistingOnly,
            Deadline::after(std::time::Duration::from_millis(1)),
            None,
        );
        self.store_ws_locked_on_drop
            .store(lock.is_err(), Ordering::SeqCst);
    }
}

struct RecordingValidator {
    calls: Arc<Mutex<Vec<(SyncDirection, MergeProgress)>>>,
    fail_exchange: bool,
    ws_locked_on_drop: Arc<AtomicBool>,
}

impl BoardValidator for RecordingValidator {
    type State = DropOrderToken;

    fn validate_after_merge(
        &mut self,
        ws_lock: &beadroll_store::BoardWsLock<'_>,
        direction: SyncDirection,
        progress: MergeProgress,
    ) -> Result<DropOrderToken, Error> {
        self.calls.lock().unwrap().push((direction, progress));
        if self.fail_exchange && direction == SyncDirection::Exchange {
            return Err(Error::JournalFork("synthetic own chain break".to_owned()));
        }
        Ok(DropOrderToken {
            store_ws_locked_on_drop: Arc::clone(&self.ws_locked_on_drop),
            lock_path: ws_lock.store().dir().join("lock"),
        })
    }
}

fn assert_seed_and_lock_reject_binding_drift(binding: &BoardBinding, seed: &SeededTip) {
    assert!(seed.matches(binding));
    pull::verify_binding_unchanged(binding, binding).unwrap();
    let mut transport = binding.clone();
    transport.ssh_command = Some("different-ssh".to_owned());
    let mut rekeyed = binding.clone();
    let id = u32::from_str_radix(binding.replica.as_str(), 16).unwrap();
    rekeyed.replica = beadroll_core::id::ReplicaId::from_u32(!id);
    for changed in [transport, rekeyed] {
        assert!(matches!(
            pull::verify_binding_unchanged(&changed, binding),
            Err(Error::SyncConflict(_))
        ));
        assert!(!seed.matches(&changed));
    }
}

fn assert_validator_pull_and_exchange(init: &BoardInitOutcome, remote: &Path, tip0: &Oid) {
    let seg = append_line(&init.store, r#"{"v":2,"id":"e1"}"#);
    let (_, local_oid) = git_blob_oid_of_path(init.binding.object_format, &seg).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ws_locked_on_drop = Arc::new(AtomicBool::new(true));
    let mut validator = RecordingValidator {
        calls: Arc::clone(&calls),
        fail_exchange: false,
        ws_locked_on_drop: Arc::clone(&ws_locked_on_drop),
    };
    let pulled = pull_board(&init.store, &mut validator, Deadline::Never).unwrap();
    let seed = pulled.seeded_tip();
    assert_seed_and_lock_reject_binding_drift(&pulled.binding, &seed);
    drop(pulled);
    assert!(!ws_locked_on_drop.load(Ordering::SeqCst));
    assert_eq!(remote_tip(remote, DEFAULT_BOARD_REF).unwrap(), *tip0);
    let has_local_blob = git_command()
        .arg("--git-dir")
        .arg(init.store.sync_git_dir())
        .args(["cat-file", "-e", local_oid.as_str()])
        .status()
        .unwrap()
        .success();
    assert!(!has_local_blob);

    validator.fail_exchange = true;
    let failed = exchange_board(&init.store, &mut validator, None, Deadline::Never).unwrap_err();
    assert!(matches!(failed.error, Error::JournalFork(_)));
    assert_eq!(failed.publication, BoardPublication::Unconfirmed);
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);
    assert_eq!(remote_tip(remote, DEFAULT_BOARD_REF).unwrap(), *tip0);

    validator.fail_exchange = false;
    let ex = exchange_board(&init.store, &mut validator, Some(seed), Deadline::Never).unwrap();
    assert_eq!(ex.publication, BoardPublication::Confirmed);
    assert_eq!(ex.pushed, 1);
    assert_ne!(ex.tip, *tip0);
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);
    drop(ex);
    assert!(!ws_locked_on_drop.load(Ordering::SeqCst));
}

#[test]
fn init_join_pull_only_and_exchange_preserve_invariants_and_drop_state_outside_ws_lock() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings_a = detached_settings(&root.join("home-a"), &checkout, None);
    let settings_b = detached_settings(&root.join("home-b"), &checkout, None);

    let init = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    assert_eq!(init.alias, "company");
    assert!(
        init_board(
            Arc::clone(&settings_b),
            default_init_req(&remote, &checkout)
        )
        .is_err()
    );

    let tip0 = remote_tip(&remote, DEFAULT_BOARD_REF).unwrap();
    let noop = exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert_eq!(noop.tip, tip0);
    assert_eq!(noop.pushed, 0);

    let joined_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    assert!(!joined_b.reattached);
    assert_ne!(joined_b.binding.replica, init.binding.replica);

    assert_validator_pull_and_exchange(&init, &remote, &tip0);

    let pulled_b = pull_board(&joined_b.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(pulled_b.pulled, 1);
    assert_eq!(pulled_b.progress, MergeProgress::Merged);
    assert_eq!(
        pulled_b.tip,
        remote_tip(&remote, DEFAULT_BOARD_REF).unwrap()
    );

    leave_alias(&settings_b, "company", Deadline::Never, None).unwrap();
    let rejoined_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    assert!(rejoined_b.reattached);
    assert_eq!(rejoined_b.binding.generation, joined_b.binding.generation);
    assert_eq!(rejoined_b.binding.replica, joined_b.binding.replica);
}

#[test]
fn deleted_bound_remote_ref_is_refused_in_pull_and_exchange_never_recreated() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let pre_delete = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let stale_seed = pre_delete.seeded_tip();
    append_line(&init.store, r#"{"v":2,"id":"local-1"}"#);

    plumbing_in(&remote, &["update-ref", "-d", DEFAULT_BOARD_REF], None);
    assert_eq!(remote_tip(&remote, DEFAULT_BOARD_REF), None);

    let pull_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(pull_err, Error::ManifestMissing(_)), "{pull_err}");
    assert_eq!(remote_tip(&remote, DEFAULT_BOARD_REF), None);

    let ex_err =
        exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert!(matches!(ex_err.error, Error::ManifestMissing(_)));
    assert_eq!(remote_tip(&remote, DEFAULT_BOARD_REF), None);

    let leased_err = exchange_board(
        &init.store,
        &mut NoopBoardValidator,
        Some(stale_seed),
        Deadline::Never,
    )
    .unwrap_err();
    assert!(matches!(leased_err.error, Error::ManifestMissing(_)));
    assert_eq!(remote_tip(&remote, DEFAULT_BOARD_REF), None);
}

fn write_synthetic_uncertain(
    store: &BoardStore,
    binding: &BoardBinding,
    fetched_tip: Oid,
    commit_oid: Oid,
) {
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    ws_lock
        .write_uncertain_push(&UncertainPush {
            binding_epoch: binding.binding_epoch,
            endpoint: binding.endpoint.clone(),
            fetched_tip: Some(fetched_tip),
            commit_oid,
            commit_published: PublishedState::empty_for(binding),
        })
        .unwrap();
}

fn assert_inflight_displaced_and_rebind(
    settings_a: &Arc<Settings>,
    init: &BoardInitOutcome,
    joined_b: &BoardJoinOutcome,
    remote: &Path,
    remote2: &Path,
    checkout: &Path,
) {
    let tip_before = remote_tip(remote, DEFAULT_BOARD_REF).unwrap();
    let fake_commit = Oid::parse(&"11".repeat(20)).unwrap();
    write_synthetic_uncertain(&init.store, &init.binding, tip_before, fake_commit.clone());

    let inflight = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(inflight.uncertain, UncertainResolution::StillInFlight);
    assert!(UncertainPush::read(init.store.dir()).unwrap().is_some());

    plumbing_in(
        remote,
        &[
            "push",
            remote2.to_str().unwrap(),
            &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
        ],
        None,
    );
    let rebind_safe = rebind_board(
        Arc::clone(settings_a),
        BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: remote2.to_str().unwrap().to_owned(),
            caller_cwd: checkout.to_path_buf(),
            ssh_command: SshCommandUpdate::Keep,
            force: ForceMode::Safe,
            lock_deadline: Deadline::Never,
        },
    );
    assert!(matches!(
        rebind_safe,
        Err(Error::Store(beadroll_store::Error::Config(_)))
    ));

    append_line(&joined_b.store, r#"{"v":2,"id":"b-moves-tip"}"#);
    exchange_board(
        &joined_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();
    let disp = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(disp.uncertain, UncertainResolution::DisplacedCleared);
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);

    write_synthetic_uncertain(&init.store, &init.binding, disp.tip, fake_commit);
    let rebound = rebind_board(
        Arc::clone(settings_a),
        BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: remote2.to_str().unwrap().to_owned(),
            caller_cwd: checkout.to_path_buf(),
            ssh_command: SshCommandUpdate::Keep,
            force: ForceMode::Force,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap();
    assert_eq!(rebound.binding.binding_epoch, 2);
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);
    let meta = BoardMeta::read(init.store.dir()).unwrap();
    assert!(
        meta.published_state
            .unwrap()
            .matches_binding(&rebound.binding)
    );
    assert!(
        forget_board(
            settings_a,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err()
    );
}

#[test]
fn uncertain_push_three_way_reconciliation_and_rebind_force_work_across_sync_git_rebuild() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let remote2 = init_remote(root, "mirror", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&root.join("home-b"), &checkout, None);

    let init = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let joined_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();

    let fp_reply = detached_settings(&home_a, &checkout, Some("push.reply=fail-reply"));
    let store_fp = BoardStore::open_alias(Arc::clone(&fp_reply), "company").unwrap();
    append_line(&store_fp, r#"{"v":2,"id":"accepted-1"}"#);
    let unc =
        exchange_board(&store_fp, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert_eq!(unc.publication, BoardPublication::Unknown);
    assert!(UncertainPush::read(store_fp.dir()).unwrap().is_some());

    let sync_git = store_fp.sync_git_dir();
    unpack_objects(&sync_git);
    let tip_oid = remote_tip(&remote, DEFAULT_BOARD_REF).unwrap();
    let decoy = plumbing_in(&sync_git, &["hash-object", "-w", "--stdin"], Some(b"bad\n"));
    replace_loose_object(&sync_git, tip_oid.as_str(), &decoy);

    let acc = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(acc.uncertain, UncertainResolution::AcceptedCleared);
    assert!(acc.rebuilt.is_some());
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);

    assert_inflight_displaced_and_rebind(
        &settings_a,
        &init,
        &joined_b,
        &remote,
        &remote2,
        &checkout,
    );
}

#[test]
fn signalled_fetch_observes_pre_fetch_dirty_and_preserves_marker_across_offline_retry() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"signalled-fetch-seg"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // Wrap git so attempt 1 of `fetch` asserts publication-dirty is ALREADY present, prints a
    // retryable fetch-ref lock error, and terminates itself with SIGTERM. If bead retried a
    // signalled fetch, attempt 2 would exit 1 cleanly and clear the fresh marker.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let saw_dirty = root.join("saw-dirty-during-fetch");
    let retried = root.join("signalled-fetch-retried");
    let dirty_path = init.store.dir().join(layout::BOARD_PUBLICATION_DIRTY);
    let real_git = git_on_path();
    let shim = bin.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = fetch ]; then\n    \
             if [ -f {} ]; then\n      : > {}\n      echo 'connection refused' >&2\n      exit 1\n    \
             fi\n    [ -f {} ] && : > {}\n    echo \"fatal: bad object refs/beads/fetch/race\" >&2\n    \
             echo \"error: cannot lock ref 'refs/beads/fetch/race'\" >&2\n    \
             kill -TERM $$\n  fi\ndone\nexec {} \"$@\"\n",
            shell_quoted(&saw_dirty),
            shell_quoted(&retried),
            shell_quoted(&dirty_path),
            shell_quoted(&saw_dirty),
            shell_quoted(&real_git),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut shim_settings = (*detached_settings(&home, &checkout, None)).clone();
    let mut vars = shim_settings.git.vars().clone();
    let mut path_val = OsString::from(bin.as_os_str());
    path_val.push(":");
    if let Some(cur) = vars.get(std::ffi::OsStr::new("PATH")) {
        path_val.push(cur);
    }
    vars.insert(OsString::from("PATH"), path_val);
    shim_settings.git = shim_settings.git.with_vars(vars).unwrap();
    let shim_store = BoardStore::open_alias(Arc::new(shim_settings), "company").unwrap();
    let sig_err = pull_board(&shim_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(sig_err, Error::RemoteUnreachable(_)), "{sig_err}");
    assert!(
        saw_dirty.exists(),
        "publication-dirty must exist before git fetch runs"
    );
    assert!(
        !retried.exists(),
        "signalled board fetch must not be retried"
    );
    assert!(
        dirty_path.exists(),
        "signalled git fetch must not clear publication-dirty"
    );

    // Subsequent clean-exit RemoteUnreachable pull sees AlreadyDirty and keeps the marker.
    std::fs::write(remote.join("packed-refs"), b"corrupt-remote-packed-refs\n").unwrap();
    let off_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(off_err, Error::RemoteUnreachable(_)), "{off_err}");
    assert!(
        dirty_path.exists(),
        "AlreadyDirty marker must survive RemoteUnreachable"
    );

    // If flushing the AlreadyDirty store dir fails with EIO, return EIO, empty published_state,
    // and retain the marker on disk.
    let flush_settings = detached_settings(
        &home,
        &checkout,
        Some("dir-flush:publication-dirty=errno(EIO)"),
    );
    let flush_store = BoardStore::open_alias(flush_settings, "company").unwrap();
    let flush_err = pull_board(&flush_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(flush_err, Error::Store(beadroll_store::Error::Io(_))),
        "{flush_err}"
    );
    assert!(dirty_path.exists());
    assert!(
        BoardMeta::read(init.store.dir())
            .unwrap()
            .published_state
            .unwrap()
            .segments
            .is_empty()
    );
    let forget_err = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap_err();
    assert!(
        forget_err.to_string().contains("publication-dirty"),
        "{forget_err}"
    );
}
