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

pub(crate) const GIVE_UP_ON_A_HELD_PUSH: &str = "10";
