use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{glob_ending, pending_files};
use beadroll_sync::{
    Coordinated, Mode, NetworkMode, coordinated as coordinated_by, coordinated_with_state,
};
use beadroll_test_support::events::claim_data;
use beadroll_test_support::{Sandbox, skipped_as_root};

use crate::support::{
    Gate, LocalIssue, RestoreMode, actor, assert_claim_retry, assert_confirmed_only,
    assert_no_transaction, block_retirement, claim, claim_command, command_signature, coordinated,
    fail_cleanup, local_issue, retry_without_transaction, sandbox, stopped_after_confirmation,
    sync_at, text, tracker, workspace, write_older_receipt,
};

#[test]
fn a_remote_confirmation_and_its_retry_both_require_a_fresh_answer_view() {
    let sandbox = sandbox();
    let LocalIssue { a, actor, key, ws } = local_issue(&sandbox, &[]);
    let signature = command_signature(&actor, "takeover");
    let run = |ws| {
        coordinated_with_state(
            ws,
            &actor,
            NetworkMode::Online,
            None,
            &signature,
            |tx, mode| claim(tx, mode, &key),
        )
        .unwrap()
    };
    let (first, written) = run(&ws);
    assert!(matches!(first, Coordinated::Confirmed { .. }));
    assert!(written.is_none());
    let retry = retry_without_transaction(&sandbox, &a);
    let (second, written) = run(&retry);
    assert_no_transaction(&retry);
    assert!(written.is_none());
    let Coordinated::Recognized(accepted) = second else {
        panic!("expected the accepted attempt");
    };
    accepted.retire().unwrap();
}

#[test]
fn a_confirmed_attempts_receipt_recovers_commitment_without_another_transaction() {
    let sandbox = sandbox();
    let LocalIssue { a, actor, key, ws } = stopped_after_confirmation(&sandbox);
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

fn newer_unaccepted_receipt(sandbox: &Sandbox) -> (LocalIssue, PathBuf) {
    let claim = stopped_after_confirmation(sandbox);
    let ws = &claim.ws;
    sync_at(ws, sandbox.origin()).expect("sync confirms");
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
    let LocalIssue { key, ws, actor, .. } = local_issue(&sandbox, &[]);
    let mode = coordinated(&ws, &actor, "seq-only", |tx, mode| {
        let uid = tx.state()?.resolve(&key).expect("issue").uid();
        let mut data = Object::new();
        data.insert("text".into(), Value::from("local note"));
        tx.emit(OpName::Comment, Some(uid), data, None)?;
        Ok(mode)
    })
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
    let (LocalIssue { a, actor, key, ws }, accepted) = newer_unaccepted_receipt(&sandbox);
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
fn a_confirmed_claim_drops_its_pending_twin_before_retiring_older_receipts() {
    let (sandbox, a) = tracker();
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
    let (sandbox, a) = tracker();
    let created = a.expect_json(["create", "claimable"]);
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

    let done = coordinated_by(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        &signature,
        |tx, mode| {
            let issue = tx.state()?.resolve(&key).expect("issue").uid();
            let data = claim_data(mode.as_str(), 1);
            tx.emit(OpName::Claim, Some(issue), data, None)
        },
    )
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
