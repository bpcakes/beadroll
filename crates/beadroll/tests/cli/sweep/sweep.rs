use beadroll_test_support::pool_map;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::call::{Step, tail};
use super::run::Run;
use super::{SLICE, Schedule, Variant, schedules};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Execution {
    Sequential,
    Concurrent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleSet {
    Slice,
    Full,
}

pub(super) struct Report {
    pub(super) schedule: Schedule,
    pub(super) violations: Vec<String>,
    pub(super) steps: Vec<Step>,
}

fn run_schedule(schedule: Schedule, variant: Variant) -> Report {
    let mut run = match catch_unwind(|| Run::new(schedule, variant)) {
        Ok(run) => run,
        Err(panic) => {
            return Report {
                schedule,
                violations: vec![driver_error(panic.as_ref())],
                steps: Vec::new(),
            };
        }
    };
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| run.execute())) {
        run.violation(driver_error(panic.as_ref()));
    }
    let (violations, steps) = run.report();
    Report {
        schedule,
        violations,
        steps,
    }
}

fn driver_error(panic: &(dyn Any + Send)) -> String {
    let said = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without a message");
    format!("driver error: {said}")
}

fn describe(report: &Report, variant: Variant) -> String {
    let Schedule { op, fault, pair } = report.schedule;
    let mut text = format!("{op} {fault} {pair} ({variant:?})\n  violations:\n");
    for violation in &report.violations {
        text.push_str(&format!("    - {violation}\n"));
    }
    text.push_str("  steps:\n");
    for step in &report.steps {
        let code = step.code.as_deref().unwrap_or("-");
        text.push_str(&format!(
            "    {} on {} as {}: bead {} -> rc {} {code} ({} ms)\n",
            step.step,
            step.machine,
            step.thread,
            step.argv.join(" "),
            step.rc,
            step.ms
        ));
        if !step.rc.is(0) && !step.err.trim().is_empty() {
            text.push_str(&format!("      stderr: {}\n", tail(step.err.trim(), 300)));
        }
    }
    text
}

fn set(name: &str, value: &str) -> bool {
    std::env::var_os(name).is_some_and(|set| set == value)
}

pub(super) fn selected(
    full: ScheduleSet,
    concurrent: Execution,
    every: Vec<Schedule>,
    slice: &[Schedule],
) -> Vec<Schedule> {
    let mut chosen = if full == ScheduleSet::Full {
        every
    } else {
        slice.to_vec()
    };
    if concurrent == Execution::Concurrent {
        chosen.retain(|schedule| {
            let letters = schedule.pair.as_bytes();
            letters[0] < letters[1]
        });
    }
    chosen
}

pub(super) fn verdict(
    chosen: &[Schedule],
    variant: Variant,
    run: &(dyn Fn(Schedule) -> Report + Sync),
) -> Result<(), String> {
    let cores = std::thread::available_parallelism().map_or(4, usize::from);
    // A timed push must reach its hook within a second. Running it beside a
    // full pool of other Git processes can exhaust that budget at startup.
    let (timed, others): (Vec<_>, Vec<_>) = chosen
        .iter()
        .copied()
        .partition(|schedule| schedule.later_pushes().is_some());
    let failures: Vec<String> = [(timed, cores.min(4)), (others, cores)]
        .into_iter()
        .flat_map(|(jobs, workers)| pool_map(workers.min(jobs.len()), &jobs, |&job| run(job)))
        .filter(|report| !report.violations.is_empty())
        .map(|report| describe(&report, variant))
        .collect();
    if failures.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} of {} schedules failed:\n\n{}",
        failures.len(),
        chosen.len(),
        failures.join("\n")
    ))
}

#[test]
fn sweep() {
    let every = schedules();
    assert_eq!(
        every.len(),
        744,
        "the sweep enumerates 62 cells of 12 pairs"
    );
    assert!(
        SLICE.iter().all(|slice| every.contains(slice)),
        "the slice is part of the sweep"
    );
    let variant = Variant {
        gc: set("BEAD_SWEEP_GC", "1"),
        concurrent: set("BEAD_SWEEP_CONCURRENT", "1"),
    };
    let chosen = selected(
        if set("BEAD_SWEEP", "full") {
            ScheduleSet::Full
        } else {
            ScheduleSet::Slice
        },
        if variant.concurrent {
            Execution::Concurrent
        } else {
            Execution::Sequential
        },
        every,
        &SLICE,
    );
    if let Err(failures) = verdict(&chosen, variant, &|schedule| {
        run_schedule(schedule, variant)
    }) {
        panic!("{failures}");
    }
}
