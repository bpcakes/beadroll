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

pub(crate) fn rust_only(sandbox: &Sandbox, name: &str) -> Machine {
    Machine::new(sandbox, name).with_bead(env!("CARGO_BIN_EXE_bead"))
}

pub(crate) fn fresh_machine(name: &str) -> (Sandbox, Machine) {
    let sandbox = sandbox();
    let machine = Machine::new(&sandbox, name);
    (sandbox, machine)
}

pub(crate) fn fresh_rust_machine(name: &str) -> (Sandbox, Machine) {
    let sandbox = sandbox();
    let machine = rust_only(&sandbox, name);
    (sandbox, machine)
}

pub(crate) fn tracker(name: &str) -> (Sandbox, Machine) {
    let (sandbox, machine) = fresh_machine(name);
    (sandbox, machine.initialized("ex"))
}

pub(crate) fn rust_only_tracker(name: &str) -> (Sandbox, Machine) {
    let (sandbox, machine) = fresh_rust_machine(name);
    (sandbox, machine.initialized("ex"))
}

pub(crate) fn tracker_with_new_peer() -> (Sandbox, Machine, Machine) {
    let (sandbox, a) = tracker("a");
    let b = Machine::new(&sandbox, "b");
    (sandbox, a, b)
}

pub(crate) const GIVE_UP_ON_A_HELD_PUSH: &str = "10";
