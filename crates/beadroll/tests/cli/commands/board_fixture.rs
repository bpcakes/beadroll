use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

use beadroll_git::ObjectFormat;
use beadroll_test_support::{
    Invocation, Machine, ProcessGroup, Run, Sandbox, SandboxInvocation, Spawned, git, git_on_path,
    path_text, shell_quoted,
};
use rustix::process::{Pid, Signal};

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

pub(super) fn interrupt_board_during_git(
    sandbox: &Sandbox,
    command: SandboxInvocation<'_>,
    operation: &str,
    signal: Signal,
    timeout: Duration,
) -> Run {
    let marker = sandbox.root().join("git-started");
    let path = sandbox.git_shim(
        "git-shim",
        format!(
            "#!/bin/sh\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = {} ]; then\n\
                 printf x > {}\n\
                 exec sleep 30\n\
               fi\n\
             done\n\
             exec {} \"$@\"\n",
            shell_quoted(operation),
            shell_quoted(&marker),
            shell_quoted(git_on_path()),
        ),
    );
    let mut child = Spawned::start(command.env("PATH", path).command(), ProcessGroup::Inherited);
    child.wait_for(&marker, timeout);
    child.signal(signal).unwrap();
    child.communicate(timeout)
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

pub(super) fn make_bare_remote(root: &Path, name: &str) -> PathBuf {
    make_bare_remote_with_format(root, name, ObjectFormat::Sha1)
}

pub(super) fn make_bare_remote_with_format(
    root: &Path,
    name: &str,
    format: ObjectFormat,
) -> PathBuf {
    let remote = root.join(name);
    std::fs::create_dir_all(&remote).unwrap();
    match format {
        ObjectFormat::Sha256 => {
            git(["init", "--bare", "--object-format=sha256"], Some(&remote));
        }
        ObjectFormat::Sha1 => {
            git(["init", "--bare"], Some(&remote));
        }
    }
    remote
}

pub(super) fn board_dir(sandbox: &Sandbox, work: &Path, home: &Path, alias: &str) -> String {
    let list = sandbox
        .cmd(["board", "list"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    list["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["alias"].as_str() == Some(alias))
        .unwrap()["dir"]
        .as_str()
        .unwrap()
        .to_owned()
}

pub(super) fn init_named_board(
    sandbox: &Sandbox,
    root: &Path,
    work: &Path,
    home: &Path,
    name: &str,
    alias: &str,
    prefix: &str,
) -> PathBuf {
    let remote = make_bare_remote(root, &format!("{name}.git"));
    let remote_str = path_text(&remote);
    sandbox
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", alias, "--prefix", prefix,
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    remote
}
