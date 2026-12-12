use beadroll_core::code::Code;
use beadroll_store::{Actor, Workspace, glob_ending, pending_files};
use beadroll_sync::{Error, Mode, NetworkMode};
use beadroll_test_support::skipped_as_root;

use super::set_title_and_claim;
use crate::support::{
    ConfirmedClaim, Gate, RestoreMode, actor, assert_claim_retry, assert_confirmed_only,
    assert_no_transaction, assert_published, assert_unconfirmed, block_retirement, claim_command,
    command_signature, coordinated, fail_cleanup, lost_acknowledgement, retry_without_transaction,
    sandbox, shared_issue, stopped_after_confirmation, text, write_older_receipt,
};

fn recognize_mixed_write(retry: &Workspace, actor: &Actor, signature: &str) {
    let mode = coordinated(
        retry,
        actor,
        NetworkMode::Online,
        None,
        signature,
        |_, _| -> Result<Mode, Error> { panic!("retry must recognise accepted receipt") },
    )
    .expect("retry recognises accepted receipt");
    assert_eq!(mode, Mode::Online);
    assert_no_transaction(retry);
}

fn mixed_set_and_claim(
    ws: &Workspace,
    actor: &Actor,
    signature: &str,
    key: &str,
) -> Result<Mode, Error> {
    coordinated(
        ws,
        actor,
        NetworkMode::Online,
        None,
        signature,
        |tx, mode| -> Result<Mode, Error> {
            let (st, mut emitter) = tx.lend()?;
            let uid = st.resolve(key).expect("issue").uid();
            set_title_and_claim(&mut emitter, uid, mode)
        },
    )
}

#[test]
fn a_recovered_mixed_write_clears_unpublished_before_receipt_cleanup_fails() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "before");
    let actor = actor(&a);
    let signature = command_signature(&actor, "mixed");
    let gate = Gate::new(&sandbox, "mixed-lost-ack-cleanup");
    let ws = lost_acknowledgement(&sandbox, &a, &gate);
    let pending = ws.dir.join("pending");
    let older = write_older_receipt(&ws, &actor);

    fail_cleanup(
        &gate,
        || mixed_set_and_claim(&ws, &actor, &signature, &key),
        || block_retirement(&older),
    );
    assert_published(&ws, &a);
    std::fs::remove_dir(&older).unwrap();
    assert_eq!(glob_ending(&pending, ".command").len(), 1);

    let retry = retry_without_transaction(&sandbox, &a);
    recognize_mixed_write(&retry, &actor, &signature);
    assert!(retry.committed());
    assert!(!retry.wrote());
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
    assert!(b.show(&key).get("claim").is_some());
}

#[test]
fn a_recovered_lost_acknowledgement_records_confirmation_when_pending_is_read_only() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "claimable");
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "lost-ack-ro-pending");
    let ws = lost_acknowledgement(&sandbox, &a, &gate);
    let pending = ws.dir.join("pending");
    let claims = ws.events_dir.join(a.id()).join("claims");
    assert!(!ws.committed(), "fresh workspace starts uncommitted");

    fail_cleanup(
        &gate,
        || claim_command(&ws, &actor, &key),
        || {
            assert_unconfirmed(&claims);
            RestoreMode::set(&pending, 0o500)
        },
    );
    assert!(
        ws.committed(),
        "recovery must record commitment before unlinking the pending twin"
    );
    assert_published(&ws, &a);
    assert_eq!(pending_files(&ws).unwrap().len(), 1);
    assert_eq!(glob_ending(&pending, ".command").len(), 1);

    assert_claim_retry(&sandbox, &a, &actor, &key);
    b.bead(["sync"]);
    assert!(b.show(&key).get("claim").is_some());
}

#[test]
fn a_recovered_mixed_write_clears_unpublished_when_pending_is_read_only() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "before");
    let actor = actor(&a);
    let signature = command_signature(&actor, "mixed-ro");
    let gate = Gate::new(&sandbox, "mixed-lost-ack-ro-pending");
    let ws = lost_acknowledgement(&sandbox, &a, &gate);
    let pending = ws.dir.join("pending");

    fail_cleanup(
        &gate,
        || mixed_set_and_claim(&ws, &actor, &signature, &key),
        || RestoreMode::set(&pending, 0o500),
    );
    assert_published(&ws, &a);
    assert_eq!(pending_files(&ws).unwrap().len(), 1);

    let retry = retry_without_transaction(&sandbox, &a);
    recognize_mixed_write(&retry, &actor, &signature);
    assert!(pending_files(&retry).unwrap().is_empty());
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
    assert!(b.show(&key).get("claim").is_some());
}

#[test]
fn a_recognised_retry_records_confirmation_when_pending_is_read_only_with_twin_and_stale_receipts()
{
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let ConfirmedClaim {
        a,
        actor,
        key,
        ws: failed,
    } = stopped_after_confirmation(&sandbox);
    assert_eq!(
        a.bead(["info"]).expect("info before retry")["unpublished"].as_i64(),
        Some(1)
    );
    let pending = failed.dir.join("pending");
    write_older_receipt(&failed, &actor);
    std::fs::write(
        pending.join("00000000-0000-7000-8000-000000000000.command"),
        b"[]",
    )
    .unwrap();

    let retry = retry_without_transaction(&sandbox, &a);
    let error = {
        let _restore = RestoreMode::set(&pending, 0o500);
        claim_command(&retry, &actor, &key).expect_err("cleanup in read-only pending/ returns IO")
    };
    assert_eq!(error.code(), Code::Io);
    assert!(retry.committed());
    assert_no_transaction(&retry);
    assert_published(&retry, &a);
    assert_claim_retry(&sandbox, &a, &actor, &key);
}

#[test]
fn an_unreadable_receipt_still_drops_confirmed_pending_twins() {
    if skipped_as_root("chmod 0000 on a receipt does not block reads as root") {
        return;
    }
    let sandbox = sandbox();
    let ConfirmedClaim {
        a,
        actor,
        key,
        ws: failed,
    } = stopped_after_confirmation(&sandbox);
    let pending = failed.dir.join("pending");
    assert_eq!(pending_files(&failed).unwrap().len(), 1);
    let accepted = glob_ending(&pending, ".command")[0].clone();

    let unreadable = pending.join("00000000-0000-7000-8000-000000000001.command");
    std::fs::write(&unreadable, b"{}").unwrap();

    let retry = retry_without_transaction(&sandbox, &a);
    let error = {
        let _restore = RestoreMode::set(&unreadable, 0o000);
        claim_command(&retry, &actor, &key).expect_err("unreadable receipt returns IO")
    };
    assert_eq!(error.code(), Code::Io);
    assert_no_transaction(&retry);
    assert!(
        pending_files(&retry).unwrap().is_empty(),
        "verified pending .json twin must be removed even when receipt classification fails"
    );
    assert_confirmed_only(&a, &key);
    assert!(
        accepted.exists(),
        "accepted receipt must be preserved for the next retry"
    );
    assert!(
        unreadable.exists(),
        "unreadable receipt must not be deleted"
    );

    std::fs::remove_file(&unreadable).unwrap();
    assert_claim_retry(&sandbox, &a, &actor, &key);
}
