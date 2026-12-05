use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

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

fn run_all(chosen: &[Schedule], run: &(dyn Fn(Schedule) -> Report + Sync)) -> Vec<Report> {
    let cores = std::thread::available_parallelism().map_or(4, usize::from);
    let workers = cores.min(chosen.len()).max(1);
    let next = AtomicUsize::new(0);
    let reports = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some(schedule) = chosen.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let report = run(*schedule);
                    let mut reports = reports.lock().unwrap_or_else(PoisonError::into_inner);
                    reports.push(report);
                }
            });
        }
    });
    let mut reports = reports.into_inner().unwrap_or_else(PoisonError::into_inner);
    let place = |report: &Report| chosen.iter().position(|s| *s == report.schedule);
    reports.sort_by_key(place);
    reports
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
    let reports = run_all(chosen, run);
    let failures: Vec<String> = reports
        .iter()
        .filter(|report| !report.violations.is_empty())
        .map(|report| describe(report, variant))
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
        660,
        "the sweep enumerates 55 cells of 12 pairs"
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
