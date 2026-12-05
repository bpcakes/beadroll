mod chains;
mod forks;
mod lost_acks;
mod remote_ref;
mod segments;
mod stalls;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Machine, Sandbox, executable, git_on_path, segments_in, shell_quoted};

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
    let a = make(sandbox, "a");
    a.bead(["init", "--prefix", "audit"]);
    let created = a.bead(["create", "Original issue"]).expect("the issue");
    let key = created["id"].as_str().expect("the issue's id").to_owned();
    (a, key)
}

fn two(sandbox: &Sandbox, a: &Machine) -> Machine {
    two_with(sandbox, a, Machine::new)
}

fn two_with(sandbox: &Sandbox, a: &Machine, make: Make) -> Machine {
    a.bead(["sync"]);
    let b = make(sandbox, "b");
    b.bead(["sync"]);
    b
}

fn own_segment(machine: &Machine) -> PathBuf {
    let info = machine.bead(["info"]).expect("bead info prints a record");
    let own = info["machine"].as_str().expect("the machine's id");
    let mut found = segments_in(&machine.store().join("events").join(own));
    found.pop().expect("a segment of the machine's own journal")
}

fn remote_blob(sandbox: &Sandbox, path: &str) -> String {
    sandbox.origin_git(["show", format!("refs/beads/journal:{path}").as_str()])
}

fn git_wrapper(sandbox: &Sandbox, action: &str, marker: &Path, after: HookPosition) -> OsString {
    let folder = sandbox.root().join(format!("wrapper-{action}"));
    std::fs::create_dir_all(&folder).unwrap();
    let (git, marker) = (shell_quoted(git_on_path()), shell_quoted(marker));
    let held = if after == HookPosition::After {
        format!(
            "  {git} \"$@\"\n  status=$?\n  printf ready > {marker}\n  sleep 20\n  exit $status\n"
        )
    } else {
        format!("  printf ready > {marker}\n  sleep 20\n")
    };
    let script =
        format!("#!/bin/sh\nif [ \"$1\" = {action} ]; then\n{held}fi\nexec {git} \"$@\"\n");
    let wrapper = folder.join("git");
    executable(&wrapper, script);
    let mut path = folder.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").expect("the test's PATH"));
    path
}
