use std::sync::atomic::{AtomicUsize, Ordering};

use beadroll_core::json::{Object, Value};
use beadroll_sync::{ExchangeOutcome, NetworkMode};
use beadroll_test_support::Gate;

use super::{Published, after_releasing, publish_first};
use crate::testing::{probe, tracker, tracker_without_remote, without_origin, workspace};

#[test]
fn with_nowhere_to_publish_what_the_write_held_is_handed_back() {
    let (sandbox, machine) = tracker();
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let (held, freed) = probe();
    let Published::Unsent {
        held,
        warning: None,
    } = publish_first(&ws, NetworkMode::Offline, None, held)
    else {
        panic!("an offline write was published");
    };
    assert_eq!(freed.load(Ordering::SeqCst), 0, "handed back whole");
    drop(held);
    let (_bare, alone) = tracker_without_remote();
    let ws = without_origin(&alone, Object::new());
    let (held, freed) = probe();
    let Published::Unsent {
        held,
        warning: None,
    } = publish_first(&ws, NetworkMode::Online, None, held)
    else {
        panic!("a write with no remote was published");
    };
    assert_eq!(freed.load(Ordering::SeqCst), 0, "handed back whole");
    drop(held);
}

#[test]
fn a_remote_that_cannot_be_chosen_hands_it_back_and_says_why() {
    let (sandbox, machine) = tracker();
    let other = sandbox.bare("other.git");
    machine.bead(["sync", "--remote", other.to_str().expect("a path")]);
    let mut config = Object::new();
    let elsewhere = sandbox.root().join("elsewhere.git");
    config.insert(
        "remote".into(),
        Value::from(elsewhere.to_str().expect("a path")),
    );
    let ws = without_origin(&machine, config);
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
    let (sandbox, machine) = tracker();
    let gate = Gate::new(&sandbox, "exchange-reads");
    let held = gate.at("projection.read");
    let ws = workspace(&machine, sandbox.origin(), &[("BEAD_FAILPOINTS", &held)]);
    let (probe, freed) = probe();
    let finished = AtomicUsize::new(0);
    let (published, met) = std::thread::scope(|scope| {
        let meeting = scope.spawn(|| {
            let done = || finished.load(Ordering::SeqCst) > 0;
            gate.meet(&done, || freed.load(Ordering::SeqCst))
        });
        let published = publish_first(&ws, NetworkMode::Online, None, probe);
        finished.store(1, Ordering::SeqCst);
        let met = meeting
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (published, met)
    });
    assert_eq!(
        met,
        Some(1),
        "let go of by the time the exchange read a state"
    );
    assert_eq!(ws.settings.failpoints.hits("projection.read"), 1);
    assert!(
        matches!(
            published,
            Published::Exchanged {
                outcome: ExchangeOutcome::Synchronized
            }
        ),
        "published"
    );
    assert_eq!(freed.load(Ordering::SeqCst), 1, "and not again");
}

#[test]
fn after_releasing_frees_what_was_held_before_running_the_next_step() {
    let (held, freed) = probe();
    let seen = after_releasing(held, || freed.load(Ordering::SeqCst));
    assert_eq!(seen, 1);
    assert_eq!(freed.load(Ordering::SeqCst), 1);
}
