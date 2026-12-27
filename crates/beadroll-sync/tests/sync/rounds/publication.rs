use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::Int;
use beadroll_store::{Actor, pending_files};
use beadroll_sync::{Error, Mode, Tx, unpublished_count};
use beadroll_test_support::{Machine, Sandbox, skipped_as_root};

use super::{damage_during, damage_gates, set_title_and_claim};
use crate::support::{
    Gate, RestoreMode, actor, alongside, claim, claim_command, coordinated, coordinated_at,
    sandbox, shared_issue, sync_at, text, tracker, workspace,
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
    let (gates, faults) = damage_gates(&sandbox, ["publish.before"]);
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let actor = actor(&a);
    let result = damage_during(&ws, &before_tip, gates, || {
        coordinated(&ws, &actor, "mixed-rebuild-noop", |tx, mode| {
            set_title_and_claim_if_needed(tx, mode, &key)
        })
    });
    assert_eq!(result.expect("rebuilt round succeeds"), Mode::Online);
    assert!(
        ws.wrote(),
        "sequential edit appended on round 1 was never published and must stay marked unpublished"
    );
    b.sync();
    assert_eq!(text(&b.show(&key)["title"]), "before");

    let synced = sync_at(&ws, sandbox.origin()).expect("sync publishes edit");
    assert_eq!(synced.pushed, 1);
    assert!(!ws.wrote());
    b.sync();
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
    let mode = coordinated(&ws, &actor, "mixed-fence-noop", |tx, mode| {
        set_title_and_claim_if_needed(tx, mode, &key)
    })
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
    b.sync();
    assert_eq!(text(&b.show(&key)["title"]), "after");
}

fn leave_pending_claim(sandbox: &Sandbox, a: &Machine, actor: &Actor, key: &str) {
    let interrupted = workspace(
        a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            "publish.result@always=error(REMOTE_UNREACHABLE)",
        )],
    );
    assert!(claim_command(&interrupted, actor, key).is_err());
    assert_eq!(pending_files(&interrupted).unwrap().len(), 1);
}

#[test]
fn an_ownership_fence_saves_published_counts_when_the_following_build_is_a_noop() {
    let sandbox = sandbox();
    let (a, b, other) = shared_issue(&sandbox, "interrupted");
    let actor = actor(&a);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let offline_key = a.create_with("offline edit", &["--offline"]);
    assert_eq!(
        unpublished_count(&ws).expect("unpublished before fence"),
        Some(Int::from(1))
    );
    assert_eq!(a.info()["unpublished"].as_i64(), Some(1));

    leave_pending_claim(&sandbox, &a, &actor, &other);

    let before_tip = sandbox.journal_tip();

    let noop = workspace(&a, sandbox.origin(), &[]);
    let mode = coordinated(&noop, &actor, "noop-after-fence", |_, mode| Ok(mode))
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
        a.info().get("unpublished").is_none(),
        "bead info must omit `unpublished` once the fence saved published counts"
    );
    b.sync();
    assert_eq!(text(&b.show(&offline_key)["title"]), "offline edit");
    assert!(b.show(&other).get("claim").is_none());
}

#[test]
fn an_ownership_fence_saves_published_counts_even_when_pending_cleanup_fails() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let (a, b, other) = shared_issue(&sandbox, "interrupted");
    let actor = actor(&a);
    let offline_key = a.create_with("offline edit", &["--offline"]);
    leave_pending_claim(&sandbox, &a, &actor, &other);
    assert_eq!(a.info()["unpublished"].as_i64(), Some(1));

    let before_tip = sandbox.journal_tip();
    let ws = workspace(&a, sandbox.origin(), &[]);
    let pending = ws.dir.join("pending");
    let error = {
        let _restore = RestoreMode::set(&pending, 0o500);
        coordinated(&ws, &actor, "fence-cleanup-fails", |_, mode| Ok(mode))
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
        a.info().get("unpublished").is_none(),
        "fresh bead info must see zero unpublished events after accepted fence"
    );
    b.sync();
    assert_eq!(text(&b.show(&offline_key)["title"]), "offline edit");
}

#[test]
fn an_ownership_fence_proceeds_when_post_fence_count_bookkeeping_fails() {
    if skipped_as_root("chmod 0000 on events/ does not block listing as root") {
        return;
    }
    let (sandbox, a) = tracker();
    let other = a.create("interrupted");
    let actor = actor(&a);
    leave_pending_claim(&sandbox, &a, &actor, &other);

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
            coordinated(&ws, &actor, "fence-count-bookkeeping", |_, mode| {
                ran_builder = true;
                Ok(mode)
            })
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

/// Claims at `remote`, where the store cannot be listed any more once the claim is confirmed.
fn claim_with_the_store_unlistable(sandbox: &Sandbox, a: &Machine, key: &str, remote: &OsStr) {
    let confirmed = Gate::new(sandbox, &format!("confirmed-{key}"));
    let faults = confirmed.at("ownership.after-confirm");
    let ws = workspace(a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let actor = actor(a);
    let restore = RestoreMode(ws.events_dir.clone(), 0o700);
    let (result, unlisted) = alongside(
        || {
            coordinated_at(&ws, &actor, Some(remote), "claim-unlisted", |tx, mode| {
                claim(tx, mode, key)
            })
        },
        |done| {
            confirmed.meet(done, || {
                let unlistable = std::fs::Permissions::from_mode(0o000);
                std::fs::set_permissions(&ws.events_dir, unlistable).unwrap();
            })
        },
    );
    drop(restore);
    assert!(unlisted.is_some(), "the claim was never confirmed");
    assert_eq!(result.expect("the claim stands"), Mode::Online);
}

/// Everything there is was published with the claim, and the next offline write is not.
#[track_caller]
fn assert_only_later_writes_are_unpublished(a: &Machine) {
    assert_eq!(a.info().get("unpublished"), None);
    a.create_with("written offline", &["--offline"]);
    assert_eq!(a.info()["unpublished"].as_i64(), Some(1));
}

#[test]
fn an_accepted_claim_remembers_its_remote_though_the_store_cannot_be_listed_any_more() {
    if skipped_as_root("chmod 0000 on events/ does not block listing as root") {
        return;
    }
    let (sandbox, a) = tracker();
    let key = a.create("claimed at the mirror");
    let mirror = sandbox.bare("mirror.git");
    let before_tip = sandbox.journal_tip();
    claim_with_the_store_unlistable(&sandbox, &a, &key, mirror.as_os_str());

    assert_eq!(a.info()["remote"].as_str(), mirror.to_str());
    assert!(a.show(&key).get("claim").is_some());
    assert_only_later_writes_are_unpublished(&a);
    a.create("goes where the claim went");
    assert_eq!(sandbox.journal_tip(), before_tip);
}

#[test]
fn a_claim_notes_what_it_published_though_the_store_cannot_be_listed_any_more() {
    if skipped_as_root("chmod 0000 on events/ does not block listing as root") {
        return;
    }
    let sandbox = sandbox();
    let [a] = sandbox.machines(["a"]);
    a.bead(["init", "--prefix", "t", "--offline"]);
    let first = a.create_with("claimed at once", &["--offline"]);
    claim_with_the_store_unlistable(&sandbox, &a, &first, sandbox.origin().as_os_str());
    assert_only_later_writes_are_unpublished(&a);

    let second = a.create("claimed once there is something to compare with");
    claim_with_the_store_unlistable(&sandbox, &a, &second, sandbox.origin().as_os_str());
    assert_only_later_writes_are_unpublished(&a);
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
    let error = coordinated(&ws, &actor, "mixed-after-confirm", |tx, mode| {
        set_title_and_claim_if_needed(tx, mode, &key)
    })
    .expect_err("after-confirm failpoint returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(ws.committed());
    assert!(
        !ws.wrote(),
        "the accepted push already published both the sequential edit and the claim"
    );
    b.sync();
    assert_eq!(text(&b.show(&key)["title"]), "after");
    assert!(b.show(&key).get("claim").is_some());
}
