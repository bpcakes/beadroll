use beadroll_core::code::Code;
use beadroll_core::json::{Format, write};
use beadroll_store::{Actor, layout};
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{Sandbox, built_bead, json};

use super::{Acceptance, Receipt, Receipts, Retirement, Settlement, SignatureMatch, settle};
use crate::testing::store;

fn compact_lines(events: &[beadroll_core::json::Value]) -> Vec<u8> {
    let mut out = String::new();
    for event in events {
        out.push_str(&write(event, Format::COMPACT).unwrap());
        out.push('\n');
    }
    out.into_bytes()
}

fn valid_claim_attempt(event_id: &str) -> Vec<u8> {
    compact_lines(&[Event::new(event_id, "claim")
        .issue(&id(1))
        .data(json!({"mode": "online", "generation": 1}))
        .json()])
}

#[test]
fn a_recognised_retry_keeps_its_accepted_receipt_when_retiring_newer_receipts_fails() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-order");
    let replica = "aaaa0001";
    let actor = Actor::writable(json!({"agent": "codex", "thread": "retry-order"}));
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "claim"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let accepted_id = "0190a8a2-5e9a-7000-8000-000000000001";
    let newer_id = "ffffffff-ffff-7fff-8fff-ffffffffffff";
    let claims = ws.events_dir.join(replica).join(layout::CLAIMS);
    let pending = ws.dir.join("pending");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(
        claims.join(format!("{accepted_id}.json")),
        valid_claim_attempt(accepted_id),
    )
    .unwrap();
    let accepted = pending.join(format!("{accepted_id}.command"));
    let newer = pending.join(format!("{newer_id}.command"));
    std::fs::write(&accepted, signature.as_bytes()).unwrap();
    std::fs::write(&newer, signature.as_bytes()).unwrap();

    let Settlement::Accepted(recognized) =
        settle(&ws, replica, &actor, &signature, &[]).expect("settle recognises accepted receipt")
    else {
        panic!("expected Settlement::Accepted");
    };
    assert!(
        accepted.exists(),
        "settle must keep the matching accepted receipt on disk until cleanup finishes"
    );

    std::fs::remove_file(&newer).unwrap();
    std::fs::create_dir(&newer).unwrap();
    let error = recognized
        .finish(Receipts::Retire)
        .expect_err("failing to retire newer receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        accepted.exists(),
        "matching accepted receipt must survive a failed cleanup of newer receipts"
    );

    std::fs::remove_dir(&newer).unwrap();
    let Settlement::Accepted(recognized_again) =
        settle(&ws, replica, &actor, &signature, &[]).expect("retry still recognises receipt")
    else {
        panic!("expected Settlement::Accepted on retry");
    };
    let kept = recognized_again
        .finish(Receipts::Retire)
        .expect("cleanup succeeds");
    assert!(kept.is_none());
    assert!(!accepted.exists());
}

#[test]
fn a_recognised_retry_keeps_its_receipt_when_attempt_is_unreadable_or_malformed() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-attempt-errors");
    let replica = "aaaa0001";
    let actor = Actor::writable(json!({"agent": "codex", "thread": "retry-errors"}));
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "release"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let accepted_id = "0190a8a2-5e9a-7000-8000-000000000002";
    let other_id = "0190a8a2-5e9a-7000-8000-000000000099";
    let claims = ws.events_dir.join(replica).join(layout::CLAIMS);
    let pending = ws.dir.join("pending");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::create_dir_all(&pending).unwrap();
    let attempt = claims.join(format!("{accepted_id}.json"));
    let receipt = pending.join(format!("{accepted_id}.command"));
    std::fs::write(&receipt, signature.as_bytes()).unwrap();

    // Directory at the attempt path forces an OS read error with its path.
    std::fs::create_dir(&attempt).unwrap();
    let Settlement::Accepted(recognized) =
        settle(&ws, replica, &actor, &signature, &[]).expect("settle")
    else {
        panic!("expected Settlement::Accepted");
    };
    let io_err = recognized
        .finish(Receipts::KeepRecognized)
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
    let missing_second_issue = compact_lines(&[
        Event::new(accepted_id, "release").issue(&id(1)).json(),
        Event::new(other_id, "release").without("issue").json(),
    ]);
    let bad_second_issue = compact_lines(&[
        Event::new(accepted_id, "release").issue(&id(1)).json(),
        Event::new(other_id, "release").issue("not-a-uuid").json(),
    ]);
    for bad in [
        &b""[..],
        &b"{}\n"[..],
        &b"not json\n"[..],
        &mismatched_id[..],
        &missing_second_issue[..],
        &bad_second_issue[..],
    ] {
        std::fs::write(&attempt, bad).unwrap();
        let Settlement::Accepted(recognized) =
            settle(&ws, replica, &actor, &signature, &[]).expect("settle")
        else {
            panic!("expected Settlement::Accepted");
        };
        let err = recognized
            .finish(Receipts::KeepRecognized)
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
    let Settlement::Accepted(recognized) =
        settle(&ws, replica, &actor, &signature, &[]).expect("settle")
    else {
        panic!("expected Settlement::Accepted");
    };
    let kept = recognized
        .finish(Receipts::KeepRecognized)
        .expect("valid attempt")
        .expect("receipt kept for caller");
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
    let actor = Actor::writable(json!({"agent": "codex", "thread": "single-read"}));
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "claim"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let pending = ws.dir.join("pending");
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
