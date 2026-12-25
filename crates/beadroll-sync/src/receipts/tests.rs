use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_store::{Actor, Workspace, encode_events, layout, pending_dir};
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Sandbox, built_bead, json};

use super::{
    Acceptance, Judged, Receipt, RecognizedRetry, Settlement, SignatureMatch, depends_on_order,
    judge, settle,
};
use crate::testing::{command_request, settings_in, store, workspace};
use crate::tx::Deferred;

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

    // Restoring a valid attempt keeps the receipt until it is retired.
    std::fs::write(&attempt, valid_claim_attempt(accepted_id)).unwrap();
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

#[test]
fn an_accepted_receipt_is_outdated_by_what_was_made_after_it_whatever_the_clock_said() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-causes", "");
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[])).unwrap();
    store.between(&made(BETWEEN, "comment", &[CLAIMED]));
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();

    let repeated = recognize(&store.ws, &store.actor, &store.release.2);
    let repeated = repeated.finish().unwrap();
    assert_eq!(store.receipts(), (false, true));
    repeated.retire().unwrap();
}

#[test]
fn no_receipt_is_recognized_while_an_accepted_attempt_cannot_be_read() {
    let sandbox = Sandbox::new(built_bead());
    let faults = "journal.read-attempt@nth(2)=errno(EIO)";
    let store = Unanswered::new(&sandbox, "receipt-unread", faults);
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();

    let Err(error) = store.repeat(&store.release.2) else {
        panic!("which of the two came last is not known");
    };
    assert_eq!(error.code(), Code::Io);
    let unread = store.claim.0.display().to_string();
    assert!(error.to_string().contains(&unread), "{error}");
    assert_eq!(store.receipts(), (true, true));

    let Ok(Settlement::New { obsolete, .. }) = store.repeat(&store.release.2) else {
        panic!("the claim came after the release");
    };
    obsolete.retire().unwrap();
    assert_eq!(store.receipts(), (true, false));
}

#[test]
fn no_receipt_is_recognized_while_an_event_is_missing_that_may_tell_of_a_later_one() {
    let sandbox = Sandbox::new(built_bead());
    let claim = made(CLAIMED, "claim", &[BETWEEN]);
    let between = made(BETWEEN, "comment", &[RELEASED]);
    let without_causes = Event::new(BETWEEN, "comment").replica(REPLICA);
    let without_causes =
        encode_events([without_causes.with("deps", json!("lost")).json()]).unwrap();
    for (name, claim, between, missing) in [
        ("garbled-claim", &b"{"[..], &between[..], CLAIMED),
        ("empty-claim", b"", &between, CLAIMED),
        ("garbled-between", &claim, b"{\n", BETWEEN),
        ("nothing-between", &claim, b"", BETWEEN),
        ("no-causes-between", &claim, &without_causes, BETWEEN),
    ] {
        let store = Unanswered::new(&sandbox, name, "");
        std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
        std::fs::write(&store.claim.0, claim).unwrap();
        store.between(between);

        let Err(error) = store.repeat(&store.release.2) else {
            panic!("{name}: the claim after the release was overlooked");
        };
        assert_eq!(error.code(), Code::Unresolved, "{name}: {error}");
        assert!(error.to_string().contains(missing), "{name}: {error}");
        assert_eq!(store.receipts(), (true, true), "{name}");

        let Ok(Settlement::New { superseded, .. }) = store.repeat("another command") else {
            panic!("{name}: a new command does not depend on their order");
        };
        superseded.retire().unwrap();
        assert_eq!(store.receipts(), (false, false), "{name}");
    }
}

#[test]
fn neither_of_two_accepted_commands_is_recognized_if_the_later_did_not_know_of_the_earlier() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-apart", "");
    store.between(&made(BETWEEN, "comment", &[]));
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[BETWEEN])).unwrap();
    for repeated in [&store.release.2, &store.claim.2] {
        let Err(error) = store.repeat(repeated) else {
            panic!("nothing tells whether it came last: {repeated}");
        };
        assert_eq!(error.code(), Code::Unresolved, "{error}");
        assert!(!error.to_string().contains("damaged"), "{error}");
        assert_eq!(store.receipts(), (true, true));
    }
}

#[test]
fn a_command_that_repeats_no_accepted_one_does_not_read_in_which_order_they_were_made() {
    let sandbox = Sandbox::new(built_bead());
    let faults = "journal.read-attempt@always=errno(EIO)";
    let store = Unanswered::new(&sandbox, "receipt-unasked", faults);
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    assert_eq!(
        store.repeat(&store.release.2).err().unwrap().code(),
        Code::Io
    );
    let settled = store.repeat("another command").unwrap();
    let Settlement::New {
        obsolete,
        superseded,
    } = settled
    else {
        panic!("it repeats neither");
    };
    obsolete.retire().unwrap();
    assert_eq!(store.receipts(), (true, true), "it has not succeeded yet");
    superseded.retire().unwrap();
    assert_eq!(store.receipts(), (false, false));
}

#[test]
fn a_missing_event_does_not_matter_once_the_order_of_the_receipts_is_known() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-older-gap", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let repeated = recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.finish().unwrap();
    assert_eq!(store.receipts(), (true, false));

    let store = Unanswered::new(&sandbox, "receipt-future-claim", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    let future = Event::claim(CLAIMED, "online", 1).replica(REPLICA);
    let future = future
        .deps(&[RELEASED])
        .issue(&id(1))
        .with("v", json!(2))
        .json();
    std::fs::write(&store.claim.0, encode_events([future]).unwrap()).unwrap();
    let Ok(Settlement::New { obsolete, .. }) = store.repeat(&store.release.2) else {
        panic!("a claim in a later format still tells what came before it");
    };
    obsolete.retire().unwrap();
    assert_eq!(store.receipts(), (true, false));
}

#[test]
fn two_unordered_matching_receipts_keep_both_and_do_not_leak_for_a_later_command() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "receipt-same-sig-unordered");
    let (actor, signature) = command_request("same-sig", "claim --next");
    let first_id = "0190a8a2-5e9a-7000-8000-000000000001";
    let second_id = "0190a8a2-5e9a-7000-8000-000000000002";
    let (first_attempt, first_receipt) = record_receipt(&ws, first_id, &signature);
    let (second_attempt, second_receipt) = record_receipt(&ws, second_id, &signature);
    let make = |event_id, issue_num, deps: &[&str]| {
        let event = Event::claim(event_id, "online", 1)
            .replica(REPLICA)
            .deps(deps)
            .issue(&id(issue_num))
            .json();
        encode_events([event]).unwrap()
    };
    std::fs::write(&first_attempt, make(first_id, 1, &[])).unwrap();
    std::fs::write(&second_attempt, make(second_id, 2, &[])).unwrap();

    let Err(error) = settle(
        &ws,
        writer_id(REPLICA),
        &actor,
        &signature,
        &[],
        &Deferred::new(),
    ) else {
        panic!("unordered matching receipts for distinct issues must not guess");
    };
    assert_eq!(error.code(), Code::Unresolved, "{error}");
    assert!(first_receipt.exists() && second_receipt.exists());

    // Once the later attempt causally follows the earlier one, the earlier receipt is retired
    // instead of remaining on disk for a subsequent invocation.
    std::fs::write(&second_attempt, make(second_id, 2, &[first_id])).unwrap();
    let recognized = recognize(&ws, &actor, &signature).finish().unwrap();
    assert_eq!(recognized.events()[0].issue.to_string(), id(2));
    assert!(!first_receipt.exists());
    assert!(second_receipt.exists());
    recognized.retire().unwrap();
    assert!(!second_receipt.exists());

    let Ok(Settlement::New {
        obsolete,
        superseded,
    }) = settle(
        &ws,
        writer_id(REPLICA),
        &actor,
        &signature,
        &[],
        &Deferred::new(),
    )
    else {
        panic!("a later invocation must run anew once the delivered receipt is retired");
    };
    obsolete.retire().unwrap();
    superseded.retire().unwrap();
}

#[test]
fn cyclic_dependencies_keep_accepted_receipts_instead_of_marking_them_outdated() {
    let sandbox = Sandbox::new(built_bead());
    for (name, release, claim, between) in [
        (
            "mutual-cycle",
            made(RELEASED, "release", &[CLAIMED]),
            made(CLAIMED, "claim", &[RELEASED]),
            Vec::new(),
        ),
        (
            "self-cycle-on-later",
            made(RELEASED, "release", &[]),
            made(CLAIMED, "claim", &[RELEASED, CLAIMED]),
            Vec::new(),
        ),
        (
            "self-cycle-unrelated",
            made(RELEASED, "release", &[RELEASED]),
            made(CLAIMED, "claim", &[]),
            Vec::new(),
        ),
        (
            "cycle-through-intermediate",
            made(RELEASED, "release", &[]),
            made(CLAIMED, "claim", &[RELEASED, BETWEEN]),
            made(BETWEEN, "comment", &[CLAIMED]),
        ),
    ] {
        let store = Unanswered::new(&sandbox, name, "");
        std::fs::write(&store.release.0, release).unwrap();
        std::fs::write(&store.claim.0, claim).unwrap();
        if !between.is_empty() {
            store.between(&between);
        }
        for repeated in [&store.release.2, &store.claim.2] {
            let Err(error) = store.repeat(repeated) else {
                panic!("{name}: cyclic accepted receipts must not be deleted or guessed");
            };
            assert_eq!(error.code(), Code::Unresolved, "{name}: {error}");
            assert!(error.to_string().contains("damaged"), "{name}: {error}");
            assert_eq!(store.receipts(), (true, true), "{name}");
        }
    }

    // An older self-cycle does not prevent a clean later attempt from superseding it.
    let store = Unanswered::new(&sandbox, "clean-after-older-cycle", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[RELEASED])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let repeated = recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.finish().unwrap();
    assert_eq!(store.receipts(), (true, false));

    // An unrelated cycle in the distant past does not prevent ordering clean attempts.
    let store = Unanswered::new(&sandbox, "unrelated-old-cycle", "");
    store.between(&made(BETWEEN, "comment", &[BETWEEN]));
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let repeated = recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.finish().unwrap();
    assert_eq!(store.receipts(), (true, false));
}
