mod origin;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

use crate::{InputMode, Machine, SandboxInvocation, output_with_input};

pub const UNDER_TEST: &str = "BEAD_UNDER_TEST";

fn select_bead(under_test: Option<&OsStr>, default: &Path) -> PathBuf {
    let (path, source) = match under_test.filter(|value| !value.is_empty()) {
        Some(value) => (PathBuf::from(value), UNDER_TEST),
        None => (default.to_path_buf(), "the default bead"),
    };
    assert!(
        path.is_absolute(),
        "{source} must be an absolute path, not {}",
        path.display()
    );
    path
}

pub fn built_bead() -> PathBuf {
    let test = std::env::current_exe().expect("the running test's own executable");
    bead_for_test(&test)
}

fn bead_for_test(test: &Path) -> PathBuf {
    let output = test.parent().expect("a test executable's directory");
    let profile = match output.file_name().and_then(OsStr::to_str) {
        Some("deps") => output.parent(),
        Some("out") => output
            .ancestors()
            .nth(3)
            .filter(|dir| dir.file_name() == Some(OsStr::new("build")))
            .and_then(Path::parent),
        _ => None,
    }
    .expect("a test executable in <profile>/build/<package>/<hash>/out or <profile>/deps");
    profile.join("bead")
}

pub struct Sandbox {
    root: PathBuf,
    origin: PathBuf,
    bead: PathBuf,
    _dir: TempDir,
}

impl Sandbox {
    pub fn new(default_bead: impl AsRef<Path>) -> Sandbox {
        let under_test = std::env::var_os(UNDER_TEST);
        Sandbox::selecting(default_bead, under_test.as_deref())
    }

    pub fn selecting(default_bead: impl AsRef<Path>, under_test: Option<&OsStr>) -> Sandbox {
        let bead = select_bead(under_test, default_bead.as_ref());
        assert!(
            bead.is_file(),
            "no bead at {}: build it first (`cargo build --package beadroll`, which `cargo nextest \
             run --workspace` does too), or name one in {UNDER_TEST} by its absolute path",
            bead.display()
        );
        let dir = tempfile::Builder::new()
            .prefix("bead-test-")
            .tempdir()
            .expect("a temporary directory for the sandbox");
        let root = dir.path().canonicalize().expect("the sandbox's own path");
        let sandbox = Sandbox {
            origin: root.join("origin.git"),
            root,
            bead,
            _dir: dir,
        };
        sandbox.bare("origin.git");
        let seed = sandbox.clone("seed", None);
        std::fs::write(seed.join("README.md"), "example project\n").expect("the seed's README");
        git(["add", "-A"], Some(&seed));
        git(
            crate::GIT_IDENTITY
                .into_iter()
                .chain(["commit", "-q", "-m", "init"]),
            Some(&seed),
        );
        git(["push", "-q", "origin", "HEAD:main"], Some(&seed));
        sandbox
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn origin(&self) -> &Path {
        &self.origin
    }

    pub fn records(&self, name: &str, rows: &[crate::Json]) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, crate::json_lines(rows))
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        path
    }

    pub fn fake_ssh(&self) -> PathBuf {
        let path = self.root.join("fake-ssh");
        let script = concat!(
            "#!/bin/sh\n",
            "[ \"$1\" = \"-G\" ] && exit 0\n",
            "for last; do :; done\n",
            "PATH=\"$(git --exec-path):$PATH\"\n",
            "cd \"$FAKE_SSH_ROOT\" && exec sh -c \"$last\"\n",
        );
        crate::executable(&path, script);
        path
    }

    pub fn bead(&self) -> &Path {
        &self.bead
    }

    pub fn cmd<I, S>(&self, args: I) -> SandboxInvocation<'_>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        SandboxInvocation::new(self, args)
    }

    pub fn bare(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.root.join(name);
        let args: [&OsStr; 5] = [
            "init".as_ref(),
            "-q".as_ref(),
            "--bare".as_ref(),
            "-b".as_ref(),
            "main".as_ref(),
        ];
        git(args.into_iter().chain([path.as_os_str()]), None);
        let config: [&OsStr; 4] = [
            "--git-dir".as_ref(),
            path.as_os_str(),
            "config".as_ref(),
            "receive.autogc".as_ref(),
        ];
        git(config.into_iter().chain(["false".as_ref()]), None);
        path
    }

    pub fn with_machine(self, name: &str) -> (Self, Machine) {
        let machine = Machine::new(&self, name);
        (self, machine)
    }

    pub fn with_tracker(self, name: &str, prefix: &str) -> (Self, Machine) {
        let (sandbox, machine) = self.with_machine(name);
        (sandbox, machine.initialized(prefix))
    }

    #[track_caller]
    pub fn peer_with_same_export(&self, name: &str, source: &Machine) -> Machine {
        let peer = Machine::new(self, name).synced();
        assert_eq!(source.export(), peer.export());
        peer
    }

    pub fn machines<const N: usize>(&self, names: [&str; N]) -> [Machine; N] {
        names.map(|name| Machine::new(self, name))
    }

    pub fn initialized_pair(&self, prefix: &str) -> (Machine, Machine) {
        let [a, b] = self.machines(["a", "b"]);
        (a.initialized(prefix), b)
    }

    pub fn clone(&self, name: &str, origin: Option<&Path>) -> PathBuf {
        let path = self.root.join(name);
        let from = origin.unwrap_or(&self.origin);
        let args: [&OsStr; 2] = ["clone".as_ref(), "-q".as_ref()];
        git(
            args.into_iter().chain([from.as_os_str(), path.as_os_str()]),
            None,
        );
        path
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .arg("-R")
            .arg("u+w")
            .arg(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Keeps the global and system git configuration of whoever runs the tests out of fixtures and of
/// the git a machine's bead starts; a test that needs one sets its own `GIT_CONFIG_GLOBAL` after.
pub const GIT_IDENTITY: [&str; 4] = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];

pub(crate) const NO_GLOBAL_GIT_CONFIG: [(&str, &str); 2] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

fn fixture_git(inherited: impl Iterator<Item = OsString>) -> Command {
    let mut command = Command::new("git");
    for name in inherited.filter(|name| name.as_encoded_bytes().starts_with(b"GIT_")) {
        command.env_remove(name);
    }
    command.envs(NO_GLOBAL_GIT_CONFIG);
    command.args(["-c", "maintenance.auto=false"]);
    command
}

pub fn git_command() -> Command {
    fixture_git(std::env::vars_os().map(|(name, _)| name))
}

pub fn git<I, S>(args: I, cwd: Option<&Path>) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = git_command();
    command.args(args).stdin(Stdio::null());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let output = command.output().expect("git starts");
    assert!(
        output.status.success(),
        "{command:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git's output is UTF-8")
}

fn plumbing(
    git_dir: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    name: &str,
    email: &str,
) -> Vec<u8> {
    let mut command = git_command();
    command
        .args(args)
        .current_dir(git_dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email);
    let output =
        output_with_input(&mut command, input, InputMode::BestEffort).expect("git's output");
    assert!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn printed(bytes: Vec<u8>) -> String {
    let printed = String::from_utf8(bytes).expect("git's output is UTF-8");
    printed.trim().to_owned()
}

pub fn plumbing_in(git_dir: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    printed(plumbing(git_dir, args, input, "bead", "bead@localhost"))
}

pub fn raw_tree_entry_literal(mode: &str, name: &[u8], oid: &str) -> Vec<u8> {
    let raw: Vec<u8> = (0..oid.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&oid[at..at + 2], 16).expect("a hex object id"))
        .collect();
    [mode.as_bytes(), b" ", name, b"\0", &raw].concat()
}

pub fn loose_object(git_dir: &Path, oid: &str) -> PathBuf {
    git_dir.join("objects").join(&oid[..2]).join(&oid[2..])
}

pub fn replace_loose_object(git_dir: &Path, oid: &str, replacement: &str) {
    let path = loose_object(git_dir, oid);
    std::fs::remove_file(&path).unwrap();
    std::fs::copy(loose_object(git_dir, replacement), path).unwrap();
}

pub fn unpack_objects(git_dir: &Path) {
    let packs = git_dir.join("objects/pack");
    if !packs.is_dir() {
        return;
    }
    let aside = tempfile::tempdir_in(git_dir).unwrap();
    let mut moved = Vec::new();
    for entry in std::fs::read_dir(packs).unwrap() {
        let path = entry.unwrap().path();
        let target = aside.path().join(path.file_name().unwrap());
        std::fs::rename(&path, &target).unwrap();
        if target.extension().is_some_and(|ext| ext == "pack") {
            moved.push(target);
        }
    }
    for pack in moved {
        let unpacked = git_command()
            .arg("--git-dir")
            .arg(git_dir)
            .args(["unpack-objects", "-q"])
            .stdin(Stdio::from(std::fs::File::open(pack).unwrap()))
            .output()
            .unwrap();
        assert!(
            unpacked.status.success(),
            "{}",
            String::from_utf8_lossy(&unpacked.stderr)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixtures_git_takes_none_of_the_inherited_git_variables() {
        let inherited = [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_GLOBAL",
            "GITHUB_TOKEN",
            "PATH",
        ];
        let command = fixture_git(inherited.into_iter().map(OsString::from));
        let set: Vec<_> = (command.get_envs())
            .map(|(name, value)| (name.to_str().unwrap(), value.and_then(OsStr::to_str)))
            .collect();
        assert_eq!(
            set,
            [
                ("GIT_CONFIG_GLOBAL", Some("/dev/null")),
                ("GIT_CONFIG_NOSYSTEM", Some("1")),
                ("GIT_DIR", None),
                ("GIT_INDEX_FILE", None),
            ]
        );
    }

    #[test]
    fn the_remote_journal_is_its_commit_or_none_and_a_broken_remote_panics() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        assert_eq!(sandbox.remote_journal(), None);
        let tree = sandbox.origin_git(["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let commit = sandbox.origin_git(crate::GIT_IDENTITY.into_iter().chain([
            "commit-tree",
            tree.trim(),
            "-m",
            "j",
        ]));
        let commit = commit.trim();
        sandbox.origin_git(["update-ref", "refs/beads/journal", commit]);
        assert_eq!(sandbox.remote_journal().as_deref(), Some(commit));
        std::fs::remove_dir_all(sandbox.origin()).unwrap();
        std::fs::create_dir(sandbox.origin()).unwrap();
        let broken = std::panic::catch_unwind(|| sandbox.remote_journal());
        assert!(
            broken.is_err(),
            "a remote that is no repository answered {broken:?}"
        );
    }

    #[test]
    fn a_fixtures_commit_starts_no_auto_maintenance() {
        let dir = tempfile::tempdir().unwrap();
        git(["init", "-q", "-b", "main"], Some(dir.path()));
        let traced = git_command()
            .args(crate::GIT_IDENTITY)
            .args(["commit", "-q", "--allow-empty", "-m", "m"])
            .current_dir(dir.path())
            .env("GIT_TRACE", "1")
            .stdin(Stdio::null())
            .output()
            .expect("git starts");
        assert!(traced.status.success(), "{traced:?}");
        let trace = String::from_utf8_lossy(&traced.stderr);
        assert!(trace.contains("commit"), "no trace: {trace}");
        assert!(!trace.contains("maintenance run"), "{trace}");
    }

    #[test]
    fn bead_under_test_wins_over_the_default() {
        let chosen = select_bead(Some(OsStr::new("/opt/x/bead")), Path::new("/target/bead"));
        assert_eq!(chosen, Path::new("/opt/x/bead"));
    }

    #[test]
    fn an_unset_or_empty_bead_under_test_leaves_the_default() {
        for unset in [None, Some(OsStr::new(""))] {
            assert_eq!(
                select_bead(unset, Path::new("/target/bead")),
                Path::new("/target/bead")
            );
        }
    }

    #[test]
    #[should_panic(expected = "BEAD_UNDER_TEST must be an absolute path")]
    fn a_relative_bead_under_test_is_refused() {
        select_bead(Some(OsStr::new("target/debug/bead")), Path::new("/b"));
    }

    #[test]
    #[should_panic(expected = "the default bead must be an absolute path")]
    fn a_relative_default_is_refused() {
        select_bead(None, Path::new("bead"));
    }

    #[test]
    #[should_panic(expected = "no bead at /nonexistent/bead: build it first")]
    fn a_bead_that_does_not_exist_fails_the_test_saying_how_to_build_it() {
        let _ = Sandbox::selecting(Path::new("/nonexistent/bead"), None);
    }

    #[test]
    fn the_built_bead_is_found_in_both_cargo_test_layouts() {
        for (test, bead) in [
            ("/target/debug/deps/test-hash", "/target/debug/bead"),
            (
                "/target/debug/build/beadroll-sync/hash/out/test-hash",
                "/target/debug/bead",
            ),
            (
                "/custom/target/triple/release/deps/test-hash",
                "/custom/target/triple/release/bead",
            ),
            (
                "/custom/target/triple/release/build/beadroll-sync/hash/out/test-hash",
                "/custom/target/triple/release/bead",
            ),
        ] {
            assert_eq!(bead_for_test(Path::new(test)), Path::new(bead), "{test}");
        }
    }

    #[test]
    #[should_panic(expected = "a test executable in <profile>/build")]
    fn an_unknown_test_layout_is_refused() {
        bead_for_test(Path::new("/target/debug/unknown/package/hash/out/test"));
    }

    #[test]
    fn a_push_leaves_the_remotes_objects_as_they_arrived() {
        let sandbox = Sandbox::selecting(std::env::current_exe().unwrap(), None);
        let origin = sandbox.origin();
        let remote = |args: &[&str]| {
            let git_dir: [&OsStr; 2] = ["--git-dir".as_ref(), origin.as_os_str()];
            git(git_dir.into_iter().chain(args.iter().map(OsStr::new)), None)
        };
        let candidates = sandbox.root().join("candidates");
        std::fs::create_dir(&candidates).unwrap();
        let paths: Vec<String> = (0..2000)
            .map(|n| {
                let path = candidates.join(n.to_string());
                std::fs::write(&path, format!("loose object {n}\n")).unwrap();
                path.display().to_string()
            })
            .collect();
        let mut hash = vec!["hash-object"];
        hash.extend(paths.iter().map(String::as_str));
        let ids = remote(&hash);
        let named_17: Vec<&str> = ids
            .lines()
            .zip(&paths)
            .filter(|(id, _)| id.starts_with("17"))
            .map(|(_, path)| path.as_str())
            .take(2)
            .collect();
        let mut write = vec!["hash-object", "-w"];
        write.extend(&named_17);
        remote(&write);
        let seventeen = std::fs::read_dir(origin.join("objects").join("17")).unwrap();
        assert!(seventeen.count() >= 2, "{named_17:?}");
        remote(&["config", "maintenance.autoDetach", "false"]);
        remote(&["config", "gc.autoDetach", "false"]);
        let work = sandbox.clone("pusher", None);
        let commit = ["commit", "-q", "--allow-empty", "-m", "pushed"];
        git(crate::GIT_IDENTITY.into_iter().chain(commit), Some(&work));
        git(["push", "-q", "origin", "HEAD:main"], Some(&work));
        let pushed = git(["rev-parse", "HEAD"], Some(&work));
        let pushed = pushed.trim();
        let loose = loose_object(origin, pushed);
        let packs: Vec<_> = std::fs::read_dir(origin.join("objects").join("pack"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(loose.exists(), "the pushed commit was packed: {packs:?}");
        assert!(packs.is_empty(), "the remote repacked itself: {packs:?}");
    }
}
