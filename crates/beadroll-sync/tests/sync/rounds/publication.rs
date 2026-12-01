//! Publication-state tracking across mixed sequential/ownership coordinated commands: sequential
//! appends mark the workspace unpublished immediately, and any successful push (direct, fence, or
//! recovered) clears the flag before fallible local cleanup.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::{Int, Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, pending_files};
use beadroll_sync::{Error, Mode, NetworkMode, Tx, coordinated, synchronise, unpublished_count};
use beadroll_test_support::{Machine, git, skipped_as_root};

use super::damage_tip;
use crate::support::{Gate, actor, alongside, claim_command, sandbox, text, workspace};

/// Emits a sequential title change (`"after"`) plus a claim only when the title is still
/// `"before"`; a later round that observes `"after"` already applied emits nothing.
fn set_title_and_claim_if_needed(tx: &mut Tx<'_>, mode: Mode, key: &str) -> Result<Mode, Error> {
    let (st, mut emitter) = tx.lend()?;
    let issue = st.resolve(key).expect("issue");
    if issue.title() == "after" {
        return Ok(mode);
    }
    let uid = issue.uid().to_string();
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from("after"));
    let mut set_data = Object::new();
    set_data.insert("fields".into(), Value::from(fields));
    emitter.emit(OpName::Set, Some(&uid), set_data, None)?;
    let mut claim_data = Object::new();
    claim_data.insert("mode".into(), Value::from(mode.as_str()));
    claim_data.insert("generation".into(), Value::from(1));
    emitter.emit(OpName::Claim, Some(&uid), claim_data, None)?;
    Ok(mode)
}

/// A mixed coordinated transaction appends its sequential events before attempting to publish its
/// ownership attempt. If pre-push damage rebuilds `sync.git` and the rebuilt round observes the
/// already-applied sequential edit and emits nothing, the workspace must remain marked unpublished
/// until a subsequent sync publishes that edit.
#[test]
fn a_mixed_write_that_rebuilds_and_becomes_a_noop_stays_marked_unpublished() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "before"]).unwrap()["id"]);
    b.bead(["sync"]);
    let before_tip = git(
        [
            "--git-dir",
            sandbox.origin().to_str().unwrap(),
            "rev-parse",
            "refs/beads/journal",
        ],
        None,
    )
    .trim()
    .to_owned();
    let gate = Gate::new(&sandbox, "mixed-publish");
    let faults = format!("publish.before={};backoff@always=skip", gate.action());
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let actor = actor(&a);
    let (result, met) = alongside(
        || {
            coordinated(
                &ws,
                &actor,
                NetworkMode::Online,
                None,
                "mixed-rebuild-noop",
                |tx, mode| set_title_and_claim_if_needed(tx, mode, &key),
            )
        },
        |done| gate.meet(done, || damage_tip(&ws.dir.join("sync.git"), &before_tip)),
    );
    assert!(met.is_some(), "first round reached publish.before");
    assert_eq!(result.expect("rebuilt round succeeds"), Mode::Online);
    assert!(
        ws.wrote(),
        "sequential edit appended on round 1 was never published and must stay marked unpublished"
    );
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "before");

    let synced = synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("sync publishes edit");
    assert_eq!(synced.pushed, 1);
    assert!(!ws.wrote());
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
}

/// When a mixed write's first push is uncertain and the retry's fence commit publishes the local
/// store (including the sequential edit), a rebuilt transaction that emits nothing must return
/// with `ws.wrote() == false`.
#[test]
fn a_mixed_write_published_by_a_fence_clears_unpublished_before_a_noop_rebuild() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "before"]).unwrap()["id"]);
    b.bead(["sync"]);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            "publish.result=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )],
    );
    let actor = actor(&a);
    let mode = coordinated(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        "mixed-fence-noop",
        |tx, mode| set_title_and_claim_if_needed(tx, mode, &key),
    )
    .expect("fenced retry succeeds");
    assert_eq!(mode, Mode::Online);
    assert!(ws.committed());
    assert!(
        !ws.wrote(),
        "the successful fence published the sequential edit to the remote"
    );
    assert_eq!(
        unpublished_count(&ws).expect("unpublished count"),
        Some(Int::from(0)),
        "the successful fence must also save updated published counts in meta.json"
    );
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
}

/// Restores a directory's permissions on drop so temporary test cleanup always succeeds.
struct RestoreMode(PathBuf, u32);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}

/// An offline edit followed by an interrupted claim and then a true no-op coordinated command
/// publishes the offline edit inside the fence commit alone; saving the fence's published counts
/// under the store lock ensures `bead info` and `unpublished_count` report zero unpublished events
/// afterwards.
#[test]
fn an_ownership_fence_saves_published_counts_when_the_following_build_is_a_noop() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let other = text(&a.bead(["create", "interrupted"]).unwrap()["id"]);
    let actor = actor(&a);
    let ws = workspace(&a, sandbox.origin(), &[]);
    b.bead(["sync"]);

    let offline_key = text(
        &a.bead(["create", "offline edit", "--offline"])
            .expect("offline create")["id"],
    );
    assert_eq!(
        unpublished_count(&ws).expect("unpublished before fence"),
        Some(Int::from(1))
    );
    assert_eq!(
        a.bead(["info"]).expect("info")["unpublished"].as_i64(),
        Some(1)
    );

    let interrupted = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            "publish.result@always=error(REMOTE_UNREACHABLE)",
        )],
    );
    assert!(claim_command(&interrupted, &actor, &other).is_err());
    assert_eq!(pending_files(&interrupted).len(), 1);

    let origin = sandbox.origin().to_str().unwrap();
    let before_tip = git(
        ["--git-dir", origin, "rev-parse", "refs/beads/journal"],
        None,
    )
    .trim()
    .to_owned();

    // A true no-op builder emits zero events: only the fence commit advances the remote.
    let noop = workspace(&a, sandbox.origin(), &[]);
    let mode = coordinated(
        &noop,
        &actor,
        NetworkMode::Online,
        None,
        "noop-after-fence",
        |_, mode| Ok::<_, Error>(mode),
    )
    .expect("no-op coordinated command after fence");
    assert_eq!(mode, Mode::Online);
    assert!(!noop.wrote());
    assert!(pending_files(&noop).is_empty());
    let added = git(
        [
            "--git-dir",
            origin,
            "rev-list",
            "--count",
            &format!("{before_tip}..refs/beads/journal"),
        ],
        None,
    );
    assert_eq!(
        added.trim(),
        "1",
        "the fence commit must be the only new commit on the remote"
    );
    let subject = git(
        [
            "--git-dir",
            origin,
            "log",
            "-1",
            "--format=%s",
            "refs/beads/journal",
        ],
        None,
    );
    assert!(
        subject.trim().starts_with("bead fence "),
        "unexpected commit subject: {subject}"
    );
    assert_eq!(
        unpublished_count(&noop).expect("unpublished after fence"),
        Some(Int::from(0))
    );
    assert!(
        a.bead(["info"]).expect("info").get("unpublished").is_none(),
        "bead info must omit `unpublished` once the fence saved published counts"
    );
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&offline_key)["title"]), "offline edit");
    assert!(b.show(&other).get("claim").is_none());
}

/// If a fence commit succeeds on the remote and publishes an offline edit, but removing the fenced
/// pending files fails with `IO`, the accepted fence's published counts are still saved in
/// `meta.json` while the cleanup error is surfaced.
#[test]
fn an_ownership_fence_saves_published_counts_even_when_pending_cleanup_fails() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let other = text(&a.bead(["create", "interrupted"]).unwrap()["id"]);
    let actor = actor(&a);
    b.bead(["sync"]);

    let offline_key = text(
        &a.bead(["create", "offline edit", "--offline"])
            .expect("offline create")["id"],
    );
    let interrupted = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            "publish.result@always=error(REMOTE_UNREACHABLE)",
        )],
    );
    assert!(claim_command(&interrupted, &actor, &other).is_err());
    assert_eq!(pending_files(&interrupted).len(), 1);
    assert_eq!(
        a.bead(["info"]).expect("info")["unpublished"].as_i64(),
        Some(1)
    );

    let origin = sandbox.origin().to_str().unwrap();
    let before_tip = git(
        ["--git-dir", origin, "rev-parse", "refs/beads/journal"],
        None,
    )
    .trim()
    .to_owned();
    let ws = workspace(&a, sandbox.origin(), &[]);
    let pending = ws.dir.join("pending");
    let error = {
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _restore = RestoreMode(pending, 0o700);
        coordinated(
            &ws,
            &actor,
            NetworkMode::Online,
            None,
            "fence-cleanup-fails",
            |_, mode| Ok::<_, Error>(mode),
        )
        .expect_err("pending cleanup must surface IO")
    };
    assert_eq!(error.code(), Code::Io);
    assert!(!ws.wrote(), "accepted fence cleared unpublished flag");
    let added = git(
        [
            "--git-dir",
            origin,
            "rev-list",
            "--count",
            &format!("{before_tip}..refs/beads/journal"),
        ],
        None,
    );
    assert_eq!(added.trim(), "1");
    assert_eq!(
        unpublished_count(&ws).expect("unpublished after fence"),
        Some(Int::from(0)),
        "accepted fence counts must be saved even when pending cleanup fails"
    );
    assert!(
        a.bead(["info"]).expect("info").get("unpublished").is_none(),
        "fresh bead info must see zero unpublished events after accepted fence"
    );
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&offline_key)["title"]), "offline edit");
}

/// If counting local files for `meta.json` fails with an I/O error right after a fence push
/// succeeds, that metadata bookkeeping failure must not abort the command: pending cleanup still
/// completes and `coordinated` proceeds to run its builder.
#[test]
fn an_ownership_fence_proceeds_when_post_fence_count_bookkeeping_fails() {
    if skipped_as_root("chmod 0000 on events/ does not block listing as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let other = text(&a.bead(["create", "interrupted"]).unwrap()["id"]);
    let actor = actor(&a);
    let interrupted = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            "publish.result@always=error(REMOTE_UNREACHABLE)",
        )],
    );
    assert!(claim_command(&interrupted, &actor, &other).is_err());
    assert_eq!(pending_files(&interrupted).len(), 1);

    let after_push = Gate::new(&sandbox, "fence-after-push");
    let before_tx = Gate::new(&sandbox, "fence-before-tx");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!(
                "push.after-ok={};ownership.before-transaction={}",
                after_push.action(),
                before_tx.action()
            ),
        )],
    );
    let events_dir = ws.events_dir.clone();
    let mut ran_builder = false;
    let (result, met) = alongside(
        || {
            coordinated(
                &ws,
                &actor,
                NetworkMode::Online,
                None,
                "fence-count-bookkeeping",
                |_, mode| {
                    ran_builder = true;
                    Ok::<_, Error>(mode)
                },
            )
        },
        |done| {
            let _restore = RestoreMode(events_dir.clone(), 0o700);
            let pushed = after_push.meet(done, || {
                std::fs::set_permissions(&events_dir, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            });
            let reached_tx = before_tx.meet(done, || {
                std::fs::set_permissions(&events_dir, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            });
            (pushed, reached_tx)
        },
    );
    assert!(
        met.0.is_some() && met.1.is_some(),
        "both fence-after-push and ownership.before-transaction gates reached"
    );
    assert_eq!(
        result.expect("count bookkeeping error must not abort command"),
        Mode::Online
    );
    assert!(ran_builder, "coordinated proceeded to run its builder");
    assert!(!ws.wrote());
    assert!(pending_files(&ws).is_empty());
}

/// When a mixed write's push succeeds on the remote and local post-confirm cleanup fails, the
/// workspace must already have cleared `ws.wrote()` while retaining `ws.committed()`.
#[test]
fn a_mixed_write_failing_after_confirm_clears_unpublished_once_pushed() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "before"]).unwrap()["id"]);
    b.bead(["sync"]);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    let actor = actor(&a);
    let error = coordinated(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        "mixed-after-confirm",
        |tx, mode| set_title_and_claim_if_needed(tx, mode, &key),
    )
    .expect_err("after-confirm failpoint returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(ws.committed());
    assert!(
        !ws.wrote(),
        "the accepted push already published both the sequential edit and the claim"
    );
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
    assert!(b.show(&key).get("claim").is_some());
}
