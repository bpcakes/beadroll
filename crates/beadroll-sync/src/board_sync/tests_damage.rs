use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, IoError, ObjectFormat};
use beadroll_store::{
    BoardMeta, BoardStore, ForceMode, ForgetTarget, Settings, UncertainPush, forget_board,
};
use beadroll_test_support::{
    Gate, git_on_path, plumbing_in, replace_loose_object, shell_quoted, unpack_objects, wait_until,
};

use super::init::attach_created_board_hint;
use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout,
};
use super::*;
use crate::error::Error;

fn settings_with_overrides(
    home: &Path,
    checkout: &Path,
    failpoints: Option<&str>,
    repack_loose: Option<i128>,
    extra_path: Option<&Path>,
    cancel: Option<Arc<Cancel>>,
) -> Arc<Settings> {
    let base = detached_settings(home, checkout, failpoints);
    let mut settings = (*base).clone();
    if let Some(limit) = repack_loose {
        settings.repack_loose = limit;
        settings.repack_packs = limit;
    }
    if let Some(bin_dir) = extra_path {
        let mut vars = settings.git.vars().clone();
        let current = vars
            .get(std::ffi::OsStr::new("PATH"))
            .cloned()
            .unwrap_or_default();
        let mut combined = OsString::from(bin_dir.as_os_str());
        combined.push(":");
        combined.push(&current);
        vars.insert(OsString::from("PATH"), combined);
        settings.git = settings.git.with_vars(vars).unwrap();
    }
    if let Some(cancel) = cancel {
        settings.git = settings
            .git
            .with_deadline(Deadline::after(Duration::from_secs(30)), cancel);
    }
    Arc::new(settings)
}

fn write_repack_stop_shim(root: &Path, ready_file: &Path) -> std::path::PathBuf {
    let bin = root.join("shim-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git_path = bin.join("git");
    let real_git = shell_quoted(git_on_path());
    let ready = shell_quoted(ready_file);
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = repack ]; then\n    : > {ready}\n    kill -STOP $$\n  fi\ndone\nexec {real_git} \"$@\"\n"
    );
    std::fs::write(&git_path, script).unwrap();
    std::fs::set_permissions(&git_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn concurrent_rebind_during_rollback_pull_reprobes_instead_of_restoring_stale_published_state() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let pre_a = init.tip.clone();
    append_line(&init.store, r#"{"v":2,"id":"only-surviving-a"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    let gate = Gate::from_path(root.join("rebind-fetched"));
    let fp = gate.at("fetch.fetched");
    let settings_rebind = detached_settings(&home, &checkout, Some(&fp));
    let remote_str = remote.to_str().unwrap().to_owned();
    let cwd_bg = checkout;
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);

    let handle = std::thread::spawn(move || {
        let res = rebind_board(
            settings_rebind,
            BoardRebindRequest {
                alias: "company".to_owned(),
                new_remote: remote_str,
                caller_cwd: cwd_bg,
                ssh_command: SshCommandUpdate::Keep,
                force: ForceMode::Safe,
                lock_deadline: Deadline::Never,
            },
        );
        done_bg.store(true, Ordering::SeqCst);
        res
    });

    gate.meet(&|| done.load(Ordering::SeqCst), || {
        plumbing_in(
            &remote,
            &["update-ref", DEFAULT_BOARD_REF, pre_a.as_str()],
            None,
        );
        pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    })
    .expect("rebind thread missed fetch.fetched gate");

    let rebind = handle.join().unwrap().unwrap();
    let meta = BoardMeta::read(init.store.dir()).unwrap();
    let published = meta.published_state.unwrap();
    assert!(published.matches_binding(&rebind.binding));
    assert!(published.segments.is_empty());
    assert!(
        forget_board(
            &settings,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err(),
        "rebind must not restore pre-rollback published_state authorizing safe forget"
    );
}

#[test]
fn keep_fetched_damage_decoy_commit_and_corrupt_oversized_manifest_rebuild_while_real_oversized_fails()
 {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let sync_git = init.store.sync_git_dir();

    // 1. Stale refs/beads/remote.lock must self-heal via rebuild rather than returning GitError.
    let remote_ref = sync_git.join("refs/beads/remote");
    let lock_path = sync_git.join("refs/beads/remote.lock");
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    std::fs::write(&lock_path, b"stale").unwrap();
    let p_lock = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_lock.rebuilt.is_some());

    // 2. Truncated refs/beads/remote must self-heal via rebuild.
    std::fs::write(&remote_ref, b"").unwrap();
    let p_trunc = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_trunc.rebuilt.is_some());

    // 3. Decoy commit at tip pointing to a valid empty tree must rebuild instead of ManifestMissing.
    unpack_objects(&sync_git);
    let empty_tree = plumbing_in(&sync_git, &["mktree"], Some(b""));
    let decoy_commit = plumbing_in(
        &sync_git,
        &["commit-tree", empty_tree.trim(), "-m", "decoy"],
        None,
    );
    replace_loose_object(&sync_git, init.tip.as_str(), decoy_commit.trim());
    let p_commit = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_commit.rebuilt.is_some());

    // 4. Local loose manifest blob replaced with a >256 KiB corrupt blob while root tree stays
    // intact must be caught by streaming hash verification and self-heal via rebuild.
    unpack_objects(&sync_git);
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:manifest.json", init.tip)],
        None,
    );
    let oversized_data = vec![b'X'; 300 * 1024];
    let oversized_oid = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "--stdin"],
        Some(&oversized_data),
    );
    replace_loose_object(&sync_git, manifest_oid.trim(), oversized_oid.trim());
    let p_big_corrupt = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_big_corrupt.rebuilt.is_some());

    // 5. A genuinely oversized (>256 KiB) manifest committed on the remote must return
    // ManifestMissing without rebuilding sync.git.
    let remote_big_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(&oversized_data),
    );
    let empty_remote_tree = plumbing_in(&remote, &["mktree"], Some(b""));
    let big_root = plumbing_in(
        &remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n100644 blob {}\tmanifest.json\n",
                empty_remote_tree.trim(),
                remote_big_oid.trim()
            )
            .as_bytes(),
        ),
    );
    let big_commit = plumbing_in(
        &remote,
        &[
            "commit-tree",
            big_root.trim(),
            "-p",
            init.tip.as_str(),
            "-m",
            "big",
        ],
        None,
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, big_commit.trim()],
        None,
    );
    let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(err, Error::ManifestMissing(_)), "{err}");
}

#[test]
fn post_push_cancel_and_unchanged_repack_preserve_contract() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&home_b, &checkout, None);

    let init = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();

    // 1. Cancellation arriving at push.after-ok must finish uncancelled local acknowledgement
    // and return BoardExchangeFailure with BoardPublication::Confirmed and interrupted() == true.
    append_line(&init.store, r#"{"v":2,"id":"cancel-after-ok"}"#);
    let cancel = Arc::new(Cancel::new().unwrap());
    let gate = Gate::from_path(root.join("push-after-ok"));
    let fp = gate.at("push.after-ok");
    let settings_cancel = settings_with_overrides(
        &home_a,
        &checkout,
        Some(&fp),
        None,
        None,
        Some(Arc::clone(&cancel)),
    );
    let store_cancel = BoardStore::open_alias(settings_cancel, "company").unwrap();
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
        cancel.cancel();
    })
    .expect("push thread missed push.after-ok gate");
    let failure = handle.join().unwrap().unwrap_err();
    assert_eq!(failure.publication, BoardPublication::Confirmed);
    assert!(failure.error.interrupted(), "{}", failure.error);
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);
    let rel = format!("events/{}/000001.jsonl", init.binding.replica);
    assert!(
        BoardMeta::read(init.store.dir())
            .unwrap()
            .published_state
            .unwrap()
            .segments
            .contains_key(&rel)
    );

    // 2. Unchanged exchange after remote tip advance triggers maintain_board repack.
    let settings_b_repack = settings_with_overrides(&home_b, &checkout, None, Some(1), None, None);
    let store_b_repack = BoardStore::open_alias(settings_b_repack, "company").unwrap();
    let ex_unchanged = exchange_board(
        &store_b_repack,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(ex_unchanged.pushed, 0);
    assert!(ex_unchanged.repacked);
}

#[test]
fn pull_interrupted_repack_fetch_retry_and_init_hints_follow_contract() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&home_b, &checkout, None);

    let init = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let join_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();

    // 1. Interrupted maintain_board during pull_board propagates interruption.
    append_line(&init.store, r#"{"v":2,"id":"trigger-pull-repack"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    let ready = root.join("repack-ready");
    let shim = write_repack_stop_shim(root, &ready);
    let pull_cancel = Arc::new(Cancel::new().unwrap());
    let settings_b_cancel = settings_with_overrides(
        &home_b,
        &checkout,
        None,
        Some(1),
        Some(&shim),
        Some(Arc::clone(&pull_cancel)),
    );
    let store_b_cancel = BoardStore::open_alias(settings_b_cancel, "company").unwrap();
    let p_handle = std::thread::spawn(move || {
        pull_board(&store_b_cancel, &mut NoopBoardValidator, Deadline::Never)
    });
    wait_until("repack shim started", Duration::from_secs(10), || {
        ready.exists()
    });
    pull_cancel.cancel();
    let p_err = p_handle.join().unwrap().unwrap_err();
    assert!(p_err.interrupted(), "{p_err}");

    // 4. Fetch retry after lost_to_other_fetch re-verifies endpoint on attempt 2 and succeeds.
    let retry_marker = root.join("fetch-retried");
    let retry_bin = root.join("retry-shim");
    std::fs::create_dir_all(&retry_bin).unwrap();
    let real_git = shell_quoted(git_on_path());
    let marker_q = shell_quoted(&retry_marker);
    let retry_script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = fetch ] && [ ! -f {marker_q} ]; then\n    : > {marker_q}\n    echo \"fatal: cannot lock ref 'refs/beads/fetch/race': File exists\" >&2\n    exit 128\n  fi\ndone\nexec {real_git} \"$@\"\n"
    );
    std::fs::write(retry_bin.join("git"), retry_script).unwrap();
    std::fs::set_permissions(
        retry_bin.join("git"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let retry_settings = settings_with_overrides(
        &home_b,
        &checkout,
        Some("fetch.retry@always=skip"),
        None,
        Some(&retry_bin),
        None,
    );
    let retry_store = BoardStore::open_alias(retry_settings, "company").unwrap();
    let pulled = pull_board(&retry_store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(retry_marker.exists());
    assert_eq!(pulled.binding.store_id, join_b.binding.store_id);

    // 5. attach_created_board_hint preserves timeout/cancel/io classification and errno.
    let timed = attach_created_board_hint(beadroll_store::Error::Timeout, DEFAULT_BOARD_REF);
    assert!(timed.interrupted());
    assert_eq!(timed.code(), Code::GitError);
    assert!(timed.to_string().contains("bead board join"), "{timed}");
    let raw_io = std::io::Error::from_raw_os_error(13);
    let io_err = attach_created_board_hint(
        beadroll_store::Error::Io(IoError::at(&raw_io, Path::new("/tmp/reg"))),
        DEFAULT_BOARD_REF,
    );
    assert_eq!(io_err.code(), Code::Io);
    assert!(io_err.os_error().is_some());
    assert!(io_err.to_string().contains("bead board join"), "{io_err}");
}

#[test]
fn seeded_exchange_contradicting_meta_refreshes_and_blocks_safe_forget_on_refusal() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    // 1. Obtain SeededTip A at init.tip.
    let pulled = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let seed_a = pulled.seeded_tip();

    // 2. Another worker publishes X as B and cancels at push.after-ok: meta.json confirms X
    // while cached refs/beads/remote stays at A.
    append_line(&init.store, r#"{"v":2,"id":"seeded-refusal-x"}"#);
    let cancel = Arc::new(Cancel::new().unwrap());
    let gate = Gate::from_path(root.join("seeded-after-ok"));
    let fp = gate.at("push.after-ok");
    let cancel_settings = settings_with_overrides(
        &home,
        &checkout,
        Some(&fp),
        None,
        None,
        Some(Arc::clone(&cancel)),
    );
    let store_push = BoardStore::open_alias(cancel_settings, "company").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = std::thread::spawn(move || {
        let res = exchange_board(&store_push, &mut NoopBoardValidator, None, Deadline::Never);
        done_bg.store(true, Ordering::SeqCst);
        res
    });
    gate.meet(&|| done.load(Ordering::SeqCst), || {
        cancel.cancel();
    })
    .expect("push missed push.after-ok gate");
    let push_err = handle.join().unwrap().unwrap_err();
    assert_eq!(push_err.publication, BoardPublication::Confirmed);

    // 3. Roll remote back to A and install a refusing pre-receive hook.
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, init.tip.as_str()],
        None,
    );
    let hooks_dir = remote.join("hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    let hook = hooks_dir.join("pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho refused >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 4. Seeded exchange must detect seed A contradicts meta.json, refresh via fresh fetch,
    // prune X from meta.json before push refusal, and block subsequent safe forget.
    let ex_err = exchange_board(
        &init.store,
        &mut NoopBoardValidator,
        Some(seed_a),
        Deadline::Never,
    )
    .unwrap_err();
    assert!(
        matches!(ex_err.error, Error::RemoteRefused(_)),
        "{}",
        ex_err.error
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
        forget_err.to_string().contains("unpublished"),
        "{forget_err}"
    );
}
