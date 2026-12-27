use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_store::{Actor, Workspace, encode_events, layout, pending_dir};
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Sandbox, built_bead};

use super::{Judged, Place, Receipt, RecognizedRetry, Settlement, judge, settle};
use crate::testing::{command_request, settings_in, store, workspace};
use crate::tx::Deferred;

mod disputed;
mod generated;
mod order;

const REPLICA: &str = "aaaa0001";

fn record_receipt(ws: &Workspace, id: &str, signature: &str) -> (PathBuf, PathBuf) {
    let claims = ws.events_dir.join(REPLICA).join(layout::CLAIMS);
    let pending = pending_dir(ws);
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::create_dir_all(&pending).unwrap();
    let receipt = pending.join(format!("{id}.command"));
    std::fs::write(&receipt, signature).unwrap();
    (claims.join(format!("{id}.json")), receipt)
}

#[track_caller]
fn recognize(ws: &Workspace, actor: &Actor, signature: &str) -> RecognizedRetry {
    let Settlement::Accepted(retry) = settle(
        ws,
        writer_id(REPLICA),
        actor,
        signature,
        &[],
        None,
        &Deferred::new(),
    )
    .expect("settle") else {
        panic!("expected Settlement::Accepted");
    };
    retry
}

fn valid_claim_attempt(actor: &Actor, event_id: &str) -> Vec<u8> {
    encode_events([by(actor, event_id, "claim", &[]).json()]).unwrap()
}

#[test]
fn a_recognised_retry_keeps_its_accepted_receipt_when_retiring_newer_receipts_fails() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-order");
    let (actor, signature) = command_request("retry-order", "claim");
    let accepted_id = "0190a8a2-5e9a-7000-8000-000000000001";
    let newer_id = "ffffffff-ffff-7fff-8fff-ffffffffffff";
    let (attempt, accepted) = record_receipt(&ws, accepted_id, &signature);
    std::fs::write(attempt, valid_claim_attempt(&actor, accepted_id)).unwrap();
    let newer = pending_dir(&ws).join(format!("{newer_id}.command"));
    std::fs::write(&newer, signature.as_bytes()).unwrap();

    let recognized = recognize(&ws, &actor, &signature);
    assert!(
        accepted.exists(),
        "settle must keep the matching accepted receipt on disk until cleanup finishes"
    );

    std::fs::remove_file(&newer).unwrap();
    std::fs::create_dir(&newer).unwrap();
    let error = recognized
        .finish()
        .expect_err("failing to retire newer receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        accepted.exists(),
        "matching accepted receipt must survive a failed cleanup of newer receipts"
    );

    std::fs::remove_dir(&newer).unwrap();
    let recognized_again = recognize(&ws, &actor, &signature);
    let kept = recognized_again.finish().expect("cleanup succeeds");
    assert!(accepted.exists());
    kept.retire().expect("accepted receipt retires");
    assert!(!accepted.exists());
}

#[test]
fn a_recognised_retry_keeps_its_receipt_when_attempt_is_unreadable_or_malformed() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-attempt-errors");
    let (actor, signature) = command_request("retry-errors", "release");
    let accepted_id = "0190a8a2-5e9a-7000-8000-000000000002";
    let other_id = "0190a8a2-5e9a-7000-8000-000000000099";
    let (attempt, receipt) = record_receipt(&ws, accepted_id, &signature);

    // Directory at the attempt path forces an OS read error with its path.
    std::fs::create_dir(&attempt).unwrap();
    let replica = writer_id(REPLICA);
    let unread = settle(
        &ws,
        replica,
        &actor,
        &signature,
        &[],
        None,
        &Deferred::new(),
    );
    let Err(io_err) = unread else {
        panic!("unreadable attempt fails with IO");
    };
    assert_eq!(io_err.code(), Code::Io);
    assert!(
        io_err.to_string().contains(&attempt.display().to_string()),
        "{io_err}"
    );
    assert!(receipt.exists(), "receipt must remain after IO failure");
    std::fs::remove_dir(&attempt).unwrap();

    // Batch from another attempt under this filename, or with any target-bearing event
    // missing a valid issue UID, must fail with Unresolved before retiring the receipt.
    let mismatched_id = valid_claim_attempt(&actor, other_id);
    let with_second =
        |second| encode_events([by(&actor, accepted_id, "release", &[]).json(), second]).unwrap();
    let second = || by(&actor, other_id, "release", &[accepted_id]);
    let missing_second_issue = with_second(second().without("issue").json());
    let bad_second_issue = with_second(second().issue("not-a-uuid").json());
    for bad in [
        &b""[..],
        &b"{}\n"[..],
        &b"not json\n"[..],
        &mismatched_id[..],
        &missing_second_issue[..],
        &bad_second_issue[..],
    ] {
        std::fs::write(&attempt, bad).unwrap();
        let settled = settle(
            &ws,
            replica,
            &actor,
            &signature,
            &[],
            None,
            &Deferred::new(),
        );
        let finished = settled.and_then(|settled| match settled {
            Settlement::Accepted(recognized) => recognized.finish(),
            Settlement::New { .. } => panic!("{bad:?} says nothing against its acceptance"),
        });
        let err = finished.expect_err("invalid attempt fails with Unresolved");
        assert_eq!(err.code(), Code::Unresolved, "{bad:?}: {err}");
        assert!(
            matches!(err, crate::Error::InvalidAcceptedAttempt(_)),
            "corrupt accepted attempt must not be classified as pending ownership: {err:?}"
        );
        assert!(receipt.exists(), "receipt must remain after {bad:?}");
    }

    // Restoring a valid attempt keeps the receipt until it is retired.
    std::fs::write(&attempt, valid_claim_attempt(&actor, accepted_id)).unwrap();
    let recognized = recognize(&ws, &actor, &signature);
    let kept = recognized.finish().expect("valid attempt");
    assert_eq!(kept.events().len(), 1);
    assert_eq!(kept.events()[0].issue.to_string(), id(1));
    assert!(
        receipt.exists(),
        "the receipt must stay until the caller retires it"
    );
    kept.retire().expect("caller retires receipt");
    assert!(!receipt.exists());
}

#[test]
fn a_receipt_that_is_gone_is_ignored_and_another_matches_by_its_whole_text() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-single-read");
    let (actor, signature) = command_request("single-read", "claim");
    let pending = pending_dir(&ws);
    std::fs::create_dir_all(&pending).unwrap();
    let receipt = pending.join("0190a8a2-5e9a-7000-8000-000000000003.command");

    assert!(
        Receipt::read(&actor, &receipt, &signature, &[]).unwrap() == Receipt::Elsewhere,
        "a receipt unlinked before Receipt::read must be ignored"
    );

    std::fs::write(&receipt, signature.as_bytes()).unwrap();
    let read = |signature: &str| Receipt::read(&actor, &receipt, signature, &[]).unwrap();
    assert_eq!(read(&signature), Receipt::Same);
    assert_eq!(read("different"), Receipt::Other);
    let (someone_else, _) = command_request("another", "claim");
    let theirs = Receipt::read(&someone_else, &receipt, &signature, &[]).unwrap();
    assert_eq!(theirs, Receipt::Elsewhere);

    // No command is recognized by a damaged one, not even by one that is just as damaged.
    for damaged in ["{", "", "[]"] {
        std::fs::write(&receipt, damaged).unwrap();
        assert_eq!(read(damaged), Receipt::Other);
    }
    std::fs::write(receipt.with_extension("json"), "pending").unwrap();
    assert_eq!(read(&signature), Receipt::Elsewhere);
}

#[test]
fn a_receipt_answers_only_for_what_its_actor_is_known_to_have_done_last() {
    use Place::{Followed, Last, Unknown};
    let recognized = |accepted, obsolete| Judged::Recognized { accepted, obsolete };
    let new = |superseded| Judged::New { superseded };
    assert_eq!(judge::<u8>(vec![], vec![]), new(vec![]));
    assert_eq!(judge(vec![], vec![8, 9]), new(vec![8, 9]));
    assert_eq!(judge(vec![(1, Last)], vec![9]), recognized(1, vec![9]));
    assert_eq!(judge(vec![(1, Followed)], vec![9]), new(vec![9, 1]));
    assert_eq!(judge(vec![(1, Unknown)], vec![]), Judged::Unordered);
    for repeated in [
        vec![(1, Followed), (2, Last)],
        vec![(2, Last), (1, Followed)],
    ] {
        assert_eq!(judge(repeated, vec![]), recognized(2, vec![1]));
    }
    let undecided = vec![(1, Unknown), (2, Followed), (3, Unknown)];
    assert_eq!(judge(undecided, vec![9]), Judged::Unordered);
}

/// By their names, the claim came last of all.
const RELEASED: &str = "0190a8a2-5e9a-7000-8000-000000000001";
const BETWEEN: &str = "0190a8a2-5e9a-7000-8000-000000000005";
const CLAIMED: &str = "0190a8a2-5e9a-7000-8000-000000000009";

const THREAD: &str = "unanswered";

fn by(actor: &Actor, event: &str, op: &str, deps: &[&str]) -> Event {
    let event = Event::new(event, op).replica(REPLICA).deps(deps);
    event.actor(actor.value.clone()).issue(&id(1))
}

fn made(event: &str, op: &str, deps: &[&str]) -> Vec<u8> {
    let (actor, _) = command_request(THREAD, op);
    encode_events([by(&actor, event, op, deps).json()]).unwrap()
}

#[test]
fn a_recognized_attempt_needs_evidence_of_a_later_write_before_it_can_be_forgotten() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-lost-during-backoff", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    let retry = recognize(&store.ws, &store.actor, &store.release.2);
    std::fs::remove_file(&store.release.1).unwrap();
    let again = || {
        settle(
            &store.ws,
            writer_id(REPLICA),
            &store.actor,
            &store.release.2,
            &[],
            Some(retry.id),
            &Deferred::new(),
        )
    };
    assert_eq!(again().err().unwrap().code(), Code::Unresolved);
    store.between(&made(BETWEEN, "comment", &[]));
    assert_eq!(again().err().unwrap().code(), Code::Unresolved);
    store.between(&made(BETWEEN, "comment", &[RELEASED]));
    assert!(matches!(again(), Ok(Settlement::New { .. })));
}

/// A release and a claim, both accepted and neither answered for.
struct Unanswered {
    ws: Workspace,
    actor: Actor,
    claim: (PathBuf, PathBuf, String),
    release: (PathBuf, PathBuf, String),
}

impl Unanswered {
    fn new(sandbox: &Sandbox, name: &str, faults: &str) -> Self {
        let settings = settings_in(sandbox, &[("BEAD_FAILPOINTS", faults)]);
        let ws = workspace(&settings, name, None);
        let (actor, release) = command_request(THREAD, "release");
        let (_, claim) = command_request(THREAD, "claim");
        let (claimed, claim_receipt) = record_receipt(&ws, CLAIMED, &claim);
        let (released, release_receipt) = record_receipt(&ws, RELEASED, &release);
        Self {
            ws,
            actor,
            claim: (claimed, claim_receipt, claim),
            release: (released, release_receipt, release),
        }
    }

    fn between(&self, event: &[u8]) {
        let journal = self.ws.events_dir.join(REPLICA).join("000001.jsonl");
        std::fs::write(journal, event).unwrap();
    }

    fn repeat(&self, signature: &str) -> Result<Settlement, crate::Error> {
        let replica = writer_id(REPLICA);
        settle(
            &self.ws,
            replica,
            &self.actor,
            signature,
            &[],
            None,
            &Deferred::new(),
        )
    }

    fn receipts(&self) -> (bool, bool) {
        (self.claim.1.exists(), self.release.1.exists())
    }
}
