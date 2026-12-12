use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::{Format, Int, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, glob_ending, pending_files};
use beadroll_sync::{
    CoordinatedOrigin, Mode, NetworkMode, coordinated_until_answered, synchronise,
    unpublished_count,
};
use beadroll_test_support::{Machine, json, skipped_as_root};

use crate::support::{
    Gate, RestoreMode, actor, alongside, claim_command, coordinated, sandbox, text, workspace,
    write_older_receipt,
};

#[test]
fn a_confirmed_attempts_receipt_recovers_commitment_without_another_transaction() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    let error = claim_command(&ws, &actor, &key).expect_err("stopped after confirmation");
    assert_eq!(error.code(), Code::Io);
    assert_eq!(ws.settings.failpoints.hits("ownership.after-confirm"), 1);
    assert!(ws.committed(), "the error does not undo confirmation");
    assert!(
        !ws.wrote(),
        "confirmation failed before publication bookkeeping"
    );
    assert_eq!(pending_files(&ws).unwrap().len(), 1);
    assert_eq!(glob_ending(&ws.dir.join("pending"), ".command").len(), 1);
    let accepted = a.show(&key)["claim"].clone();
    assert_eq!(accepted["agent"], actor.value["agent"]);
    assert_eq!(accepted["thread"], actor.value["thread"]);

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert!(
        !retry.committed(),
        "a new invocation has no recorded effect yet"
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("recognised retry"),
        Mode::Online
    );
    assert!(
        retry.committed(),
        "the accepted receipt belongs to this request"
    );
    assert!(!retry.wrote());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(pending_files(&retry).unwrap().is_empty());
    assert!(glob_ending(&retry.dir.join("pending"), ".command").is_empty());
    assert_eq!(a.show(&key)["claim"], accepted);
}

#[test]
fn a_recognised_retry_retires_newer_unaccepted_receipts() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    let error = claim_command(&ws, &actor, &key).expect_err("stopped after confirmation");
    assert_eq!(error.code(), Code::Io);
    synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync confirms");
    assert!(pending_files(&ws).unwrap().is_empty());
    let receipts = glob_ending(&ws.dir.join("pending"), ".command");
    assert_eq!(receipts.len(), 1);
    let accepted_receipt = std::fs::read(&receipts[0]).expect("accepted receipt bytes");

    let newer = ws
        .dir
        .join("pending")
        .join("ffffffff-ffff-7fff-8fff-ffffffffffff.command");
    std::fs::write(&newer, &accepted_receipt).expect("write newer unaccepted receipt");
    assert_eq!(glob_ending(&ws.dir.join("pending"), ".command").len(), 2);

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("recognised retry"),
        Mode::Online
    );
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(
        glob_ending(&retry.dir.join("pending"), ".command").is_empty(),
        "both the recognised receipt and the newer unaccepted receipt must be retired"
    );
}

#[test]
fn a_coordinated_sequential_only_write_marks_the_workspace_unpublished() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let actor = actor(&a);
    let mode = coordinated(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        "seq-only",
        |tx, mode| -> Result<Mode, beadroll_sync::Error> {
            let uid = tx.state()?.resolve(&key).expect("issue").uid().to_string();
            let mut data = Object::new();
            data.insert("text".into(), Value::from("local note"));
            tx.emit(OpName::Comment, Some(&uid), data, None)?;
            Ok(mode)
        },
    )
    .expect("sequential-only coordinated write");
    assert_eq!(mode, Mode::Online);
    assert!(
        ws.wrote(),
        "sequential events appended without publication must mark the workspace unpublished"
    );
}

#[test]
fn a_recognised_retry_records_commitment_even_when_retiring_newer_receipts_fails() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    assert_eq!(
        claim_command(&ws, &actor, &key)
            .expect_err("stopped after confirmation")
            .code(),
        Code::Io
    );
    synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync confirms");
    let pending = ws.dir.join("pending");
    let receipts = glob_ending(&pending, ".command");
    assert_eq!(receipts.len(), 1);
    let accepted = receipts[0].clone();
    let accepted_bytes = std::fs::read(&accepted).expect("accepted receipt bytes");
    let newer = pending.join("ffffffff-ffff-7fff-8fff-ffffffffffff.command");
    std::fs::write(&newer, &accepted_bytes).expect("write newer unaccepted receipt");

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    let blocked = {
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _restore = RestoreMode(pending.clone(), 0o700);
        claim_command(&retry, &actor, &key).expect_err("unlinking newer receipt fails with IO")
    };
    assert_eq!(blocked.code(), Code::Io);
    assert!(
        retry.committed(),
        "recognition must record commitment before fallible receipt cleanup"
    );
    assert!(
        accepted.exists(),
        "matching accepted receipt must survive failed cleanup"
    );
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );

    let recovered = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&recovered, &actor, &key).expect("subsequent retry succeeds"),
        Mode::Online
    );
    assert!(recovered.committed());
    assert_eq!(
        recovered
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
}

#[test]
fn a_recovered_lost_acknowledgement_records_commitment_before_receipt_cleanup_fails() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "claimable"]).expect("an issue")["id"]);
    b.bead(["sync"]);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "lost-ack-commit");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!("push.reply=fail-reply;backoff={}", gate.action()),
        )],
    );
    let pending = ws.dir.join("pending");
    let claims = ws.events_dir.join(a.id()).join("claims");
    let older = write_older_receipt(&ws, &actor);
    assert!(!ws.committed(), "fresh workspace starts uncommitted");

    let (result, met) = alongside(
        || claim_command(&ws, &actor, &key),
        |done| {
            gate.meet(done, || {
                assert!(
                    glob_ending(&claims, ".json").is_empty(),
                    "uncertain ownership-only push must not have confirmed locally yet"
                );
                std::fs::remove_file(&older).unwrap();
                std::fs::create_dir(&older).unwrap();
            })
        },
    );
    assert!(met.is_some(), "backoff gate reached");
    let error = result.expect_err("failing to retire older receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        ws.committed(),
        "lost-acknowledgement recovery must record commitment before receipt cleanup"
    );
    assert!(!ws.wrote());
    assert_eq!(
        unpublished_count(&ws).expect("unpublished after lost-ack recovery cleanup failure"),
        Some(Int::from(0)),
        "merged remote counts must be saved before older receipt cleanup fails"
    );
    assert!(
        a.bead(["info"]).expect("info").get("unpublished").is_none(),
        "bead info must see zero unpublished events once lost-ack recovery saved counts"
    );
    std::fs::remove_dir(&older).unwrap();
    assert_eq!(glob_ending(&pending, ".command").len(), 1);
    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("retry recognises accepted receipt"),
        Mode::Online
    );
    assert!(retry.committed());
    assert!(!retry.wrote());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert!(b.show(&key).get("claim").is_some());
}

#[test]
fn a_confirmed_claim_drops_its_pending_twin_before_retiring_older_receipts() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "claimable"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "confirmed-stale-retire");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!("publish.before={}", gate.action()),
        )],
    );
    let pending = ws.dir.join("pending");
    let older = write_older_receipt(&ws, &actor);

    let (result, met) = alongside(
        || claim_command(&ws, &actor, &key),
        |done| {
            gate.meet(done, || {
                std::fs::remove_file(&older).unwrap();
                std::fs::create_dir(&older).unwrap();
            })
        },
    );
    assert!(met.is_some(), "publish.before gate reached");
    let error = result.expect_err("failing to retire older receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(ws.committed());
    assert!(!ws.wrote());

    std::fs::remove_dir(&older).unwrap();
    assert!(
        pending_files(&ws).unwrap().is_empty(),
        "confirmed pending .json twin must already be gone before older receipts retire"
    );
    let shown = a.show(&key);
    assert!(shown.get("claim").is_some(), "active claim must be shown");
    assert!(
        shown.get("unconfirmed").is_none(),
        "confirmed claim must not also be reported as unconfirmed: {shown:?}"
    );
    let info = a.bead(["info"]).expect("info");
    assert_eq!(
        info["pending_ownership"].as_array().map(<[_]>::len),
        Some(0),
        "confirmed claim must not appear in pending_ownership: {info:?}"
    );
    assert_eq!(
        glob_ending(&pending, ".command").len(),
        1,
        "this claim's .command receipt must remain on disk until retirement finishes"
    );

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("retry recognises accepted receipt"),
        Mode::Online
    );
    assert!(retry.committed());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
}

#[test]
fn a_recovered_until_answered_attempt_validates_events_and_keeps_receipt_until_retired() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "claimable"]).expect("an issue");
    let key = text(&created["id"]);
    let uid = text(&created["uid"]);
    let actor = actor(&a);
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "takeover"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            "push.reply=fail-reply;backoff@always=skip",
        )],
    );
    let pending = ws.dir.join("pending");
    let older = write_older_receipt(&ws, &actor);

    let done = coordinated_until_answered(
        &ws,
        &actor,
        None,
        &signature,
        |tx, mode| -> Result<Mode, beadroll_sync::Error> {
            let issue = tx.state()?.resolve(&key).expect("issue").uid().to_string();
            let mut data = Object::new();
            data.insert("mode".into(), Value::from(mode.as_str()));
            data.insert("generation".into(), Value::from(1));
            tx.emit(OpName::Claim, Some(&issue), data, None)?;
            Ok(mode)
        },
    )
    .expect("lost-ack recovery returns accepted attempt");

    assert_eq!(done.mode, Mode::Online);
    assert_eq!(done.origin, CoordinatedOrigin::Built);
    assert_eq!(done.accepted_events().len(), 1);
    assert_eq!(done.accepted_events()[0].op, OpName::Claim);
    assert_eq!(done.accepted_events()[0].issue.to_string(), uid);
    assert!(!older.exists(), "older receipt must be retired under lock");
    assert!(pending_files(&ws).unwrap().is_empty());
    assert_eq!(
        glob_ending(&pending, ".command").len(),
        1,
        "matching receipt must stay on disk until the caller retires it"
    );
    done.accepted
        .expect("kept receipt")
        .retire()
        .expect("caller retires receipt");
    assert!(glob_ending(&pending, ".command").is_empty());
}
