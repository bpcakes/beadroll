use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use beadroll_core::op::OpName;
use beadroll_store::{Configuration, Workspace};
use beadroll_sync::AttemptEvent;
use beadroll_test_support::events::uid;
pub(crate) use beadroll_test_support::store::{actor, settings, without_origin, workspace};
use beadroll_test_support::{Gate, Machine, Sandbox, alongside, built_bead, git};

use crate::commands::{Held, Line, Reply};

impl Reply {
    pub(crate) fn result(self) -> beadroll_core::json::Value {
        let text = self.json.encode().expect("reply encodes");
        beadroll_core::json::parse(text.as_bytes())
            .expect("valid JSON reply")
            .value
    }
}

pub(crate) fn texts(lines: &[Line]) -> Vec<String> {
    lines.iter().map(Line::text).collect()
}

fn local_machine() -> (Sandbox, Machine) {
    let (sandbox, machine) = Sandbox::new(built_bead()).with_machine("a");
    (sandbox, machine.with_bead(built_bead()))
}

pub(crate) fn tracker() -> (Sandbox, Machine) {
    let (sandbox, machine) = local_machine();
    (sandbox, machine.initialized("ex"))
}

pub(crate) fn tracker_without_remote() -> (Sandbox, Machine) {
    let (sandbox, machine) = local_machine();
    git(["remote", "remove", "origin"], Some(machine.checkout()));
    (sandbox, machine.initialized("ex"))
}

#[derive(Debug)]
pub(crate) struct Probe(Arc<AtomicUsize>);

impl Held for Probe {}

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) fn probe() -> (Probe, Arc<AtomicUsize>) {
    let freed = Arc::new(AtomicUsize::new(0));
    (Probe(Arc::clone(&freed)), freed)
}

pub(crate) fn attempt(event_id: u64, op: OpName, issue: u64) -> AttemptEvent {
    AttemptEvent {
        id: uid(event_id),
        op,
        issue: uid(issue),
        dep: None,
    }
}

pub(crate) fn conflicting_remotes() -> (Sandbox, Workspace) {
    let (sandbox, machine) = tracker();
    let other = sandbox.bare("other.git");
    machine.bead(["sync", "--remote", other.to_str().expect("a path")]);
    let elsewhere = sandbox.root().join("elsewhere.git");
    let config = Configuration::default()
        .with_remote(elsewhere.to_str().expect("a path"))
        .unwrap();
    (sandbox, without_origin(&machine, config))
}

pub(crate) fn check_release_before_read<T>(run: impl FnOnce(&Workspace, Probe) -> T) -> T {
    let (sandbox, machine) = tracker();
    let gate = Gate::new(&sandbox, "publish-reads");
    let held = gate.at("projection.read");
    let ws = workspace(&machine, sandbox.origin(), &[("BEAD_FAILPOINTS", &held)]);
    let (probe, freed) = probe();
    let (answer, met) = alongside(
        || run(&ws, probe),
        |done| gate.meet(done, || freed.load(Ordering::SeqCst)),
    );
    assert_eq!(met, Some(1), "freed by the time the publish read a state");
    assert_eq!(ws.settings.failpoints.hits("projection.read"), 1);
    assert_eq!(freed.load(Ordering::SeqCst), 1, "and not again");
    answer
}
