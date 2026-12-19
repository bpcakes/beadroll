use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{ActorMeta, BoardOp, DEFAULT_BOARD_REF, DEFAULT_THREAD_KIND};
use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, ObjectFormat};
use beadroll_store::{BoardStore, board_projection_path, load_board_projection_readonly};
use beadroll_test_support::{alongside, git_command, wait_until};

use super::{BoardStateValidator, BoardTxPlan, BoardWriteMode, emit_board_event, mutate_board};
use crate::Error;
use crate::board_sync::tests_support::{
    TestDir, default_init_req, default_join_req, detached_settings, init_remote, init_sha1_checkout,
};
use crate::board_sync::{BoardPublication, init_board, join_board, pull_board};

fn open_op(channel: &str, body: &str) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: channel.to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: Vec::new(),
    }
}

fn store_with_failpoints(
    home: &Path,
    checkout: &Path,
    orig: &BoardStore,
    failpoints: Option<&str>,
    build: Option<&str>,
) -> BoardStore {
    let mut base = (*detached_settings(home, checkout, failpoints)).clone();
    base.build = build.map(str::to_owned);
    let settings = Arc::new(base);
    BoardStore::open(
        settings,
        orig.dir_name(),
        &orig.initial_binding().generation,
    )
    .unwrap()
}

#[test]
fn rejected_board_plan_preserves_the_callers_error_and_drops_state_after_unlock() {
    use beadroll_core::id::ReplicaId;
    use beadroll_store::LockState;

    #[derive(Debug, PartialEq)]
    enum Rejection {
        Sync(Error),
        ReplicaChanged(ReplicaId),
    }

    impl From<Error> for Rejection {
        fn from(error: Error) -> Self {
            Self::Sync(error)
        }
    }

    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let settings = detached_settings(&dir.path().join("home"), &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let (result, drops) = super::tests_drops::observe_board(&init.store, || {
        super::try_mutate_board(
            super::BoardWriteTarget {
                store: &init.store,
                alias: Some("ops"),
            },
            &ActorMeta::named("alice"),
            BoardWriteMode::Offline,
            Deadline::Never,
            |_, binding| Err::<BoardTxPlan<()>, _>(Rejection::ReplicaChanged(binding.replica)),
        )
    });
    assert_eq!(
        result.unwrap_err(),
        Rejection::ReplicaChanged(init.binding.replica)
    );
    assert_eq!(drops, [LockState::Unlocked]);
    let projection = load_board_projection_readonly(&init.store).unwrap();
    assert!(projection.ancestry().is_empty());
}

#[test]
fn online_confirmed_offline_unconfirmed_and_pre_write_pull_fallback_only_on_unreachable() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home_a = dir.path().join("home-a");
    let home_b = dir.path().join("home-b");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&home_b, &checkout, None);
    let init_a = init_board(settings_a, default_init_req(&remote, &checkout)).unwrap();
    let join_b = join_board(settings_b, default_join_req(&remote, &checkout)).unwrap();
    let actor = ActorMeta::named("alice");

    // 1. Online write publishes and returns Confirmed.
    let confirmed = emit_board_event(
        &init_a.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "online post"), "ok")),
    )
    .unwrap();
    assert_eq!(confirmed.publication, BoardPublication::Confirmed);
    assert!(confirmed.publish_error.is_none());
    assert!(confirmed.warnings.is_empty());

    let pulled_b = pull_board(
        &join_b.store,
        &mut BoardStateValidator::new(),
        Deadline::Never,
    )
    .unwrap();
    assert!(
        pulled_b
            .state
            .projection()
            .thread(confirmed.event_id)
            .is_some()
    );

    // 2. Offline write appends locally and returns Unconfirmed without pushing.
    let offline = emit_board_event(
        &init_a.store,
        &actor,
        BoardWriteMode::Offline,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "offline post"), ())),
    )
    .unwrap();
    assert_eq!(offline.publication, BoardPublication::Unconfirmed);
    assert!(offline.publish_error.is_none());
    let pulled_b2 = pull_board(
        &join_b.store,
        &mut BoardStateValidator::new(),
        Deadline::Never,
    )
    .unwrap();
    assert!(
        pulled_b2
            .state
            .projection()
            .thread(offline.event_id)
            .is_none()
    );

    // 3. Pre-write PullOnly RemoteUnreachable falls back to local append with warning & Unconfirmed.
    let unreachable_store = store_with_failpoints(
        &home_a,
        &checkout,
        &init_a.store,
        Some("fetch.result=error(REMOTE_UNREACHABLE)"),
        None,
    );
    let fallback = emit_board_event(
        &unreachable_store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "saved while offline"), ())),
    )
    .unwrap();
    assert_eq!(fallback.publication, BoardPublication::Unconfirmed);
    assert_eq!(
        fallback.publish_error.as_ref().map(Error::code),
        Some(Code::RemoteUnreachable)
    );
    assert!(!fallback.warnings.is_empty());
    assert!(
        load_board_projection_readonly(&init_a.store)
            .unwrap()
            .thread(fallback.event_id)
            .is_some()
    );

    // 4. NoOp transaction skips appending and leaves Confirmed when online pull succeeded.
    let noop = mutate_board(
        &init_a.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok(BoardTxPlan::NoOp { output: 42usize }),
    )
    .unwrap();
    assert_eq!(noop.value, 42);
    assert!(noop.event_id.is_none());
    assert_eq!(noop.publication, BoardPublication::Confirmed);
}

#[test]
fn strict_pre_append_failures_abort_before_appending() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let settings = detached_settings(&home, &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let actor = ActorMeta::named("alice");

    // 1. Pre-cancelled context fails BEFORE appending.
    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let mut base = (*detached_settings(&home, &checkout, None)).clone();
    base.git = base.git.with_deadline(Deadline::Never, Arc::clone(&cancel));
    let cancelled_store = BoardStore::open(
        Arc::new(base),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();
    let err = emit_board_event(
        &cancelled_store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "must not append"), ())),
    )
    .unwrap_err();
    assert_eq!(err, Error::Store(beadroll_store::Error::Cancelled));
    assert!(
        load_board_projection_readonly(&init.store)
            .unwrap()
            .threads()
            .is_empty()
    );

    // 2. Endpoint validation failure (e.g. manifest missing after remote ref deletion) fails BEFORE append.
    let del = git_command()
        .arg("--git-dir")
        .arg(&remote)
        .args(["update-ref", "-d", DEFAULT_BOARD_REF])
        .output()
        .unwrap();
    assert!(del.status.success());
    let missing_err = emit_board_event(
        &init.store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "ref deleted"), ())),
    )
    .unwrap_err();
    assert!(matches!(missing_err, Error::ManifestMissing(_)));
    assert!(
        load_board_projection_readonly(&init.store)
            .unwrap()
            .threads()
            .is_empty()
    );

    // 3. WorkspaceMismatch failpoint fails BEFORE append.
    let mismatch_store = store_with_failpoints(
        &home,
        &checkout,
        &init.store,
        Some("fetch.result=error(WORKSPACE_MISMATCH)"),
        None,
    );
    let mismatch_err = emit_board_event(
        &mismatch_store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "mismatch"), ())),
    )
    .unwrap_err();
    assert_eq!(mismatch_err.code(), Code::WorkspaceMismatch);
    assert!(
        load_board_projection_readonly(&init.store)
            .unwrap()
            .threads()
            .is_empty()
    );
}

#[test]
fn post_append_cache_failure_and_push_uncertain_preserve_saved_id() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let settings = detached_settings(&home, &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let actor = ActorMeta::named("alice");

    // 1. Replace board-projection with a directory so post-append cache save fails, yet ID is preserved
    //    and online publish still confirms cleanly!
    std::fs::create_dir(board_projection_path(&init.store)).unwrap();
    let cached_store = store_with_failpoints(&home, &checkout, &init.store, None, Some("b1"));
    let out1 = emit_board_event(
        &cached_store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "survives cache dir"), ())),
    )
    .unwrap();
    assert_eq!(out1.publication, BoardPublication::Confirmed);
    assert!(
        out1.warnings
            .iter()
            .any(|w| w.message.contains("board-projection cache")),
        "expected cache save warning, got {:?}",
        out1.warnings
    );
    assert!(
        load_board_projection_readonly(&init.store)
            .unwrap()
            .thread(out1.event_id)
            .is_some()
    );
    std::fs::remove_dir(board_projection_path(&init.store)).unwrap();

    // 2. Post-append board.after-append failure preserves saved ID and still runs Exchange.
    let after_store = store_with_failpoints(
        &home,
        &checkout,
        &init.store,
        Some("board.after-append@nth(1)=error(IO)"),
        Some("b1"),
    );
    let out2 = emit_board_event(
        &after_store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "survives post-append error"), ())),
    )
    .unwrap();
    assert_eq!(out2.publication, BoardPublication::Confirmed);
    assert!(
        out2.warnings
            .iter()
            .any(|w| w.message.contains("post-append cache refresh")),
        "expected post-append warning, got {:?}",
        out2.warnings
    );

    // 3. Push reply failure leaves publication = Unknown while preserving saved ID.
    let uncertain_store = store_with_failpoints(
        &home,
        &checkout,
        &init.store,
        Some("push.reply=fail-reply"),
        None,
    );
    let out3 = emit_board_event(
        &uncertain_store,
        &actor,
        BoardWriteMode::Online,
        Deadline::Never,
        |_, _| Ok((open_op("alpha", "uncertain push"), ())),
    )
    .unwrap();
    assert_eq!(out3.publication, BoardPublication::Unknown);
    assert!(out3.publish_error.is_some());
    assert!(
        load_board_projection_readonly(&init.store)
            .unwrap()
            .thread(out3.event_id)
            .is_some()
    );
}

#[test]
fn cancellation_after_push_starts_returns_unknown_and_preserves_saved_id() {
    let dir = TestDir::new();
    let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
    let checkout = init_sha1_checkout(dir.path());
    let home = dir.path().join("home");
    let settings = detached_settings(&home, &checkout, None);
    let init = init_board(settings, default_init_req(&remote, &checkout)).unwrap();
    let actor = ActorMeta::named("alice");

    let shim_dir = dir.path().join("git-shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let push_started = dir.path().join("push-started");
    let real_git = beadroll_test_support::git_on_path();
    let shim = shim_dir.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"push\" ]; then\n\
                 echo $$ > \"{}\"\n\
                 sleep 30\n\
               fi\n\
             done\n\
             exec \"{}\" \"$@\"\n",
            push_started.display(),
            real_git.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cancel = Arc::new(Cancel::new().unwrap());
    let mut base = (*detached_settings(&home, &checkout, None)).clone();
    let mut vars = base.git.vars().clone();
    let mut path_val = OsString::from(shim_dir.as_os_str());
    path_val.push(":");
    path_val.push(std::env::var_os("PATH").unwrap_or_default());
    vars.insert(OsString::from("PATH"), path_val);
    base.git = base.git.with_vars(vars).unwrap().with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let cancel_store = BoardStore::open(
        Arc::new(base),
        init.store.dir_name(),
        &init.store.initial_binding().generation,
    )
    .unwrap();

    let (result, ()) = alongside(
        || {
            emit_board_event(
                &cancel_store,
                &actor,
                BoardWriteMode::Online,
                Deadline::after(Duration::from_secs(30)),
                |_, _| Ok((open_op("alpha", "cancel during push"), ())),
            )
        },
        |done| {
            wait_until("push starts", Duration::from_secs(10), || {
                done() || push_started.exists()
            });
            cancel.cancel();
        },
    );

    let outcome = result.expect("durable append must return Ok even when cancelled mid-push");
    assert_eq!(outcome.publication, BoardPublication::Unknown);
    assert_eq!(
        outcome.publish_error,
        Some(Error::Store(beadroll_store::Error::Cancelled))
    );
    assert!(
        load_board_projection_readonly(&init.store)
            .unwrap()
            .thread(outcome.event_id)
            .is_some(),
        "saved event ID must remain durable locally after mid-push cancellation"
    );
}
