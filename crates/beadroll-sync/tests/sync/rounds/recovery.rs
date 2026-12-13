use beadroll_core::code::Code;
use beadroll_store::{Actor, Workspace, glob_ending, pending_files};
use beadroll_sync::{Error, Mode};
use beadroll_test_support::skipped_as_root;

use super::set_title_and_claim;
use crate::support::{
    Gate, LocalIssue, RestoreMode, actor, assert_claim_retry, assert_confirmed_only,
    assert_no_transaction, assert_published, assert_retry, block_retirement, claim_command,
    command_signature, coordinated, fail_cleanup, lost_acknowledgement, retry_without_transaction,
    sandbox, shared_issue, stopped_after_confirmation, text, write_older_receipt,
};

fn mixed_set_and_claim(
    ws: &Workspace,
    actor: &Actor,
    signature: &str,
    key: &str,
) -> Result<Mode, Error> {
    coordinated(ws, actor, signature, |tx, mode| {
        let (st, mut emitter) = tx.lend()?;
        let uid = st.resolve(key).expect("issue").uid();
        set_title_and_claim(&mut emitter, uid, mode)
    })
}

enum Write {
    Claim,
    EditAndClaim,
}

enum Blocked {
    ReceiptRetirement,
    AttemptRemoval,
}

fn recover(write: Write, blocked: Blocked) {
    if matches!(blocked, Blocked::AttemptRemoval)
        && skipped_as_root("chmod 0500 on pending/ does not block unlink as root")
    {
        return;
    }
    let sandbox = sandbox();
    let title = match write {
        Write::Claim => "claimable",
        Write::EditAndClaim => "before",
    };
    let (a, b, key) = shared_issue(&sandbox, title);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "lost-ack-cleanup");
    let ws = lost_acknowledgement(&sandbox, &a, &gate);
    let pending = ws.dir.join("pending");
    let claims = ws.events_dir.join(a.id()).join("claims");
    let (older, label) = match blocked {
        Blocked::ReceiptRetirement => (Some(write_older_receipt(&ws, &actor)), "mixed"),
        Blocked::AttemptRemoval => (None, "mixed-ro"),
    };
    let signature = command_signature(&actor, label);
    let command = || match write {
        Write::Claim => claim_command(&ws, &actor, &key),
        Write::EditAndClaim => mixed_set_and_claim(&ws, &actor, &signature, &key),
    };
    assert!(!ws.committed(), "fresh workspace starts uncommitted");
    fail_cleanup(&gate, command, || {
        if let Write::Claim = write {
            assert!(
                glob_ending(&claims, ".json").is_empty(),
                "premature local confirmation"
            );
        }
        match &older {
            Some(path) => {
                block_retirement(path);
                None
            }
            None => Some(RestoreMode::set(&pending, 0o500)),
        }
    });
    assert!(ws.committed(), "commitment must precede cleanup");
    assert_published(&ws, &a);
    if let Some(path) = older {
        std::fs::remove_dir(path).unwrap();
    } else {
        assert_eq!(pending_files(&ws).unwrap().len(), 1);
    }
    assert_eq!(glob_ending(&pending, ".command").len(), 1);

    match write {
        Write::Claim => assert_claim_retry(&sandbox, &a, &actor, &key),
        Write::EditAndClaim => assert_retry(&sandbox, &a, |retry| {
            coordinated(retry, &actor, &signature, |_, _| {
                panic!("retry must recognise accepted receipt")
            })
        }),
    }
    b.bead(["sync"]);
    let shown = b.show(&key);
    assert!(shown.get("claim").is_some());
    if let Write::EditAndClaim = write {
        assert_eq!(text(&shown["title"]), "after");
    }
}

#[test]
fn a_recovered_lost_acknowledgement_records_commitment_before_receipt_cleanup_fails() {
    recover(Write::Claim, Blocked::ReceiptRetirement);
}

#[test]
fn a_recovered_mixed_write_clears_unpublished_before_receipt_cleanup_fails() {
    recover(Write::EditAndClaim, Blocked::ReceiptRetirement);
}

#[test]
fn a_recovered_lost_acknowledgement_records_confirmation_when_pending_is_read_only() {
    recover(Write::Claim, Blocked::AttemptRemoval);
}

#[test]
fn a_recovered_mixed_write_clears_unpublished_when_pending_is_read_only() {
    recover(Write::EditAndClaim, Blocked::AttemptRemoval);
}

#[test]
fn a_recognised_retry_records_confirmation_when_pending_is_read_only_with_twin_and_stale_receipts()
{
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let LocalIssue {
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
    let LocalIssue {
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
