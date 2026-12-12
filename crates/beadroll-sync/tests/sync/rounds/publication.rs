use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::Int;
use beadroll_store::{Endpoint, pending_files};
use beadroll_sync::{Error, Mode, NetworkMode, Tx, synchronise, unpublished_count};
use beadroll_test_support::{Machine, skipped_as_root};

use super::{damage_tip, set_title_and_claim};
use crate::support::{
    Gate, RestoreMode, actor, alongside, claim_command, coordinated, sandbox, shared_issue, text,
    workspace,
};

fn set_title_and_claim_if_needed(tx: &mut Tx<'_>, mode: Mode, key: &str) -> Result<Mode, Error> {
    let (st, mut emitter) = tx.lend()?;
    let issue = st.resolve(key).expect("issue");
    if issue.title() == "after" {
        return Ok(mode);
    }
    set_title_and_claim(&mut emitter, issue.uid(), mode)
}

#[test]
fn a_mixed_write_that_rebuilds_and_becomes_a_noop_stays_marked_unpublished() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "before");
    let before_tip = sandbox.journal_tip();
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

    let synced =
        synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync publishes edit");
    assert_eq!(synced.pushed, 1);
    assert!(!ws.wrote());
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
}

#[test]
fn a_mixed_write_published_by_a_fence_clears_unpublished_before_a_noop_rebuild() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "before");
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

#[test]
fn an_ownership_fence_saves_published_counts_when_the_following_build_is_a_noop() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let other = a.create("interrupted");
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
    assert_eq!(pending_files(&interrupted).unwrap().len(), 1);

    let before_tip = sandbox.journal_tip();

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
    assert!(pending_files(&noop).unwrap().is_empty());
    let added = sandbox.origin_git([
        "rev-list",
        "--count",
        &format!("{before_tip}..refs/beads/journal"),
    ]);
    assert_eq!(
        added.trim(),
        "1",
        "the fence commit must be the only new commit on the remote"
    );
    let subject = sandbox.origin_git(["log", "-1", "--format=%s", "refs/beads/journal"]);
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

#[test]
fn an_ownership_fence_saves_published_counts_even_when_pending_cleanup_fails() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let other = a.create("interrupted");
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
    assert_eq!(pending_files(&interrupted).unwrap().len(), 1);
    assert_eq!(
        a.bead(["info"]).expect("info")["unpublished"].as_i64(),
        Some(1)
    );

    let before_tip = sandbox.journal_tip();
    let ws = workspace(&a, sandbox.origin(), &[]);
    let pending = ws.dir.join("pending");
    let error = {
        let _restore = RestoreMode::set(&pending, 0o500);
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
    let added = sandbox.origin_git([
        "rev-list",
        "--count",
        &format!("{before_tip}..refs/beads/journal"),
    ]);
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

#[test]
fn an_ownership_fence_proceeds_when_post_fence_count_bookkeeping_fails() {
    if skipped_as_root("chmod 0000 on events/ does not block listing as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let other = a.create("interrupted");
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
    assert_eq!(pending_files(&interrupted).unwrap().len(), 1);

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
    assert!(pending_files(&ws).unwrap().is_empty());
}

#[test]
fn a_mixed_write_failing_after_confirm_clears_unpublished_once_pushed() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "before");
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
