use beadroll_core::code::Code;
use beadroll_store::encode_events;
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Sandbox, built_bead, json};

use super::super::{Settlement, settle};
use super::{BETWEEN, CLAIMED, RELEASED, REPLICA, Unanswered, made, recognize, record_receipt};
use crate::testing::{command_request, store};
use crate::tx::Deferred;

#[test]
fn an_accepted_receipt_is_outdated_by_what_was_made_after_it_whatever_the_clock_said() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-causes", "");
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[])).unwrap();
    store.between(&made(BETWEEN, "comment", &[CLAIMED]));
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();

    let repeated = recognize(&store.ws, &store.actor, &store.release.2);
    let repeated = repeated.finish(&store.ws, &store.actor).unwrap();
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
    obsolete.retire(&store.ws, &store.actor).unwrap();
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
        superseded.retire(&store.ws, &store.actor).unwrap();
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
    obsolete.retire(&store.ws, &store.actor).unwrap();
    assert_eq!(store.receipts(), (true, true), "it has not succeeded yet");
    superseded.retire(&store.ws, &store.actor).unwrap();
    assert_eq!(store.receipts(), (false, false));
}

#[test]
fn a_missing_event_does_not_matter_once_the_order_of_the_receipts_is_known() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-older-gap", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let repeated = recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.finish(&store.ws, &store.actor).unwrap();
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
    obsolete.retire(&store.ws, &store.actor).unwrap();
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
    let recognized = recognize(&ws, &actor, &signature)
        .finish(&ws, &actor)
        .unwrap();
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
    obsolete.retire(&ws, &actor).unwrap();
    superseded.retire(&ws, &actor).unwrap();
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
    repeated.finish(&store.ws, &store.actor).unwrap();
    assert_eq!(store.receipts(), (true, false));

    // An unrelated cycle in the distant past does not prevent ordering clean attempts.
    let store = Unanswered::new(&sandbox, "unrelated-old-cycle", "");
    store.between(&made(BETWEEN, "comment", &[BETWEEN]));
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let repeated = recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.finish(&store.ws, &store.actor).unwrap();
    assert_eq!(store.receipts(), (true, false));
}

#[test]
fn conflicting_records_of_an_event_do_not_tell_what_came_before_it() {
    let sandbox = Sandbox::new(built_bead());
    let claim_first = made(CLAIMED, "claim", &[]);
    let release_first = made(RELEASED, "release", &[]);
    for (name, release, claim, conflicting, disputed) in [
        (
            "release-in-conflict",
            &release_first,
            &claim_first,
            made(RELEASED, "release", &[CLAIMED]),
            RELEASED,
        ),
        (
            "claim-in-conflict",
            &release_first,
            &claim_first,
            made(CLAIMED, "claim", &[RELEASED]),
            CLAIMED,
        ),
        (
            "between-in-conflict",
            &release_first,
            &made(CLAIMED, "claim", &[BETWEEN]),
            [
                made(BETWEEN, "comment", &[RELEASED]),
                made(BETWEEN, "comment", &[]),
            ]
            .concat(),
            BETWEEN,
        ),
    ] {
        let store = Unanswered::new(&sandbox, name, "");
        std::fs::write(&store.release.0, release).unwrap();
        std::fs::write(&store.claim.0, claim).unwrap();
        store.between(&conflicting);
        for repeated in [&store.release.2, &store.claim.2] {
            let Err(error) = store.repeat(repeated) else {
                panic!("{name}: which came last is only claimed");
            };
            assert_eq!(error.code(), Code::Unresolved, "{name}: {error}");
            assert!(error.to_string().contains(disputed), "{name}: {error}");
            assert_eq!(store.receipts(), (true, true), "{name}");
        }
    }
}
