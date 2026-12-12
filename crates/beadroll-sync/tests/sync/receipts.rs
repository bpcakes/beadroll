use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, glob_ending, pending_files};
use beadroll_sync::{Coordinated, Mode, NetworkMode, coordinated_until_answered, synchronise};
use beadroll_test_support::{Machine, Sandbox, skipped_as_root};

use crate::support::{
    ConfirmedClaim, Gate, RestoreMode, actor, assert_claim_retry, assert_confirmed_only,
    assert_no_transaction, assert_published, assert_unconfirmed, block_retirement, claim_command,
    command_signature, coordinated, fail_cleanup, lost_acknowledgement, retry_without_transaction,
    sandbox, shared_issue, stopped_after_confirmation, text, workspace, write_older_receipt,
};

#[test]
fn a_confirmed_attempts_receipt_recovers_commitment_without_another_transaction() {
    let sandbox = sandbox();
    let ConfirmedClaim { a, actor, key, ws } = stopped_after_confirmation(&sandbox);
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

    assert_claim_retry(&sandbox, &a, &actor, &key);
    assert_eq!(a.show(&key)["claim"], accepted);
}

fn newer_unaccepted_receipt(sandbox: &Sandbox) -> (ConfirmedClaim, PathBuf) {
    let claim = stopped_after_confirmation(sandbox);
    let ws = &claim.ws;
    synchronise(ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync confirms");
    assert!(pending_files(ws).unwrap().is_empty());
    let pending = ws.dir.join("pending");
    let mut receipts = glob_ending(&pending, ".command");
    assert_eq!(receipts.len(), 1);
    let accepted = receipts.pop().expect("a single receipt");
    let bytes = std::fs::read(&accepted).expect("accepted receipt bytes");
    let newer = pending.join("ffffffff-ffff-7fff-8fff-ffffffffffff.command");
    std::fs::write(&newer, bytes).expect("write newer unaccepted receipt");
    assert_eq!(glob_ending(&pending, ".command").len(), 2);
    (claim, accepted)
}

#[test]
fn a_recognised_retry_retires_newer_unaccepted_receipts() {
    let sandbox = sandbox();
    let (claim, _) = newer_unaccepted_receipt(&sandbox);
    assert_claim_retry(&sandbox, &claim.a, &claim.actor, &claim.key);
}

#[test]
fn a_coordinated_sequential_only_write_marks_the_workspace_unpublished() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let key = a.create("x");
    let ws = workspace(&a, sandbox.origin(), &[]);
    let actor = actor(&a);
    let mode = coordinated(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        "seq-only",
        |tx, mode| -> Result<Mode, beadroll_sync::Error> {
            let uid = tx.state()?.resolve(&key).expect("issue").uid();
            let mut data = Object::new();
            data.insert("text".into(), Value::from("local note"));
            tx.emit(OpName::Comment, Some(uid), data, None)?;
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
    let (ConfirmedClaim { a, actor, key, ws }, accepted) = newer_unaccepted_receipt(&sandbox);
    let pending = ws.dir.join("pending");
    let retry = retry_without_transaction(&sandbox, &a);
    let blocked = {
        let _restore = RestoreMode::set(&pending, 0o500);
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
    assert_no_transaction(&retry);

    assert_claim_retry(&sandbox, &a, &actor, &key);
}

#[test]
fn a_recovered_lost_acknowledgement_records_commitment_before_receipt_cleanup_fails() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "claimable");
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "lost-ack-commit");
    let ws = lost_acknowledgement(&sandbox, &a, &gate);
    let pending = ws.dir.join("pending");
    let claims = ws.events_dir.join(a.id()).join("claims");
    let older = write_older_receipt(&ws, &actor);
    assert!(!ws.committed(), "fresh workspace starts uncommitted");

    fail_cleanup(
        &gate,
        || claim_command(&ws, &actor, &key),
        || {
            assert_unconfirmed(&claims);
            block_retirement(&older);
        },
    );
    assert!(
        ws.committed(),
        "recovery must record commitment before receipt cleanup"
    );
    assert_published(&ws, &a);
    std::fs::remove_dir(&older).unwrap();
    assert_eq!(glob_ending(&pending, ".command").len(), 1);
    assert_claim_retry(&sandbox, &a, &actor, &key);
    b.bead(["sync"]);
    assert!(b.show(&key).get("claim").is_some());
}

#[test]
fn a_confirmed_claim_drops_its_pending_twin_before_retiring_older_receipts() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let key = a.create("claimable");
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

    fail_cleanup(
        &gate,
        || claim_command(&ws, &actor, &key),
        || block_retirement(&older),
    );
    assert!(ws.committed());
    assert!(!ws.wrote());

    std::fs::remove_dir(&older).unwrap();
    assert!(
        pending_files(&ws).unwrap().is_empty(),
        "confirmed pending .json twin must already be gone before older receipts retire"
    );
    assert_confirmed_only(&a, &key);
    assert_eq!(
        glob_ending(&pending, ".command").len(),
        1,
        "this claim's .command receipt must remain on disk until retirement finishes"
    );

    assert_claim_retry(&sandbox, &a, &actor, &key);
}

#[test]
fn a_recovered_until_answered_attempt_validates_events_and_keeps_receipt_until_retired() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let created = a.bead(["create", "claimable"]).expect("an issue");
    let key = text(&created["id"]);
    let uid = text(&created["uid"]);
    let actor = actor(&a);
    let signature = command_signature(&actor, "takeover");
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

    let done = coordinated_until_answered(&ws, &actor, None, &signature, |tx, mode| {
        let issue = tx.state()?.resolve(&key).expect("issue").uid();
        let mut data = Object::new();
        data.insert("mode".into(), Value::from(mode.as_str()));
        data.insert("generation".into(), Value::from(1));
        tx.emit(OpName::Claim, Some(issue), data, None)
    })
    .expect("lost-ack recovery returns accepted attempt");

    let Coordinated::Confirmed { answer, accepted } = done else {
        panic!("expected confirmed attempt")
    };
    assert_eq!(accepted.events().len(), 1);
    assert_eq!(accepted.events()[0].id, answer);
    assert_eq!(accepted.events()[0].op, OpName::Claim);
    assert_eq!(accepted.events()[0].issue.to_string(), uid);
    assert!(!older.exists(), "older receipt must be retired under lock");
    assert!(pending_files(&ws).unwrap().is_empty());
    assert_eq!(
        glob_ending(&pending, ".command").len(),
        1,
        "matching receipt must stay on disk until the caller retires it"
    );
    accepted.retire().expect("caller retires receipt");
    assert!(glob_ending(&pending, ".command").is_empty());
}
