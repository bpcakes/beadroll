use beadroll_core::code::Code;
use beadroll_store::encode_events;
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Sandbox, built_bead, json};

use super::super::{Settlement, settle};
use super::{BETWEEN, CLAIMED, RELEASED, REPLICA, Unanswered, by, made, recognize, record_receipt};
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

    let Ok(Settlement::New { .. }) = store.repeat(&store.release.2) else {
        panic!("the claim came after the release");
    };
}

#[test]
fn no_receipt_is_recognized_while_an_event_is_missing_that_may_tell_of_a_later_one() {
    let sandbox = Sandbox::new(built_bead());
    let claim = made(CLAIMED, "claim", &[BETWEEN]);
    let (someone_else, _) = command_request("someone-else", "comment");
    let between = by(&someone_else, BETWEEN, "comment", &[RELEASED]);
    let between = encode_events([between.json()]).unwrap();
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
    let Settlement::New { superseded } = settled else {
        panic!("it repeats neither");
    };
    assert_eq!(store.receipts(), (true, true), "it has not succeeded yet");
    superseded.retire().unwrap();
    assert_eq!(store.receipts(), (false, false));
}

#[test]
fn an_unapplied_attempt_can_supersede_a_receipt_but_cannot_answer_a_retry() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-older-gap", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    assert!(matches!(
        store.repeat(&store.release.2),
        Ok(Settlement::New { .. })
    ));
    let error = store.repeat(&store.claim.2).err().unwrap();
    assert_eq!(error.code(), Code::Unresolved);
    assert!(error.to_string().contains(BETWEEN));
    assert_eq!(store.receipts(), (true, true));

    store.between(&made(BETWEEN, "comment", &[]));
    recognize(&store.ws, &store.actor, &store.claim.2)
        .finish()
        .unwrap();
    assert_eq!(store.receipts(), (true, false));

    let store = Unanswered::new(&sandbox, "receipt-older-unread", "");
    std::fs::write(&store.release.0, "{").unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    assert_eq!(
        store.repeat(&store.claim.2).err().unwrap().code(),
        Code::Unresolved
    );
    assert_eq!(store.receipts(), (true, true));

    let store = Unanswered::new(&sandbox, "receipt-future-claim", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    let future = by(&store.actor, CLAIMED, "claim", &[RELEASED]).with("v", json!(2));
    std::fs::write(&store.claim.0, encode_events([future.json()]).unwrap()).unwrap();
    let Ok(Settlement::New { .. }) = store.repeat(&store.release.2) else {
        panic!("a claim in a later format still tells what came before it");
    };
    assert_eq!(
        store.repeat(&store.claim.2).err().unwrap().code(),
        Code::Unresolved
    );
    assert_eq!(store.receipts(), (true, true));

    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[BETWEEN])).unwrap();
    assert_eq!(
        store.repeat(&store.release.2).err().unwrap().code(),
        Code::Unresolved
    );
    assert_eq!(store.receipts(), (true, true));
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
        let event = by(&actor, event_id, "claim", deps).issue(&id(issue_num));
        encode_events([event.json()]).unwrap()
    };
    std::fs::write(&first_attempt, make(first_id, 1, &[])).unwrap();
    std::fs::write(&second_attempt, make(second_id, 2, &[])).unwrap();

    let Err(error) = settle(
        &ws,
        writer_id(REPLICA),
        &actor,
        &signature,
        &[],
        None,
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

    let Ok(Settlement::New { superseded }) = settle(
        &ws,
        writer_id(REPLICA),
        &actor,
        &signature,
        &[],
        None,
        &Deferred::new(),
    ) else {
        panic!("a later invocation must run anew once the delivered receipt is retired");
    };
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

    let store = Unanswered::new(&sandbox, "depends-on-older-cycle", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[RELEASED])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    assert_eq!(
        store.repeat(&store.claim.2).err().unwrap().code(),
        Code::Unresolved
    );
    assert_eq!(store.receipts(), (true, true));

    // An unrelated cycle in the distant past does not prevent ordering clean attempts.
    let store = Unanswered::new(&sandbox, "unrelated-old-cycle", "");
    let (other, _) = command_request("someone-else", "comment");
    let cycle = by(&other, BETWEEN, "comment", &[BETWEEN]);
    store.between(&encode_events([cycle.json()]).unwrap());
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let repeated = recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.finish().unwrap();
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

/// What there is besides the release of `Unanswered`.
#[derive(Clone, Copy)]
pub(super) enum Since<'a> {
    Claimed(&'a [u8]),
    Wrote(&'a [u8]),
}

#[test]
fn what_an_actor_did_last_is_told_by_the_journal_whatever_became_of_other_receipts() {
    let sandbox = Sandbox::new(built_bead());
    let (actor, _) = command_request("unanswered", "release");
    let (someone_else, _) = command_request("someone-else", "claim");
    let encoded = |event: Event| encode_events([event.json()]).unwrap();
    let after = &[RELEASED];
    let claim = encoded(by(&actor, CLAIMED, "claim", after));
    let theirs = encoded(by(&someone_else, CLAIMED, "claim", after));
    let comment = encoded(by(&actor, BETWEEN, "comment", after));
    let apart = encoded(by(&actor, BETWEEN, "comment", &[]));
    let another = encoded(by(&someone_else, BETWEEN, "comment", after));
    for (name, since, expected) in [
        ("claimed", Since::Claimed(&claim), Some("new")),
        ("wrote", Since::Wrote(&comment), Some("new")),
        ("wrote-apart", Since::Wrote(&apart), None),
        ("unread-claim", Since::Claimed(b"{"), None),
        (
            "someone-claimed",
            Since::Claimed(&theirs),
            Some("recognized"),
        ),
        ("someone-wrote", Since::Wrote(&another), Some("recognized")),
    ] {
        for (n, receipt) in [None, Some("{"), Some("")].into_iter().enumerate() {
            let store = Unanswered::new(&sandbox, &format!("{name}-{n}"), "");
            std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
            match since {
                Since::Claimed(attempt) => std::fs::write(&store.claim.0, attempt).unwrap(),
                Since::Wrote(event) => store.between(event),
            }
            match receipt {
                Some(damaged) => std::fs::write(&store.claim.1, damaged).unwrap(),
                None => std::fs::remove_file(&store.claim.1).unwrap(),
            }
            let answer = match store.repeat(&store.release.2) {
                Ok(Settlement::New { .. }) => Some("new"),
                Ok(Settlement::Accepted(_)) => Some("recognized"),
                Err(error) => {
                    assert_eq!(error.code(), Code::Unresolved, "{name}: {error}");
                    None
                }
            };
            assert_eq!(answer, expected, "{name}, the other receipt: {receipt:?}");
        }
    }
}

#[test]
fn the_events_of_one_attempt_do_not_count_as_written_after_it() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-two-events", "");
    std::fs::remove_file(&store.claim.1).unwrap();
    store.between(&made(BETWEEN, "comment", &[]));
    let first = by(&store.actor, RELEASED, "release", &[BETWEEN]);
    let second = by(&store.actor, CLAIMED, "release", &[RELEASED]).issue(&id(2));
    let attempt = encode_events([first.json(), second.json()]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    let recognized = recognize(&store.ws, &store.actor, &store.release.2);
    assert_eq!(recognized.finish().unwrap().events().len(), 2);
}

#[test]
fn an_attempt_cannot_follow_itself_through_another_actors_comment() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-interleaved", "");
    let (other, _) = command_request("another-thread", "comment");
    let comment = by(&other, BETWEEN, "comment", &[RELEASED]);
    store.between(&encode_events([comment.json()]).unwrap());
    let first = by(&store.actor, RELEASED, "release", &[]);
    let second = by(&store.actor, &id(2), "release", &[BETWEEN]).issue(&id(3));
    let attempt = encode_events([first.json(), second.json()]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    let recognized = recognize(&store.ws, &store.actor, &store.release.2);
    assert_eq!(recognized.finish().unwrap().events().len(), 2);

    // A distinct command reached through the same comment does supersede the release.
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[BETWEEN])).unwrap();
    assert!(matches!(
        store.repeat(&store.release.2),
        Ok(Settlement::New { .. })
    ));
}

#[test]
fn an_attempt_that_only_another_remote_accepted_does_not_count_as_written_since() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-elsewhere", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let pending = store.claim.1.with_extension("json");
    std::fs::write(&pending, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    let release = &store.release.2;
    recognize(&store.ws, &store.actor, release);

    let replica = writer_id(REPLICA);
    let confirmed = [pending];
    let ws = &store.ws;
    let since = settle(
        ws,
        replica,
        &store.actor,
        release,
        &confirmed,
        None,
        &Deferred::new(),
    );
    assert!(
        matches!(since, Ok(Settlement::New { .. })),
        "accepted here too"
    );
}

#[test]
fn an_attempt_is_not_followed_by_an_event_of_its_own_that_a_segment_repeats() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-repeated-event", "");
    std::fs::remove_file(&store.claim.1).unwrap();
    let first = by(&store.actor, RELEASED, "release", &[]);
    let second = by(&store.actor, CLAIMED, "release", &[RELEASED]).issue(&id(2));
    let [first, second] = [first.json(), second.json()];
    store.between(&encode_events([second.clone()]).unwrap());
    let attempt = encode_events([first, second]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    let recognized = recognize(&store.ws, &store.actor, &store.release.2);
    assert_eq!(recognized.finish().unwrap().events().len(), 2);
}

#[test]
fn a_receipt_whose_attempt_was_never_accepted_does_not_answer() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-unaccepted", "");
    std::fs::remove_file(&store.claim.1).unwrap();
    let Ok(Settlement::New { superseded }) = store.repeat(&store.release.2) else {
        panic!("nothing says that the release was accepted");
    };
    superseded.retire().unwrap();
    assert_eq!(store.receipts(), (false, false));
}
