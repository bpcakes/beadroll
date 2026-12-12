use std::sync::atomic::Ordering;

use beadroll_core::event::Field;
use beadroll_core::state::State;
use beadroll_store::Configuration;
use beadroll_sync::{ExchangeOutcome, NetworkMode};
use beadroll_test_support::events::uid;

use super::{Published, VerifySpec, after_releasing, publish_first};
use crate::testing::{
    check_release_before_read, conflicting_remotes, probe, tracker, tracker_without_remote,
    without_origin, workspace,
};

#[test]
fn with_nowhere_to_publish_what_the_write_held_is_handed_back() {
    let (sandbox, machine) = tracker();
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let (_bare, alone) = tracker_without_remote();
    let local = without_origin(&alone, Configuration::default());
    for (tracker, mode) in [(&ws, NetworkMode::Offline), (&local, NetworkMode::Online)] {
        let (held, freed) = probe();
        let Published::Unsent {
            held,
            warning: None,
        } = publish_first(tracker, mode, None, held)
        else {
            panic!("published with nowhere to send the write in {mode:?}");
        };
        assert_eq!(freed.load(Ordering::SeqCst), 0, "handed back whole");
        drop(held);
        assert_eq!(freed.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn a_remote_that_cannot_be_chosen_hands_it_back_and_says_why() {
    let (_sandbox, ws) = conflicting_remotes();
    let (held, freed) = probe();
    let Published::Unsent {
        held,
        warning: Some(warning),
    } = publish_first(&ws, NetworkMode::Online, None, held)
    else {
        panic!("a remote that cannot be chosen was exchanged with, or said nothing");
    };
    assert_eq!(warning, "recorded locally, not yet published (CONFIG)");
    assert_eq!(freed.load(Ordering::SeqCst), 0, "handed back whole");
    drop(held);
}

#[test]
fn an_exchange_lets_go_of_what_the_write_held_before_it_reads_a_state() {
    let published =
        check_release_before_read(|ws, probe| publish_first(ws, NetworkMode::Online, None, probe));
    assert!(
        matches!(
            published,
            Published::Exchanged {
                outcome: ExchangeOutcome::Synchronized
            }
        ),
        "published"
    );
}

#[test]
fn after_releasing_frees_what_was_held_before_running_the_next_step() {
    let (held, freed) = probe();
    let seen = after_releasing(held, || freed.load(Ordering::SeqCst));
    assert_eq!(seen, 1);
    assert_eq!(freed.load(Ordering::SeqCst), 1);
}

#[test]
fn a_field_check_after_publication_only_needs_a_reload_for_changed_issues() {
    let released = None::<&State>;
    let changes = [uid(1)];
    let mut spec = VerifySpec {
        check_disputed: Some((Field::Status, &[])),
        ..VerifySpec::default()
    };
    assert!(spec.check_held(released).is_some());
    spec.check_disputed = Some((Field::Status, &changes));
    assert!(spec.check_held(released).is_none());
    assert!(spec.check_held(Some(&None::<State>)).is_some());
}
