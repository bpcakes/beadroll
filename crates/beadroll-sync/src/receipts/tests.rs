use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_store::{Actor, Workspace, encode_events, layout, pending_dir};
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Sandbox, built_bead};

use super::{
    Acceptance, Judged, Receipt, RecognizedRetry, Retirement, Settlement, SignatureMatch, judge,
    settle,
};
use crate::testing::{command_request, store};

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
    let Settlement::Accepted(retry) =
        settle(ws, writer_id(REPLICA), actor, signature, &[]).expect("settle")
    else {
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
    let recognized = recognize(&ws, &actor, &signature);
    let io_err = recognized
        .finish()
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
            .finish()
            .expect_err("invalid attempt fails with Unresolved");
        assert_eq!(err.code(), Code::Unresolved, "{bad:?}: {err}");
        assert!(
            matches!(err, crate::Error::InvalidAcceptedAttempt(_)),
            "corrupt accepted attempt must not be classified as pending ownership: {err:?}"
        );
        assert!(receipt.exists(), "receipt must remain after {bad:?}");
    }

    // Restoring a valid attempt keeps the receipt under KeepRecognized until retired.
    std::fs::write(&attempt, valid_claim_attempt(accepted_id)).unwrap();
    let recognized = recognize(&ws, &actor, &signature);
    let kept = recognized.finish().expect("valid attempt");
    assert_eq!(kept.events().len(), 1);
    assert_eq!(kept.events()[0].issue.to_string(), id(1));
    assert!(
        receipt.exists(),
        "KeepRecognized must keep receipt until caller retires"
    );
    kept.retire().expect("caller retires receipt");
    assert!(!receipt.exists());
}

#[test]
fn receipt_read_handles_missing_files_and_retirement_does_not_reread_disk() {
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
    std::fs::remove_file(&receipt).unwrap();
    assert!(
        matches!(
            Acceptance::Accepted.retirement(&receipt, SignatureMatch::Matches, Some(&receipt)),
            Retirement::Recognized
        ),
        "retirement must use the match result already computed instead of re-reading the file"
    );
    assert!(matches!(
        Acceptance::Accepted.retirement(&receipt, SignatureMatch::Other, Some(&receipt)),
        Retirement::AfterSuccess
    ));
}

#[test]
fn only_the_latest_accepted_receipt_can_answer_and_it_makes_the_earlier_ones_obsolete() {
    use Acceptance::{Accepted, Unaccepted};
    use SignatureMatch::{Matches, Other};
    let judged = |receipts: &[(SignatureMatch, Acceptance)]| {
        let numbered = receipts.iter().zip(1..);
        let Judged {
            recognized,
            obsolete,
            superseded,
        } = judge(numbered.map(|(&(m, a), n)| (n, m, a)).collect());
        (recognized, obsolete, superseded)
    };
    assert_eq!(judged(&[]), (None, vec![], vec![]));
    assert_eq!(
        judged(&[(Matches, Unaccepted), (Other, Unaccepted)]),
        (None, vec![], vec![1, 2])
    );
    assert_eq!(
        judged(&[(Matches, Accepted), (Other, Accepted)]),
        (None, vec![1], vec![2]),
        "a later command has been accepted since"
    );
    assert_eq!(
        judged(&[(Other, Accepted), (Matches, Accepted), (Other, Unaccepted)]),
        (Some(2), vec![1, 3], vec![])
    );
}
