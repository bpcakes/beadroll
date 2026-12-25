use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_core::op::OpName;
use beadroll_git::{Cancel, Deadline, Oid, PushOutcome, SessionError};
use beadroll_store::{
    Endpoint, Error as StoreError, MetadataRead, RemoteSource, Workspace, pending_files,
    receipt_files,
};
use beadroll_test_support::{
    Sandbox, alongside, built_bead, git_on_path, shell_quoted, wait_until,
};

use super::helpers::warm_up;
use super::{Helpers, Link, PublishFailure, PublishMode, write::BlobUse};
use crate::testing::{command_request, origin_link, settings_in, store, workspace};
use crate::{Error, ExchangeOutcome};

const STALL: &str = r#"#!/bin/sh
echo "$*" >> "$LOG"
read -r request || exit 1
case "$1 $2" in
    "cat-file --batch-command") printf '%s blob 7\ncon' "$OID" ;;
    "update-ref --stdin")
        while [ "$request" != commit ]; do read -r request || exit 1; done
        printf 'start: ok\ncommit: o'
        ;;
    "hash-object -w"|"mktree --batch") printf '0123' ;;
    *) exit 1 ;;
esac
echo $$ > "$READY"
read -r next
"#;

fn stalled(command: &str, request: impl FnOnce(&mut Link<'_>, &Oid) -> Result<(), Error>) {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "test");
    let mut link = origin_link(&sandbox, &ws);
    let oid = Oid::parse(&"a".repeat(40)).unwrap();
    let log = sandbox.root().join("spawns");
    let ready = sandbox.root().join("partial");
    let mut vars = link.env.vars().clone();
    vars.insert("PATH".into(), sandbox.git_shim("bin", STALL));
    vars.insert("LOG".into(), log.clone().into());
    vars.insert("READY".into(), ready.clone().into());
    vars.insert("OID".into(), oid.as_str().into());
    // Leave the one-shot environment live so a mistaken fallback would enter the log.
    link.env = link.env.with_vars(vars).unwrap();
    let cancel = Arc::new(Cancel::new().unwrap());
    let env = link.env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    link.helpers = Helpers::new(&env);
    let (answer, ()) = alongside(
        || request(&mut link, &oid),
        |finished| {
            wait_until("a partial git reply", Duration::from_secs(10), || {
                finished() || ready.exists()
            });
            cancel.cancel();
        },
    );
    assert!(ready.exists(), "{command}: {answer:?}");
    assert_eq!(answer, Err(Error::Store(StoreError::Cancelled)));
    assert_eq!(
        std::fs::read_to_string(log).unwrap(),
        format!("{command}\n")
    );
}

#[test]
fn cancelling_a_partial_object_body_never_starts_cat_file_again() {
    stalled("cat-file --batch-command", |link, oid| {
        link.blob(oid, oid).map(drop)
    });
}

#[test]
fn cancelling_a_partial_commit_acknowledgement_never_replays_update_ref() {
    stalled("update-ref --stdin", |link, oid| {
        link.keep_fetched(oid, "refs/beads/mine")
    });
    stalled("update-ref --stdin", |link, oid| link.keep_published(oid));
}

#[test]
fn cancelling_a_partial_object_id_never_retries_the_hash_or_tree_write() {
    stalled("hash-object -w --no-filters --stdin-paths", |link, _| {
        link.blob_of(b"body".to_vec()).map(drop)
    });
    stalled("mktree --batch", |link, _| {
        link.make_tree(String::new()).map(drop)
    });
}

#[test]
fn every_helper_fallback_propagates_expiry_and_cancellation_without_spawning() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "test");
    let mut link = origin_link(&sandbox, &ws);
    let segment = ws.dir.join("events/00000001");
    std::fs::create_dir_all(&segment).unwrap();
    std::fs::write(segment.join("000001.jsonl"), b"{}\n").unwrap();
    let oid = Oid::parse(&"b".repeat(40)).unwrap();
    let log = sandbox.root().join("spawns");
    let mut vars = link.env.vars().clone();
    vars.insert("LOG".into(), log.clone().into());
    vars.insert(
        "PATH".into(),
        sandbox.git_shim("bin", "#!/bin/sh\necho \"$*\" >> \"$LOG\"\nexit 1\n"),
    );
    link.env = link.env.with_vars(vars).unwrap();
    let cancel = Arc::new(Cancel::new().unwrap());
    let expired = link
        .env
        .with_deadline(Deadline::At(Instant::now()), Arc::clone(&cancel));
    link.helpers = Helpers::new(&expired);
    for failure in [StoreError::Timeout, StoreError::Cancelled] {
        let expected = Err(Error::Store(failure));
        for result in [
            link.fetched_tip("mine").map(drop),
            link.manifest(&oid).map(drop),
            link.walk_tip(&oid).map(drop),
            link.blob(&oid, &oid).map(drop),
            link.blob_bounded(&oid, &oid, 32).map(drop),
            link.tip_tree(&oid).map(drop),
            link.local_blobs(BlobUse::Publication).map(drop),
            link.blob_of(Vec::new()).map(drop),
            link.make_tree(String::new()).map(drop),
            link.keep_fetched(&oid, "refs/beads/mine"),
            link.keep_published(&oid),
        ] {
            assert_eq!(result, expected);
        }
        assert!(!log.exists());
        cancel.cancel();
    }
}

#[test]
fn publishes_and_warm_up_propagate_cancellation_and_expiry() {
    assert_eq!(warm_up(Ok(())), Ok(()));
    assert_eq!(warm_up(Err(SessionError::Broken)), Ok(()));
    assert_eq!(
        warm_up(Err(SessionError::Cancelled)),
        Err(Error::Store(StoreError::Cancelled))
    );
    assert_eq!(
        warm_up(Err(SessionError::Timeout)),
        Err(Error::Store(StoreError::Timeout))
    );

    let sandbox = Sandbox::new(built_bead());
    let base = settings_in(&sandbox, &[]);
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut settings = (*base).clone();
    settings.git = settings
        .git
        .with_deadline(Deadline::At(Instant::now()), Arc::clone(&cancel));
    let ws = workspace(&Arc::new(settings), "test", None);
    let endpoint = Endpoint::at(sandbox.origin()).unwrap();
    assert_eq!(
        Link::publishes(&ws, &endpoint),
        Err(Error::Store(StoreError::Timeout))
    );
    cancel.cancel();
    assert_eq!(
        Link::publishes(&ws, &endpoint),
        Err(Error::Store(StoreError::Cancelled))
    );
}

#[test]
fn backoff_and_fetch_retry_wake_immediately_on_cancellation() {
    let sandbox = Sandbox::new(built_bead());
    let base = settings_in(&sandbox, &[]);
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut settings = (*base).clone();
    settings.git = settings
        .git
        .with_deadline(Deadline::At(Instant::now()), Arc::clone(&cancel));
    assert_eq!(
        crate::synchronise::pause(10, &settings),
        Err(Error::Store(StoreError::Timeout))
    );
    cancel.cancel();
    settings.git = base.git.with_deadline(Deadline::Never, cancel);
    assert_eq!(
        crate::synchronise::pause(10, &settings),
        Err(Error::Store(StoreError::Cancelled))
    );

    // Fetch retry backoff also aborts cleanly when cancelled.
    let ws = workspace(&base, "fetch-retry", None);
    let mut link = origin_link(&sandbox, &ws);
    let log = sandbox.root().join("fetch-log");
    let mut vars = link.env.vars().clone();
    let real_git = shell_quoted(git_on_path());
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = fetch ]; then\n  echo fetch >> \"$LOG\"\n  if [ \"$(wc -l < \"$LOG\")\" -ge 5 ]; then kill -STOP $$; fi\n  echo \"error: cannot lock ref 'refs/beads/fetch/other'\" >&2\n  exit 1\nfi\nexec {real_git} \"$@\"\n"
    );
    vars.insert("PATH".into(), sandbox.git_shim("fetch-bin", &script));
    vars.insert("LOG".into(), log.clone().into());
    let fresh_cancel = Arc::new(Cancel::new().unwrap());
    link.env = link.env.with_vars(vars).unwrap().with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&fresh_cancel),
    );
    link.helpers = Helpers::new(&link.env);
    let (fetched, ()) = alongside(
        || link.fetch(),
        |finished| {
            wait_until("first fetch retry", Duration::from_secs(10), || {
                finished() || log.exists()
            });
            fresh_cancel.cancel();
        },
    );
    assert_eq!(fetched, Err(Error::Store(StoreError::Cancelled)));
}

#[test]
fn cancellation_during_keep_published_still_confirms_an_accepted_push() {
    let sandbox = Sandbox::new(built_bead());
    let [machine] = sandbox.machines(["a"]);
    let machine = machine.initialized("t");
    let ws = crate::testing::machine_workspace(&sandbox, &machine, "backoff@always=skip");
    let mut link = origin_link(&sandbox, &ws);
    let tip = link.fetch().unwrap();
    let _ = link.merge(tip.as_ref()).unwrap();

    // Point only the Refs helper at a stalling shim so the push itself succeeds on origin.
    let ready = sandbox.root().join("keep-pub-ready");
    let mut vars = link.env.vars().clone();
    vars.insert("PATH".into(), sandbox.git_shim("refs-bin", STALL));
    vars.insert("LOG".into(), sandbox.root().join("refs-log").into());
    vars.insert("READY".into(), ready.clone().into());
    vars.insert("OID".into(), "a".repeat(40).into());
    let cancel = Arc::new(Cancel::new().unwrap());
    let stalling_env = link.env.with_vars(vars).unwrap().with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    link.helpers.refs = beadroll_git::Refs::new(&stalling_env);
    let (published, ()) = alongside(
        || link.publish_with_projection(tip.as_ref(), "sync", None, PublishMode::Fence, None, None),
        |finished| {
            wait_until("keep_published stall", Duration::from_secs(10), || {
                finished() || ready.exists()
            });
            cancel.cancel();
        },
    );
    assert!(ready.exists());
    assert!(matches!(published, Ok(PushOutcome::Ok)));
    assert!(link.last_commit.is_some());
}

/// Cancels a claim while its push is on its way, and returns what the claim then answers.
fn claim_cancelled_in_push(sandbox: &Sandbox, base: &Workspace, thread: &str, key: &str) -> Error {
    let push_log = sandbox.root().join("push-log");
    let push_ready = sandbox.root().join("push-ready");
    let real_git = shell_quoted(git_on_path());
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = push ]; then\n  echo push >> \"$PUSH_LOG\"\n  : > \"$PUSH_READY\"\n  kill -STOP $$\nfi\nexec {real_git} \"$@\"\n"
    );
    let mut vars = base.settings.git.vars().clone();
    vars.insert("PATH".into(), sandbox.git_shim("push-bin", &script));
    vars.insert("PUSH_LOG".into(), push_log.clone().into());
    vars.insert("PUSH_READY".into(), push_ready.clone().into());
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut settings = (*base.settings).clone();
    settings.git = settings.git.with_vars(vars).unwrap().with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let ws = Workspace::new(
        Arc::new(settings),
        &base.id,
        base.name.clone(),
        base.origin.clone(),
        base.config.clone(),
    )
    .unwrap();
    let (result, ()) = alongside(
        || claim(&ws, thread, key),
        |finished| {
            wait_until("push to start", Duration::from_secs(10), || {
                finished() || push_ready.exists()
            });
            cancel.cancel();
        },
    );
    assert!(push_ready.exists());
    assert_eq!(std::fs::read_to_string(&push_log).unwrap(), "push\n");
    result.unwrap_err()
}

fn claim(ws: &Workspace, thread: &str, key: &str) -> Result<(), Error> {
    let (actor, signature) = command_request(thread, &format!("claim {key}"));
    let online = crate::NetworkMode::Online;
    crate::coordinated(ws, &actor, online, None, &signature, |tx, mode| {
        let uid = tx.state()?.resolve(key).expect("issue uid").uid();
        let data = Fields::new().with("mode", mode.as_str()).into_object();
        tx.attempt().emit(OpName::Claim, Some(uid), data, None)?;
        Ok(())
    })
    .map(drop)
}

#[test]
fn interrupted_ownership_push_keeps_pending_files_and_does_not_retry() {
    let sandbox = Sandbox::new(built_bead());
    let [machine] = sandbox.machines(["a"]);
    let machine = machine.initialized("t");
    let key = machine.create("claim me");
    let ws = crate::testing::machine_workspace(&sandbox, &machine, "backoff@always=skip");
    let error = claim_cancelled_in_push(&sandbox, &ws, "t1", &key);
    assert_eq!(error, Error::Store(StoreError::Cancelled));
    assert!(
        !pending_files(&ws).unwrap().is_empty(),
        "interrupted push must retain pending attempt"
    );
    assert!(
        !receipt_files(&ws).unwrap().is_empty(),
        "interrupted push must retain command receipt"
    );
}

#[test]
fn a_recognized_claim_interrupted_in_its_fence_answers_that_it_was_cancelled() {
    let sandbox = Sandbox::new(built_bead());
    let machine = crate::testing::this_build(&sandbox, "a").initialized("t");
    let [key, other] = ["accepted", "pending"].map(|title| machine.create(title));
    let faults = "ownership.after-confirm=error(IO)";
    let fails = crate::testing::machine_workspace(&sandbox, &machine, faults);
    assert_eq!(claim(&fails, "t1", &key).unwrap_err().code(), Code::Io);
    let dies = machine.cmd(["claim", &other]).thread("t2");
    let dies = dies.failpoints("ownership.before-publish=exit(98)");
    dies.run().assert_exit(98);

    let ws = crate::testing::machine_workspace(&sandbox, &machine, "backoff@always=skip");
    let error = claim_cancelled_in_push(&sandbox, &ws, "t1", &key);
    assert_eq!(error, Error::Store(StoreError::Cancelled));
    assert_eq!(pending_files(&ws).unwrap().len(), 1, "the other thread's");
    assert_eq!(receipt_files(&ws).unwrap().len(), 2);
}

#[test]
fn interrupted_maintenance_preserves_metadata_and_handles_auto_publish() {
    let sandbox = Sandbox::new(built_bead());
    let [machine] = sandbox.machines(["a"]);
    let machine = machine.initialized("t");
    let sub = machine.checkout().join("nested/sub");
    std::fs::create_dir_all(&sub).unwrap();
    // Configure a named non-origin remote pointing to a relative path so both is_origin_chosen
    // and toplevel-anchored published_to would fail if evaluated after cancellation.
    let origin_rel = std::path::Path::new("..").join(sandbox.origin().file_name().unwrap());
    machine.git(&["remote", "add", "backup", origin_rel.to_str().unwrap()]);
    machine.bead(["create", "before-repack", "--offline"]);

    let repack_ready = sandbox.root().join("repack-ready");
    let real_git = shell_quoted(git_on_path());
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = repack ]; then\n  : > \"$REPACK_READY\"\n  kill -STOP $$\nfi\nexec {real_git} \"$@\"\n"
    );
    let base_ws = beadroll_test_support::store::workspace(
        &machine,
        sandbox.origin(),
        &[("BEAD_REPACK_LOOSE", "1")],
    );
    let mut vars = base_ws.settings.git.vars().clone();
    vars.insert("PATH".into(), sandbox.git_shim("repack-bin", &script));
    vars.insert("REPACK_READY".into(), repack_ready.clone().into());
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut settings = (*base_ws.settings).clone();
    settings.cwd = sub;
    settings.git = settings
        .git
        .with_vars(vars)
        .unwrap()
        .with_dir(settings.cwd.clone())
        .with_deadline(
            Deadline::after(Duration::from_secs(30)),
            Arc::clone(&cancel),
        );
    let ws = beadroll_store::Workspace::new(
        Arc::new(settings),
        &base_ws.id,
        base_ws.name.clone(),
        base_ws.origin.clone(),
        base_ws.config.clone(),
    )
    .unwrap();
    let endpoint = ws
        .resolve_endpoint(std::ffi::OsStr::new("backup"), RemoteSource::Typed)
        .unwrap();
    let expected_published_to = beadroll_store::published_to(&ws, &endpoint);
    let (attempt, ()) = alongside(
        || crate::synchronise_into(&ws, &endpoint),
        |finished| {
            wait_until("repack to start", Duration::from_secs(10), || {
                finished() || repack_ready.exists()
            });
            cancel.cancel();
        },
    );
    assert!(repack_ready.exists());
    assert_eq!(
        attempt.outcome.unwrap_err(),
        Error::Store(StoreError::Cancelled)
    );
    assert_eq!(attempt.failure_kind, crate::SyncFailureKind::AfterPublish);
    let meta = ws.metadata(MetadataRead::Strict).unwrap();
    assert_eq!(meta.value("published_to"), Some(&expected_published_to));
    assert_eq!(meta.value("remote"), Some(&Value::from("backup")));
    assert!(meta.published().is_some());

    // Automatic post-write publication treats an already-confirmed push as Synchronized even if
    // subsequent optional maintenance is interrupted.
    let _ = std::fs::remove_file(&repack_ready);
    machine.bead(["create", "auto-publish-repack", "--offline"]);
    let cancel2 = Arc::new(Cancel::new().unwrap());
    let mut settings2 = (*ws.settings).clone();
    settings2.git = base_ws
        .settings
        .git
        .with_vars(ws.settings.git.vars().clone())
        .unwrap()
        .with_dir(ws.settings.cwd.clone())
        .with_deadline(
            Deadline::after(Duration::from_secs(30)),
            Arc::clone(&cancel2),
        );
    let ws2 = beadroll_store::Workspace::new(
        Arc::new(settings2),
        &ws.id,
        ws.name.clone(),
        ws.origin.clone(),
        ws.config.clone(),
    )
    .unwrap();
    let (outcome, ()) = alongside(
        || crate::publish_exchange_to(&ws2, &endpoint),
        |finished| {
            wait_until("second repack to start", Duration::from_secs(10), || {
                finished() || repack_ready.exists()
            });
            cancel2.cancel();
        },
    );
    assert!(repack_ready.exists());
    assert_eq!(outcome, ExchangeOutcome::Synchronized);
}

#[test]
fn interrupted_tree_build_does_not_forget_blobs_or_retry() {
    let sandbox = Sandbox::new(built_bead());
    let [machine] = sandbox.machines(["a"]);
    let machine = machine.initialized("t");
    let ws = crate::testing::machine_workspace(&sandbox, &machine, "backoff@always=skip");
    let mut link = origin_link(&sandbox, &ws);
    let tip = link.fetch().unwrap();
    let _ = link.merge(tip.as_ref()).unwrap();
    // Seed memo/known blobs first.
    let _ = link.local_blobs(BlobUse::Publication).unwrap();
    let hashed_before = link.hashed.len();
    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let cancelled = link.env.with_deadline(Deadline::Never, cancel);
    link.helpers.trees = beadroll_git::Trees::new(&cancelled);
    let err = link
        .publish_with_projection(tip.as_ref(), "sync", None, PublishMode::Fence, None, None)
        .unwrap_err();
    assert!(matches!(
        err,
        PublishFailure::BeforePush(Error::Store(StoreError::Cancelled))
    ));
    assert_eq!(
        link.hashed.len(),
        hashed_before,
        "interrupted tree build must not forget blobs or re-hash them"
    );
    // Confirm the memo/known blob cache survived intact.
    let _ = link.local_blobs(BlobUse::Publication).unwrap();
    assert_eq!(link.hashed.len(), hashed_before);
}
