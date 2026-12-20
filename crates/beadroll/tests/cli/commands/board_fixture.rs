use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Env, ObjectFormat};
use beadroll_store::Settings;
use beadroll_test_support::{
    Invocation, Json, Machine, ProcessGroup, Run, Sandbox, SandboxInvocation, Spawned, executable,
    git, git_on_path, path_text, shell_quoted,
};
use rustix::process::{Pid, Signal};

pub(super) struct BoardCli<'a> {
    sandbox: &'a Sandbox,
    pub(super) work: PathBuf,
    pub(super) home: PathBuf,
}

impl<'a> BoardCli<'a> {
    pub(super) fn new(
        sandbox: &'a Sandbox,
        work: impl Into<PathBuf>,
        home: impl Into<PathBuf>,
    ) -> Self {
        Self {
            sandbox,
            work: work.into(),
            home: home.into(),
        }
    }

    pub(super) fn in_root(sandbox: &'a Sandbox, root: &Path) -> Self {
        let cli = Self::new(sandbox, root.join("work"), root.join("home"));
        std::fs::create_dir_all(&cli.work).unwrap();
        cli
    }

    pub(super) fn cmd(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> SandboxInvocation<'a> {
        self.sandbox
            .cmd(args)
            .cwd(&self.work)
            .env("BEAD_HOME", &self.home)
    }

    pub(super) fn pinned<'m>(
        &self,
        machine: &'m Machine,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Invocation<'m> {
        pinned_board(machine, &self.work, &self.home, args)
    }

    pub(super) fn machine_cmd<'m>(
        &self,
        machine: &'m Machine,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Invocation<'m> {
        machine
            .cmd(args)
            .cwd(&self.work)
            .env("BEAD_HOME", &self.home)
    }

    pub(super) fn store_path(&self, dir: &str) -> PathBuf {
        self.home.join(".boards").join(dir)
    }

    pub(super) fn board_dir_name(&self, alias: &str) -> String {
        let list = self.expect_json(["board", "list"]);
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
        &self,
        root: &Path,
        name: &str,
        alias: &str,
        prefix: &str,
    ) -> PathBuf {
        let remote = make_bare_remote(root, &format!("{name}.git"));
        let remote_str = path_text(&remote);
        self.expect_json([
            "board", "init", "--remote", remote_str, "--alias", alias, "--prefix", prefix,
        ]);
        remote
    }

    pub(super) fn human_cmd(
        &self,
        path: &OsStr,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> SandboxInvocation<'a> {
        self.cmd(args)
            .env("PATH", path)
            .env_remove("BEAD_AGENT")
            .env_remove("BEAD_THREAD")
            .env_remove("BEAD_ACTOR")
            .env_remove("CLAUDECODE")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("ANTIGRAVITY_AGENT")
    }

    #[track_caller]
    pub(super) fn expect_json(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Json {
        self.cmd(args).expect_json()
    }

    #[track_caller]
    pub(super) fn run(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Run {
        self.cmd(args).run()
    }
}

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

// Retain the sandbox's human board identity for tests tied to this build.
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

pub(super) fn detached_settings(home: &Path, cwd: &Path) -> Arc<Settings> {
    let mut vars = std::collections::BTreeMap::new();
    vars.insert("BEAD_HOME".into(), home.as_os_str().to_os_string());
    if let Some(path) = std::env::var_os("PATH") {
        vars.insert("PATH".into(), path);
    }
    let tmp = cwd.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    vars.insert("TMPDIR".into(), tmp.as_os_str().to_os_string());
    let mut settings = Settings::from_process(
        vars,
        Some(cwd.to_path_buf()),
        home.as_os_str().to_os_string(),
        home.to_path_buf(),
        &|_| None,
    )
    .unwrap();
    settings.git = Env::new(settings.git.vars().clone(), Some(cwd.to_path_buf()), tmp).unwrap();
    Arc::new(settings.detached().unwrap())
}

pub(super) fn remote_ref_oid(remote: &Path) -> String {
    git(["rev-parse", DEFAULT_BOARD_REF], Some(remote))
        .trim()
        .to_owned()
}

pub(super) fn make_ps_stub(root: &Path) -> PathBuf {
    let bin = root.join("ps-stub");
    std::fs::create_dir_all(&bin).unwrap();
    executable(bin.join("ps"), "#!/bin/sh\nprintf '0 /bin/zsh\\n'\n");
    bin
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
