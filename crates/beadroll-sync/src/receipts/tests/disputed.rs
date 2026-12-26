//! Records that go by an id which is not theirs alone.

use beadroll_core::code::Code;
use beadroll_store::encode_events;
use beadroll_test_support::{Sandbox, built_bead};

use super::order::Since;
use super::{BETWEEN, CLAIMED, RELEASED, REPLICA, Unanswered, by, made, recognize, record_receipt};
use crate::testing::command_request;

#[track_caller]
fn assert_unresolved(store: &Unanswered, name: &str) {
    let Err(error) = store.repeat(&store.release.2) else {
        panic!("{name}: nothing tells whether the release came last");
    };
    assert_eq!(error.code(), Code::Unresolved, "{name}: {error}");
    assert!(store.release.1.exists(), "{name}");
}

/// Puts events in the journal of another replica, which is read before the one of `REPLICA`.
fn on_another_replica(store: &Unanswered, events: &[u8]) {
    let folder = store.ws.events_dir.join("aaaa0000");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("000001.jsonl"), events).unwrap();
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
