#![cfg(test)]

mod children;
mod commands;
mod compat;
mod fixtures;
mod golden;
mod hardening;
mod parity;
mod protocol;
mod replay;
mod storage;
mod stress;
mod support;
mod sweep;

use beadroll_test_support::{Machine, Sandbox};

pub(crate) fn sandbox() -> Sandbox {
    Sandbox::new(env!("CARGO_BIN_EXE_bead"))
}

pub(crate) fn this_build(sandbox: &Sandbox, name: &str) -> Machine {
    Machine::new(sandbox, name).with_bead(env!("CARGO_BIN_EXE_bead"))
}

pub(crate) fn fresh_machine(name: &str) -> (Sandbox, Machine) {
    sandbox().with_machine(name)
}

pub(crate) fn fresh_this_build_machine(name: &str) -> (Sandbox, Machine) {
    let sandbox = sandbox();
    let machine = this_build(&sandbox, name);
    (sandbox, machine)
}

pub(crate) fn tracker(name: &str) -> (Sandbox, Machine) {
    sandbox().with_tracker(name, "ex")
}

pub(crate) fn this_build_tracker(name: &str) -> (Sandbox, Machine) {
    let (sandbox, machine) = fresh_this_build_machine(name);
    (sandbox, machine.initialized("ex"))
}

pub(crate) fn tracker_with_new_peer() -> (Sandbox, Machine, Machine) {
    let (sandbox, a) = tracker("a");
    let b = Machine::new(&sandbox, "b");
    (sandbox, a, b)
}

pub(crate) use beadroll_test_support::GIVE_UP_ON_A_HELD_PUSH;
