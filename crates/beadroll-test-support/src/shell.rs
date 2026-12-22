use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::{Sandbox, executable, within};

fn check_new_script<T>(limit: Duration, mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    // A concurrent fork can retain the script's writable descriptor until exec.
    let busy =
        |r: &io::Result<T>| matches!(r, Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy);
    let mut result = run();
    if busy(&result) {
        within(limit, || {
            result = run();
            !busy(&result)
        });
    }
    result
}

/// Installs a shell script ready to run within a deadline.
#[track_caller]
pub fn timed_script(path: &Path, body: &str) {
    let script =
        format!("#!/bin/sh\nif [ \"$1\" = --check ]; then exec /bin/sh -n \"$0\"; fi\n{body}");
    executable(path, script);
    // On macOS starting a new executable for the first time can take the
    // entire deadline. Check its syntax through the script itself.
    let check = check_new_script(Duration::from_secs(2), || {
        Command::new(path).arg("--check").output()
    })
    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(
        check.status.success(),
        "invalid script {}: {}",
        path.display(),
        String::from_utf8_lossy(&check.stderr)
    );
}

impl Sandbox {
    /// Returns the installed hook, ready for a push with a deadline.
    #[track_caller]
    pub fn timed_hook(&self, name: &str, body: &str) -> PathBuf {
        let hook = self.origin().join("hooks").join(name);
        timed_script(&hook, body);
        hook
    }

    pub fn git_shim(&self, name: &str, script: impl AsRef<[u8]>) -> OsString {
        git_shim(&self.root().join(name), script)
    }

    pub fn nonzero_after_push(&self) -> OsString {
        let git = shell_quoted(git_on_path());
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = push ]; then\n  {git} \"$@\" || exit $?\n  exit 1\nfi\nexec {git} \"$@\"\n"
        );
        self.git_shim("git-wrapper", script)
    }

    pub fn advance_before_push(&self, counter: &Path) -> OsString {
        let script = r#"#!/bin/sh
if [ "$1" = push ]; then
  ahead() {
    GIT_AUTHOR_NAME=audit GIT_AUTHOR_EMAIL=audit@example.invalid \
    GIT_COMMITTER_NAME=audit GIT_COMMITTER_EMAIL=audit@example.invalid \
    @git@ --git-dir @origin@ "$@"
  }
  tip=$(ahead rev-parse refs/beads/journal) || exit 1
  tree=$(ahead rev-parse "$tip^{tree}") || exit 1
  moved=$(ahead commit-tree "$tree" -p "$tip" -m 'another push') || exit 1
  ahead update-ref refs/beads/journal "$moved" || exit 1
  echo moved >> @counter@
fi
exec @git@ "$@"
"#
        .replace("@git@", &shell_quoted(git_on_path()))
        .replace("@origin@", &shell_quoted(self.origin()))
        .replace("@counter@", &shell_quoted(counter));
        self.git_shim("competing-pushes", script)
    }
}

pub fn shell_quoted(word: impl AsRef<OsStr>) -> String {
    let word = word.as_ref();
    let text = word
        .to_str()
        .unwrap_or_else(|| panic!("{word:?} is not UTF-8"));
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Installs `script` as the only `git` of the folder `bin` and returns a PATH that finds it first.
#[track_caller]
pub fn git_shim(bin: &Path, script: impl AsRef<[u8]>) -> OsString {
    std::fs::create_dir_all(bin).unwrap_or_else(|error| panic!("{}: {error}", bin.display()));
    executable(bin.join("git"), script);
    prepend_path(bin)
}

pub fn prepend_path(dir: &Path) -> OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(dir.to_owned()).chain(std::env::split_paths(&path)))
        .expect("a PATH with the fixture directory first")
}

pub fn git_on_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let runnable = |git: &PathBuf| {
        std::fs::metadata(git)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(runnable)
        .expect("git on PATH")
}

pub fn ulimit_block(dir: &Path) -> u64 {
    let probe = dir.join("ulimit-block");
    Command::new("/bin/sh")
        .args([
            "-c",
            "ulimit -f 1; exec dd if=/dev/zero of=\"$1\" bs=4096 count=1",
        ])
        .arg("sh")
        .arg(&probe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("/bin/sh starts");
    let block = std::fs::metadata(&probe).expect("the probe").len();
    assert!([512, 1024].contains(&block), "a block of {block} bytes");
    block
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::Path;
    use std::time::Duration;

    use super::{Sandbox, check_new_script, shell_quoted};

    #[test]
    fn only_a_busy_executable_delays_the_hook_check() {
        let mut results = [Err(ErrorKind::ExecutableFileBusy.into()), Ok(())].into_iter();
        check_new_script(Duration::from_secs(1), || results.next().unwrap()).unwrap();
        assert_eq!(results.len(), 0);

        let mut denied = [Err(ErrorKind::PermissionDenied.into()), Ok(())].into_iter();
        let error =
            check_new_script(Duration::from_secs(1), || denied.next().unwrap()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(denied.len(), 1);
    }

    #[test]
    fn an_executable_that_stays_busy_preserves_the_launch_error() {
        let error =
            check_new_script::<()>(Duration::ZERO, || Err(ErrorKind::ExecutableFileBusy.into()))
                .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ExecutableFileBusy);
    }

    #[test]
    #[should_panic(expected = "invalid script")]
    fn a_malformed_hook_fails_during_setup_before_the_push() {
        let sandbox = Sandbox::selecting(std::env::current_exe().unwrap(), None);
        sandbox.timed_hook("pre-receive", "if true; then\n");
    }

    #[test]
    fn sh_reads_a_quoted_word_back_as_it_was() {
        for word in ["plain", "with space", "it's", "'", "$HOME `x` \\n"] {
            let echoed = std::process::Command::new("sh")
                .args(["-c", &format!("printf %s {}", shell_quoted(word))])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(echoed.stdout).unwrap(), word);
        }
        assert_eq!(shell_quoted(Path::new("/a b")), "'/a b'");
    }
}
