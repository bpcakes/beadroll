//! Claims, takeovers and releases over generated schedules: several actors on several stores,
//! interleaved and killed between any two effects, over a remote that loses replies and holds
//! pushes. Real replay judges who owns what. The remote never goes back from a version it has
//! accepted, since no order of steps could then keep an accepted claim.
//! `BEAD_SCHEDULES` sets how many are run. The seeds count from one, so a longer run repeats a
//! shorter one first. A run shorter than the default need not meet every fault.

mod effects;
mod offline;
mod schedule;
mod sync;
mod world;

use std::collections::BTreeMap;

use schedule::{Outcome, run};
use world::{Property, Undone};

use crate::testing::tape::{Tape, shrink};

const SCHEDULES: u64 = 5_000;

const FAULTS: [&str; 26] = [
    "cancelled-in-pause",
    "cancelled-in-push",
    "conflicting-record",
    "crash",
    "damaged-in-place",
    "damaged-receipt",
    "displaced",
    "failed-between-receipts",
    "failed-flush",
    "failed-git",
    "failed-lock",
    "failed-read",
    "failed-removal",
    "failed-write",
    "garbled-attempt",
    "held-push",
    "killed-in-push",
    "landed-late",
    "lost-push",
    "lost-reply",
    "never-started",
    "refused",
    "rejected-in-place",
    "unreachable",
    "unread-attempt",
    "unread-receipt",
];

const ANSWERS: [&str; 8] = [
    "built",
    "confirmed",
    "confirmed-beside-pending",
    "declined",
    "failed",
    "recognized",
    "recognized-beside-pending",
    "recognized-beside-unpublished",
];

fn shrunk(whole: &Outcome, undone: Option<Undone>) -> Outcome {
    let choices = shrink(whole.choices.clone(), |choices| {
        run(Tape::replayed(choices), undone).property() == whole.property()
    });
    run(Tape::replayed(&choices), undone)
}

/// The first schedule that breaks `property` with `undone` undone.
fn breaking(property: Property, undone: Undone) -> Outcome {
    (1..=SCHEDULES)
        .map(|seed| run(Tape::seeded(seed), Some(undone)))
        .find(|outcome| outcome.property() == Some(property))
        .unwrap_or_else(|| panic!("no schedule breaks {property:?} with {undone:?} undone"))
}

#[test]
fn an_accepted_change_of_ownership_stands_and_is_answered_for() {
    let schedules = std::env::var("BEAD_SCHEDULES").map_or(SCHEDULES, |schedules| {
        schedules.parse().expect("BEAD_SCHEDULES is a number")
    });
    let mut fired: BTreeMap<&str, u64> = BTreeMap::new();
    let mut answers: BTreeMap<&str, u64> = BTreeMap::new();
    for seed in 1..=schedules {
        let outcome = run(Tape::seeded(seed), None);
        if outcome.broken.is_some() {
            let Outcome { broken, trace, .. } = shrunk(&outcome, None);
            panic!("schedule {seed} breaks {broken:?}\n{}", trace.join("\n"));
        }
        for (fault, times) in outcome.fired {
            *fired.entry(fault).or_default() += times;
        }
        for (answer, times) in outcome.answers {
            *answers.entry(answer).or_default() += times;
        }
    }
    if schedules >= SCHEDULES {
        let met: Vec<&str> = fired.keys().copied().collect();
        assert_eq!(met, FAULTS, "{fired:?}");
        let given: Vec<&str> = answers.keys().copied().collect();
        assert_eq!(given, ANSWERS, "{answers:?}");
    }
}

#[test]
fn undoing_a_protection_does_the_harm_it_guards_against() {
    for (undone, harm) in [
        (Undone::Fence, Property::GivenUpNeverLands),
        (Undone::FenceWithoutChange, Property::GivenUpNeverLands),
        (Undone::UncertainAnswer, Property::GivenUpNeverLands),
        (Undone::UncertainAnswer, Property::AcceptedIsNotGivenUp),
        (Undone::Pending, Property::AnswersOnceNothingCanLand),
        (Undone::Receipt, Property::AcceptedOnce),
        (Undone::DamagedReceipt, Property::AnswersWithWhatWasAccepted),
        (Undone::Merge, Property::AcceptedStays),
        (Undone::Lease, Property::AcceptedStays),
    ] {
        breaking(harm, undone);
    }
}

#[test]
fn a_tape_that_is_over_or_all_zeros_starts_no_command() {
    for choices in [vec![], vec![0; 500]] {
        let trace = run(Tape::replayed(&choices), None).trace;
        assert_eq!(trace[0], "settling", "{}", trace.join("\n"));
    }
}

#[test]
fn a_failing_schedule_shrinks_to_a_shorter_one_that_fails_alike() {
    let whole = breaking(Property::GivenUpNeverLands, Undone::Fence);
    let shrunk = shrunk(&whole, Some(Undone::Fence));
    assert_eq!(shrunk.property(), whole.property());
    assert!(shrunk.choices.len() < whole.choices.len());
}

#[test]
fn a_misclassified_claim_retry_that_becomes_a_no_op_is_caught() {
    let outcome = schedule::run_misclassified_claim_retry();
    assert_eq!(
        outcome.property(),
        Some(Property::AnswersWithWhatWasAccepted),
        "{:?}\n{}",
        outcome.broken,
        outcome.trace.join("\n")
    );
}
