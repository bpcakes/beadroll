use std::collections::HashSet;
use std::sync::Mutex;

use super::call::Rc;
use super::sweep::{Report, selected, verdict};
use super::{FAULTS, SLICE, Schedule, Variant, fault_fired, schedule, schedules};
use crate::sweep::FaultProgress;
use crate::sweep::sweep::{Execution, ScheduleSet};

const RETRIES: [&str; 5] = ["RD", "RO", "RS", "OR", "SR"];

fn sweep_of(set: ScheduleSet, slice: &[Schedule], failed: Option<Schedule>) -> Result<(), String> {
    let chosen = selected(set, Execution::Sequential, schedules(), slice);
    let sequential = Variant {
        gc: false,
        concurrent: false,
    };
    let pending = Mutex::new(chosen.iter().copied().collect::<HashSet<_>>());
    let result = verdict(&chosen, sequential, &|schedule| {
        assert!(pending.lock().unwrap().remove(&schedule), "{schedule:?}");
        Report {
            schedule,
            violations: if Some(schedule) == failed {
                vec!["injected failure".to_owned()]
            } else {
                Vec::new()
            },
            steps: Vec::new(),
        }
    });
    assert!(pending.into_inner().unwrap().is_empty());
    result
}

#[test]
fn every_failed_schedule_fails_the_sweep() {
    let mut failing: Vec<Schedule> = ["close", "delete"]
        .into_iter()
        .flat_map(|op| RETRIES.map(|pair| schedule(op, "crash-before-push", pair)))
        .collect();
    failing.extend([
        schedule("claim", "crash-after-push", "RO"),
        schedule("reclaim", "crash-after-push", "OR"),
        schedule("reclaim", "timeout-fenced", "OR"),
        schedule("close", "timeout-landed", "DR"),
        schedule("sync", "timeout-fenced", "DO"),
    ]);
    for (set, count) in [
        (ScheduleSet::Slice, 1),
        (ScheduleSet::Full, schedules().len()),
    ] {
        for &only in &failing {
            let message =
                sweep_of(set, &[only], Some(only)).expect_err("a failed schedule fails the sweep");
            assert!(
                message.starts_with(&format!("1 of {count} schedules failed")),
                "{message}"
            );
            assert!(message.contains("injected failure"), "{message}");
        }
    }
}

#[test]
fn successful_schedules_pass() {
    for set in [ScheduleSet::Slice, ScheduleSet::Full] {
        assert_eq!(sweep_of(set, &SLICE, None), Ok(()), "{set:?}");
    }
}

#[test]
fn default_slice_retries_crashed_owner_close_and_delete() {
    for op in ["close", "delete"] {
        let retried = SLICE.iter().any(|slice| {
            slice.op == op && slice.fault == "crash-before-push" && RETRIES.contains(&slice.pair)
        });
        assert!(
            retried,
            "the slice retries no {op} crashed before publishing"
        );
    }
}

#[test]
fn a_fault_that_never_fired_fails_its_schedule() {
    for fault in FAULTS {
        assert!(
            !fault_fired(fault, Rc::Exit(0), FaultProgress::Continued),
            "{fault} after exit 0"
        );
        assert!(
            !fault_fired(fault, Rc::Hang, FaultProgress::Continued),
            "{fault} after a hang"
        );
    }
    assert!(fault_fired(
        "crash-before-push",
        Rc::Exit(98),
        FaultProgress::Continued
    ));
    assert!(!fault_fired(
        "crash-before-push",
        Rc::Exit(99),
        FaultProgress::Continued
    ));
    assert!(fault_fired(
        "crash-after-push",
        Rc::Exit(99),
        FaultProgress::Continued
    ));
    assert!(!fault_fired(
        "crash-after-push",
        Rc::Exit(98),
        FaultProgress::Continued
    ));
    for fault in ["kill-confirm", "kill-write-pending", "kill-write-confirm"] {
        assert!(
            fault_fired(fault, Rc::Exit(-9), FaultProgress::Continued),
            "{fault}"
        );
        assert!(
            !fault_fired(fault, Rc::Exit(1), FaultProgress::Continued),
            "{fault}"
        );
    }
    for fault in ["timeout-fenced", "timeout-landed"] {
        assert!(
            fault_fired(fault, Rc::Exit(1), FaultProgress::Stalled),
            "{fault}"
        );
        assert!(
            fault_fired(fault, Rc::Exit(0), FaultProgress::Stalled),
            "{fault}"
        );
    }
}

#[test]
fn the_slice_stops_a_sync_at_its_push() {
    let pushed = SLICE.iter().any(|slice| {
        slice.op == "sync" && matches!(slice.fault, "crash-before-push" | "crash-after-push")
    });
    assert!(pushed, "the slice stops no sync at its push");
}
