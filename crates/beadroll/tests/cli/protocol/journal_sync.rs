mod chains;
mod forks;
mod lost_acks;
mod remote_ref;
mod segments;
mod stalls;

use std::ffi::OsString;
use std::path::PathBuf;

use crate::fixtures::last_own_segment;

use beadroll_test_support::{Machine, Open, Sandbox, git_on_path, shell_quoted};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookPosition {
    Before,
    After,
}

type Make = fn(&Sandbox, &str) -> Machine;

fn setup(sandbox: &Sandbox) -> (Machine, String) {
    setup_with(sandbox, Machine::new)
}

fn setup_with(sandbox: &Sandbox, make: Make) -> (Machine, String) {
    let a = make(sandbox, "a").initialized("audit");
    let key = a.create("Original issue");
    (a, key)
}

fn two(sandbox: &Sandbox, a: &Machine) -> Machine {
    two_with(sandbox, a, Machine::new)
}

fn two_with(sandbox: &Sandbox, a: &Machine, make: Make) -> Machine {
    a.sync();
    make(sandbox, "b").synced()
}

struct GitWrapper {
    path: OsString,
    marker: PathBuf,
    _release: Open,
}

fn git_wrapper(sandbox: &Sandbox, action: &str, position: HookPosition) -> GitWrapper {
    let git = shell_quoted(git_on_path());
    let marker = sandbox.root().join(format!("{action}.ready"));
    let release = Open(marker.with_extension("go"));
    let pause = format!(": > {}\n{}", shell_quoted(&marker), release.shell_wait());
    let held = match position {
        HookPosition::Before => pause,
        HookPosition::After => format!("{git} \"$@\"\nstatus=$?\n{pause}\nexit $status"),
    };
    let script =
        format!("#!/bin/sh\nif [ \"$1\" = {action} ]; then\n{held}\nfi\nexec {git} \"$@\"\n");
    GitWrapper {
        path: sandbox.git_shim(&format!("wrapper-{action}"), script),
        marker,
        _release: release,
    }
}
