use std::ffi::OsStr;
use std::path::Path;
use std::process::Child;

use beadroll_test_support::{Invocation, Machine};
use rustix::process::Pid;

pub(super) struct ReapOnDrop(Child);

impl ReapOnDrop {
    pub(super) fn new(child: Child) -> Self {
        Self(child)
    }

    pub(super) fn as_mut(&mut self) -> &mut Child {
        &mut self.0
    }

    pub(super) fn pid(&self) -> Pid {
        Pid::from_child(&self.0)
    }
}

impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Retain the sandbox's human board identity when a failpoint needs this build.
pub(super) fn pinned_board<'m>(
    machine: &'m Machine,
    work: &Path,
    home: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Invocation<'m> {
    machine
        .cmd(args)
        .cwd(work)
        .env("HOME", machine.home())
        .env("BEAD_HOME", home)
        .env_remove("BEAD_AGENT")
        .env_remove("BEAD_THREAD")
}
