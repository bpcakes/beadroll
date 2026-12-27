//! Exchanges over generated schedules: several commands on several stores, interleaved and killed
//! between any two effects, over a remote that loses replies, holds pushes and is rolled back.
//! `BEAD_SCHEDULES` sets how many are run. The seeds count from one, so a longer run repeats a
//! shorter one first. A run shorter than the default need not meet every fault.

mod effects;
mod schedule;
mod world;

use std::collections::BTreeMap;

use schedule::{Outcome, run};
use world::{Property, Undone};

use crate::testing::tape::{Tape, shrink};

const SCHEDULES: u64 = 5_000;

const FAULTS: [&str; 27] = [
    "busy-lock",
    "cancelled-in-pause",
    "cancelled-validation",
    "crash",
    "damaged-before-fetch",
    "damaged-before-push",
    "damaged-in-place",
    "displaced",
    "failed-flush",
    "failed-git",
    "failed-read",
    "failed-write",
    "held-push",
    "invalid-board",
    "killed-in-push",
    "landed-after-rollback",
    "landed-late",
    "lost-push",
    "lost-reply",
    "never-started",
    "ref-deleted",
    "ref-restored",
    "refused",
    "rejected-every-round",
    "rejected-in-place",
    "rolled-back",
    "unreachable",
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
fn generated_exchanges_answer_truly_and_lose_nothing() {
    let schedules = std::env::var("BEAD_SCHEDULES").map_or(SCHEDULES, |schedules| {
        schedules.parse().expect("BEAD_SCHEDULES is a number")
    });
    let mut fired: BTreeMap<&str, u64> = BTreeMap::new();
    for seed in 1..=schedules {
        let outcome = run(Tape::seeded(seed), None);
        if outcome.broken.is_some() {
            let Outcome { broken, trace, .. } = shrunk(&outcome, None);
            panic!("schedule {seed} breaks {broken:?}\n{}", trace.join("\n"));
        }
        for (fault, times) in outcome.fired {
            *fired.entry(fault).or_default() += times;
        }
    }
    if schedules >= SCHEDULES {
        let met: Vec<&str> = fired.keys().copied().collect();
        assert_eq!(met, FAULTS, "{fired:?}");
    }
}

#[test]
fn undoing_a_protection_does_the_harm_it_guards_against() {
    for (undone, harm) in [
        (Undone::DirtyMark, Property::ForgetLosesNothing),
        (Undone::DigestsBeforePush, Property::ForgetLosesNothing),
        (Undone::Marker, Property::PushIsOnRecord),
        (Undone::LaterMarker, Property::PushIsOnRecord),
        (Undone::PriorMarker, Property::PushIsOnRecord),
        (Undone::UncertainAnswer, Property::UnconfirmedCannotLand),
        (
            Undone::FetchAfterRejection,
            Property::RetrySeesTheRemoteMove,
        ),
        (Undone::Merge, Property::PushOnlyAdds),
        (Undone::OthersEvents, Property::ConfirmedReachedTheRemote),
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
fn a_schedule_cut_short_still_finishes_every_command_it_started() {
    for seed in 1..=200 {
        let whole = run(Tape::seeded(seed), None).choices;
        let trace = run(Tape::replayed(&whole[..whole.len() / 4]), None).trace;
        let lines = |said: &str| {
            let explored = trace.iter().take_while(|line| *line != "settling");
            explored.filter(|line| line.contains(said)).count()
        };
        let killed = lines("fault: crash") + lines("fault: killed-in-push");
        let (started, answered) = (lines(" starts on "), lines(" answers "));
        assert_eq!(started, answered + killed, "{}", trace.join("\n"));
    }
}

#[test]
fn a_write_goes_no_further_than_its_pull_allows() {
    let (mut ended, mut kept) = (0, 0);
    for seed in 1..=500 {
        let trace = run(Tape::seeded(seed), None).trace;
        for start in &trace {
            let Some((id, kind)) = start.split_once(" starts on ") else {
                continue;
            };
            let said = |what: &str| {
                let mut lines = trace
                    .iter()
                    .filter(|line| line.starts_with(&format!("{id} ")));
                lines.any(|line| line.contains(what))
            };
            if kind.ends_with("Pull") || kind.ends_with("Sync") || !said("pulled: Failed") {
                continue;
            }
            let unreachable = said("pulled: Failed(RemoteUnreachable");
            let goes_on = unreachable && !kind.contains("RequirePull");
            if !goes_on {
                assert!(!said(": append"), "{}", trace.join("\n"));
            }
            for further in [": commit", ": push", "answers Confirmed"] {
                assert!(!said(further), "{}", trace.join("\n"));
            }
            ended += usize::from(said("answers that it wrote nothing"));
            kept += usize::from(goes_on && said(": append"));
        }
    }
    assert!(
        ended > 0 && kept > 0,
        "{ended} ended, {kept} kept their event"
    );
}

#[test]
fn a_failing_schedule_shrinks_to_a_shorter_one_that_fails_alike() {
    let whole = breaking(Property::UnconfirmedCannotLand, Undone::UncertainAnswer);
    let shrunk = shrunk(&whole, Some(Undone::UncertainAnswer));
    assert_eq!(shrunk.property(), whole.property());
    assert!(shrunk.trace.len() < whole.trace.len());
}
