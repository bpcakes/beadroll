//! Records that go by an id which is not theirs alone.

use beadroll_core::code::Code;
use beadroll_store::encode_events;
use beadroll_test_support::{Sandbox, built_bead, json};

use super::order::Since;
use super::{
    BETWEEN, CLAIMED, RELEASED, REPLICA, Settlement, Unanswered, by, made, recognize,
    record_receipt,
};
use crate::testing::command_request;

#[track_caller]
fn assert_unresolved(store: &Unanswered, name: &str) {
    let Err(error) = store.repeat(&store.release.2) else {
        panic!("{name}: nothing tells whether the release came last");
    };
    assert_eq!(error.code(), Code::Unresolved, "{name}: {error}");
    assert!(store.release.1.exists(), "{name}");
}

#[test]
fn a_cycle_in_the_only_attempt_keeps_its_receipt_unresolved() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "cyclic-release", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[RELEASED])).unwrap();
    assert_unresolved(&store, "the release depends on itself");

    let first = by(&store.actor, RELEASED, "release", &[]);
    let second = by(&store.actor, BETWEEN, "release", &[RELEASED, BETWEEN]);
    let attempt = encode_events([first.json(), second.json()]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    assert_unresolved(&store, "the second event depends on itself");
}

#[test]
fn a_cycle_between_commands_cannot_make_an_unrelated_attempt_last() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "interleaved-commands", "");
    let (other, _) = command_request("another-thread", "comment");
    let [end_claim, bridge, end_release] = [20, 21, 22].map(beadroll_test_support::events::id);
    let batch = |start, op, end, dependency: &str| {
        let first = by(&store.actor, start, op, &[]);
        let second = by(&store.actor, end, op, &[dependency]);
        encode_events([first.json(), second.json()]).unwrap()
    };
    std::fs::write(&store.claim.0, batch(CLAIMED, "claim", &end_claim, BETWEEN)).unwrap();
    std::fs::write(
        &store.release.0,
        batch(RELEASED, "release", &end_release, &bridge),
    )
    .unwrap();
    let ours = by(&store.actor, BETWEEN, "comment", &[CLAIMED]);
    let theirs = by(&other, &bridge, "comment", &[RELEASED]);
    store.between(&encode_events([ours.json(), theirs.json()]).unwrap());

    assert_unresolved(&store, "the release may predate the claim and comment");
    assert_eq!(
        store.repeat(&store.claim.2).err().unwrap().code(),
        Code::Unresolved
    );
    assert_eq!(store.receipts(), (true, true));

    let later = by(&store.actor, RELEASED, "release", &[&end_claim]);
    std::fs::write(&store.release.0, encode_events([later.json()]).unwrap()).unwrap();
    recognize(&store.ws, &store.actor, &store.release.2);
}

#[test]
fn a_receipt_cannot_answer_for_another_actors_release() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "different-actor", "");
    let (other, _) = command_request("another-thread", "release");
    let release = by(&other, RELEASED, "release", &[]);
    std::fs::write(&store.release.0, encode_events([release.json()]).unwrap()).unwrap();
    assert_unresolved(&store, "another actor wrote the release");

    let first = by(&store.actor, RELEASED, "release", &[]);
    let second = by(&other, BETWEEN, "release", &[RELEASED]);
    let attempt = encode_events([first.json(), second.json()]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    assert_unresolved(&store, "another actor wrote part of the release");
}

#[test]
fn a_later_claim_can_follow_the_valid_first_event_of_a_mixed_release() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "mixed-release", "");
    let first = by(&store.actor, RELEASED, "release", &[]);
    let second = by(&store.actor, BETWEEN, "release", &[RELEASED]).replica("aaaa0002");
    let attempt = encode_events([first.json(), second.json()]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    assert_unresolved(&store, "part of the release belongs to another replica");

    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[])).unwrap();
    assert_eq!(
        store.repeat(&store.claim.2).err().unwrap().code(),
        Code::Unresolved
    );
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    recognize(&store.ws, &store.actor, &store.claim.2);
}

#[test]
fn a_pending_filename_cannot_hide_a_later_sequenced_write() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "pending-comment", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    store.between(&made(BETWEEN, "comment", &[RELEASED]));
    let pending = store.release.1.with_file_name(format!("{BETWEEN}.json"));
    std::fs::write(&pending, "{").unwrap();

    let Ok(Settlement::New { .. }) = store.repeat(&store.release.2) else {
        panic!("the comment came after the release");
    };
    assert!(pending.exists());
}

/// Puts events in the journal of another replica, which is read before the one of `REPLICA`.
fn on_another_replica(store: &Unanswered, events: &[u8]) {
    let folder = store.ws.events_dir.join("aaaa0000");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("000001.jsonl"), events).unwrap();
}

#[test]
fn a_partial_dependency_list_cannot_supersede_a_receipt() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "partial-causes", "");
    std::fs::remove_file(&store.claim.1).unwrap();
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    let invalid = by(&store.actor, BETWEEN, "comment", &[])
        .without("op")
        .with("deps", json!([RELEASED, null]));
    store.between(&encode_events([invalid.json()]).unwrap());
    assert_unresolved(&store, "a damaged command may have come before the release");
}

#[test]
fn a_misplaced_invalid_placeholder_cannot_order_two_attempts() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "misplaced-causes", "");
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[BETWEEN])).unwrap();
    let (other, _) = command_request("another-thread", "comment");
    let invalid = by(&other, BETWEEN, "comment", &[]).with("deps", json!([RELEASED, null]));
    on_another_replica(&store, &encode_events([invalid.json()]).unwrap());
    assert_unresolved(&store, "the only dependency crosses a damaged record");
    assert_eq!(
        store.repeat(&store.claim.2).err().unwrap().code(),
        Code::Unresolved
    );
    assert_eq!(store.receipts(), (true, true));
}

#[test]
fn what_was_written_since_counts_though_another_replica_has_a_record_of_the_same_id() {
    let sandbox = Sandbox::new(built_bead());
    let (someone_else, _) = command_request("someone-else", "comment");
    let claim = made(CLAIMED, "claim", &[RELEASED]);
    let comment = made(BETWEEN, "comment", &[RELEASED]);
    let after = &[RELEASED][..];
    for (name, disputed, since, causes) in [
        ("claim-disputed", CLAIMED, Since::Claimed(&claim), &[][..]),
        (
            "claim-disputed-after",
            CLAIMED,
            Since::Claimed(&claim),
            after,
        ),
        ("claim-unread", CLAIMED, Since::Claimed(b"{"), &[]),
        ("claim-unread-after", CLAIMED, Since::Claimed(b"{"), after),
        ("comment-disputed", BETWEEN, Since::Wrote(&comment), &[]),
        (
            "comment-disputed-after",
            BETWEEN,
            Since::Wrote(&comment),
            after,
        ),
    ] {
        let store = Unanswered::new(&sandbox, name, "");
        std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
        match since {
            Since::Claimed(attempt) => std::fs::write(&store.claim.0, attempt).unwrap(),
            Since::Wrote(event) => store.between(event),
        }
        let foreign = by(&someone_else, disputed, "comment", causes).replica("aaaa0000");
        on_another_replica(&store, &encode_events([foreign.json()]).unwrap());
        assert_unresolved(&store, name);
    }
}

#[test]
fn what_the_journal_of_another_machine_has_by_the_same_actor_does_not_count() {
    let sandbox = Sandbox::new(built_bead());
    for writer in ["aaaa0000", REPLICA] {
        let store = Unanswered::new(&sandbox, &format!("other-machine-{writer}"), "");
        std::fs::remove_file(&store.claim.1).unwrap();
        std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
        let there = by(&store.actor, BETWEEN, "comment", &[RELEASED]).replica(writer);
        let there = there.actor(store.actor.value.clone());
        on_another_replica(&store, &encode_events([there.json()]).unwrap());
        recognize(&store.ws, &store.actor, &store.release.2);
    }
}

#[test]
fn a_cause_whose_id_is_disputed_does_not_tell_which_of_the_two_came_before() {
    let sandbox = Sandbox::new(built_bead());
    let (someone_else, _) = command_request("someone-else", "comment");
    let theirs = by(&someone_else, CLAIMED, "comment", &[]).replica("aaaa0000");
    let store = Unanswered::new(&sandbox, "cause-disputed", "");
    on_another_replica(&store, &encode_events([theirs.json()]).unwrap());
    std::fs::write(&store.release.0, made(RELEASED, "release", &[CLAIMED])).unwrap();
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    assert_unresolved(&store, "the claim has the id of what the release knew");
}

#[test]
fn a_file_with_the_contents_of_another_attempt_does_not_tell_when_its_own_was_made() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "contents-of-another", "");
    let (first_claim, _) = record_receipt(&store.ws, BETWEEN, "");
    let first = made(BETWEEN, "claim", &[]);
    std::fs::write(first_claim, &first).unwrap();
    std::fs::write(&store.release.0, made(RELEASED, "release", &[BETWEEN])).unwrap();
    std::fs::write(&store.claim.0, &first).unwrap();
    assert_unresolved(&store, "the second claim reads as the first");
}

#[test]
fn a_conflicting_segment_event_leaves_the_whole_release_unresolved() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "disputed-release", "");
    let first = by(&store.actor, RELEASED, "release", &[]);
    let second = by(&store.actor, BETWEEN, "release", &[RELEASED]);
    let attempt = encode_events([first.json(), second.json()]).unwrap();
    std::fs::write(&store.release.0, attempt).unwrap();
    store.between(&made(BETWEEN, "comment", &[RELEASED]));
    assert_unresolved(&store, "the second release event has conflicting records");
}

#[test]
fn an_attempt_whose_event_has_a_file_of_its_own_does_not_seem_to_be_followed_by_it() {
    let sandbox = Sandbox::new(built_bead());
    let before = "0190a8a2-5e9a-7000-8000-000000000000";
    for shared in [before, CLAIMED] {
        let store = Unanswered::new(&sandbox, &format!("shared-{shared}"), "");
        let (its_own, _) = record_receipt(&store.ws, shared, "");
        let first = by(&store.actor, RELEASED, "release", &[]).json();
        let second = by(&store.actor, shared, "release", &[RELEASED]).json();
        std::fs::write(its_own, encode_events([second.clone()]).unwrap()).unwrap();
        std::fs::write(&store.release.0, encode_events([first, second]).unwrap()).unwrap();
        assert_unresolved(
            &store,
            "which file tells what belongs together is not known",
        );
    }
}
