use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_store::{Actor, Workspace, encode_events, layout, pending_dir};
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Sandbox, built_bead};

use super::{
    Acceptance, Judged, Receipt, RecognizedRetry, Settlement, SignatureMatch, depends_on_order,
    judge, settle,
};
use crate::testing::{command_request, settings_in, store, workspace};
use crate::tx::Deferred;

mod order;
mod retire;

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
        &Deferred::new(),
    )
    .expect("settle") else {
        panic!("expected Settlement::Accepted");
    };
    retry
}

fn valid_claim_attempt(event_id: &str) -> Vec<u8> {
    encode_events([Event::claim(event_id, "online", 1).issue(&id(1)).json()]).unwrap()
}

#[test]
fn a_recognised_retry_keeps_its_accepted_receipt_when_retiring_newer_receipts_fails() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-order");
    let (actor, signature) = command_request("retry-order", "claim");
    let accepted_id = "0190a8a2-5e9a-7000-8000-000000000001";
    let newer_id = "ffffffff-ffff-7fff-8fff-ffffffffffff";
    let (attempt, accepted) = record_receipt(&ws, accepted_id, &signature);
    std::fs::write(attempt, valid_claim_attempt(accepted_id)).unwrap();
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
        .finish(&ws, &actor)
        .expect_err("failing to retire newer receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        accepted.exists(),
        "matching accepted receipt must survive a failed cleanup of newer receipts"
    );

    std::fs::remove_dir(&newer).unwrap();
    let recognized_again = recognize(&ws, &actor, &signature);
    let kept = recognized_again
        .finish(&ws, &actor)
        .expect("cleanup succeeds");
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
    let recognized = recognize(&ws, &actor, &signature);
    let io_err = recognized
        .finish(&ws, &actor)
        .expect_err("unreadable attempt fails with IO");
    assert_eq!(io_err.code(), Code::Io);
    assert!(
        io_err.to_string().contains(&attempt.display().to_string()),
        "{io_err}"
    );
    assert!(receipt.exists(), "receipt must remain after IO failure");
    std::fs::remove_dir(&attempt).unwrap();

    // Batch from another attempt under this filename, or with any target-bearing event
    // missing a valid issue UID, must fail with Unresolved before retiring the receipt.
    let mismatched_id = valid_claim_attempt(other_id);
    let with_second = |second| {
        encode_events([
            Event::new(accepted_id, "release").issue(&id(1)).json(),
            second,
        ])
        .unwrap()
    };
    let missing_second_issue = with_second(Event::new(other_id, "release").without("issue").json());
    let bad_second_issue = with_second(Event::new(other_id, "release").issue("not-a-uuid").json());
    for bad in [
        &b""[..],
        &b"{}\n"[..],
        &b"not json\n"[..],
        &mismatched_id[..],
        &missing_second_issue[..],
        &bad_second_issue[..],
    ] {
        std::fs::write(&attempt, bad).unwrap();
        let recognized = recognize(&ws, &actor, &signature);
        let err = recognized
            .finish(&ws, &actor)
            .expect_err("invalid attempt fails with Unresolved");
        assert_eq!(err.code(), Code::Unresolved, "{bad:?}: {err}");
        assert!(
            matches!(err, crate::Error::InvalidAcceptedAttempt(_)),
            "corrupt accepted attempt must not be classified as pending ownership: {err:?}"
        );
        assert!(receipt.exists(), "receipt must remain after {bad:?}");
    }

    // Restoring a valid attempt keeps the receipt until it is retired.
    std::fs::write(&attempt, valid_claim_attempt(accepted_id)).unwrap();
    let recognized = recognize(&ws, &actor, &signature);
    let kept = recognized.finish(&ws, &actor).expect("valid attempt");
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
        Receipt::read(&actor, &receipt, &signature, &[]).expect("missing receipt") == Receipt::Gone,
        "a receipt unlinked before Receipt::read must be ignored as Gone"
    );

    std::fs::write(&receipt, signature.as_bytes()).unwrap();
    let matched = Receipt::read(&actor, &receipt, &signature, &[]).expect("settled receipt");
    assert!(matched == Receipt::Settled(SignatureMatch::Matches));
    let other = Receipt::read(&actor, &receipt, "different", &[]).expect("other signature");
    assert!(other == Receipt::Settled(SignatureMatch::Other));
}

#[test]
fn a_receipt_answers_only_if_every_other_accepted_one_is_known_to_be_older() {
    use Acceptance::{Accepted, Outdated, Unaccepted};
    use SignatureMatch::{Matches, Other};
    let numbered = |receipts: &[(SignatureMatch, Acceptance)]| -> Vec<_> {
        let numbered = receipts.iter().zip(1..);
        numbered.map(|(&(m, a), n)| (n, m, a)).collect()
    };
    let judged = |receipts: &[(SignatureMatch, Acceptance)]| judge(numbered(receipts));
    let new = |obsolete, superseded| Judged::New {
        obsolete,
        superseded,
    };
    let repeats = |accepted, obsolete| Judged::Recognized { accepted, obsolete };
    assert_eq!(judged(&[]), new(vec![], vec![]));
    assert_eq!(
        judged(&[(Matches, Unaccepted), (Other, Unaccepted)]),
        new(vec![], vec![1, 2])
    );
    assert_eq!(
        judged(&[(Matches, Outdated), (Other, Accepted)]),
        new(vec![1], vec![2]),
        "a later command has been accepted since"
    );
    assert_eq!(
        judged(&[(Other, Outdated), (Matches, Accepted), (Other, Unaccepted)]),
        repeats(2, vec![1, 3])
    );
    for neither_knew_of_the_other in [
        [(Other, Accepted), (Matches, Accepted)],
        [(Matches, Accepted), (Other, Accepted)],
    ] {
        assert_eq!(judged(&neither_knew_of_the_other), Judged::Unordered);
    }
    assert_eq!(
        judged(&[(Matches, Outdated), (Matches, Accepted)]),
        repeats(2, vec![1]),
        "an older matching receipt is retired once a later one supersedes it"
    );
    assert_eq!(
        judged(&[(Matches, Accepted), (Matches, Outdated)]),
        repeats(1, vec![2]),
        "a newer matching receipt is recognized even if its name sorts earlier"
    );
    assert_eq!(
        judged(&[(Matches, Accepted), (Matches, Accepted)]),
        Judged::Unordered,
        "two unordered matching receipts must not guess or leak either receipt"
    );
    assert_eq!(
        judged(&[
            (Matches, Accepted),
            (Matches, Accepted),
            (Matches, Outdated)
        ]),
        Judged::Unordered,
        "an outdated receipt does not resolve two remaining unordered matching ones"
    );
    assert_eq!(
        judged(&[(Matches, Outdated), (Other, Accepted), (Other, Accepted)]),
        new(vec![1], vec![2, 3]),
        "whichever came last, this command did not"
    );

    for (receipts, depends) in [
        (&[(Matches, Accepted)][..], false),
        (&[(Matches, Accepted), (Other, Unaccepted)], false),
        (&[(Other, Accepted), (Other, Accepted)], false),
        (
            &[(Matches, Unaccepted), (Other, Accepted), (Other, Accepted)],
            false,
        ),
        (&[(Matches, Accepted), (Other, Accepted)], true),
        (&[(Matches, Accepted), (Matches, Accepted)], true),
    ] {
        assert_eq!(
            depends_on_order(&numbered(receipts)),
            depends,
            "{}",
            receipts.len()
        );
    }
}

/// By their names, the claim came last of all.
const RELEASED: &str = "0190a8a2-5e9a-7000-8000-000000000001";
const BETWEEN: &str = "0190a8a2-5e9a-7000-8000-000000000005";
const CLAIMED: &str = "0190a8a2-5e9a-7000-8000-000000000009";

fn made(event: &str, op: &str, deps: &[&str]) -> Vec<u8> {
    let event = Event::new(event, op).replica(REPLICA).deps(deps);
    encode_events([event.issue(&id(1)).json()]).unwrap()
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
        let (actor, release) = command_request(name, "release");
        let (_, claim) = command_request(name, "claim");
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
            &Deferred::new(),
        )
    }

    fn receipts(&self) -> (bool, bool) {
        (self.claim.1.exists(), self.release.1.exists())
    }
}
