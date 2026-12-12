mod command;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

pub use command::SandboxInvocation;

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
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        git(
            identity.into_iter().chain(["commit", "-q", "-m", "init"]),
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

    pub fn origin_git<I, S>(&self, args: I) -> String
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let at = [OsStr::new("--git-dir"), self.origin.as_os_str()];
        git(
            at.into_iter()
                .map(OsStr::to_owned)
                .chain(args.into_iter().map(|a| a.as_ref().to_owned())),
            None,
        )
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

    pub fn origin_plumbing(&self, args: &[&str], input: Option<&[u8]>) -> String {
        plumbing(&self.origin, args, input, "t", "t@example.invalid")
    }

    pub fn journal_tip(&self) -> String {
        self.remote_journal().expect("a remote journal")
    }

    pub fn remote_journal(&self) -> Option<String> {
        let output = git_command()
            .arg("--git-dir")
            .arg(&self.origin)
            .args(["rev-parse", "--verify", "--quiet", "refs/beads/journal"])
            .stdin(Stdio::null())
            .output()
            .expect("git starts");
        match output.status.code() {
            Some(0) => Some(
                String::from_utf8(output.stdout)
                    .expect("a commit id")
                    .trim()
                    .to_owned(),
            ),
            Some(1) if output.stdout.is_empty() => None,
            _ => panic!(
                "git rev-parse refs/beads/journal on the remote failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ),
        }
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

    pub fn bare(&self, name: &str) -> PathBuf {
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
) -> String {
    let mut command = git_command();
    command
        .args(args)
        .current_dir(git_dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("git starts");
    let pipe = child.stdin.take();
    let output = std::thread::scope(|scope| {
        if let (Some(mut pipe), Some(input)) = (pipe, input) {
            scope.spawn(move || std::io::Write::write_all(&mut pipe, input));
        }
        child.wait_with_output().expect("git's output")
    });
    assert!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout).expect("git's output is UTF-8");
    printed.trim().to_owned()
}

pub fn plumbing_in(git_dir: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    plumbing(git_dir, args, input, "bead", "bead@localhost")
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
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let commit =
            sandbox.origin_git(
                identity
                    .into_iter()
                    .chain(["commit-tree", tree.trim(), "-m", "j"]),
            );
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
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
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
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let commit = ["commit", "-q", "--allow-empty", "-m", "pushed"];
        git(identity.into_iter().chain(commit), Some(&work));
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
