use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Output};

use crate::Json;

fn text(bytes: Vec<u8>, stream: &str) -> String {
    String::from_utf8(bytes).unwrap_or_else(|error| panic!("bead's {stream} is not UTF-8: {error}"))
}

#[derive(Debug)]
#[must_use = "check the command's outcome (for example with assert_ok() or returncode())"]
pub struct Run {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    #[track_caller]
    pub fn utf8(output: Output) -> Self {
        Self {
            status: output.status,
            stdout: text(output.stdout, "standard output"),
            stderr: text(output.stderr, "standard error"),
        }
    }

    pub fn lossy(output: Output) -> Self {
        Self {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    #[track_caller]
    pub fn assert_ok(&self) -> &Self {
        self.check_success(|| "bead".to_owned())
    }

    #[track_caller]
    pub(crate) fn check_success(&self, command: impl FnOnce() -> String) -> &Self {
        assert!(
            self.status.success(),
            "{} exited with {}: stderr={:?} stdout={:?}",
            command(),
            self.status,
            self.stderr,
            self.stdout
        );
        self
    }

    /// Returns the single document printed by a successful command.
    #[track_caller]
    pub fn assert_json(&self) -> Json {
        self.assert_ok().json_document(|| "bead".to_owned())
    }

    #[track_caller]
    pub(crate) fn json_document(&self, command: impl FnOnce() -> String) -> Json {
        match crate::parse_json(&self.stdout) {
            Ok(document) => document,
            Err(error) => panic!("{} printed no JSON ({error}): {}", command(), self.stdout),
        }
    }

    /// Returns this run after checking its exit code or the negative signal number.
    #[track_caller]
    pub fn assert_exit(&self, expected: i32) -> &Self {
        assert_eq!(self.returncode(), expected, "exit status for {self:?}");
        self
    }

    /// Checks the JSON error on stderr independently of the process exit status.
    #[track_caller]
    pub fn assert_error_code(&self, expected: &str) {
        let actual = reported_code(self);
        assert_eq!(actual.as_deref(), Some(expected), "error code for {self:?}");
    }

    pub fn returncode(&self) -> i32 {
        match (self.status.code(), self.status.signal()) {
            (Some(code), _) => code,
            (None, Some(signal)) => -signal,
            (None, None) => panic!("{:?} has neither an exit code nor a signal", self.status),
        }
    }

    pub fn crashed(&self) -> bool {
        self.stderr.contains("panicked at") || matches!(self.returncode(), 101 | -6 | -11)
    }
}

pub fn code(run: &Run) -> String {
    reported_code(run).unwrap_or_else(|| panic!("bead reported no error code: {}", run.stderr))
}

pub fn reported_code(run: &Run) -> Option<String> {
    let document = crate::parse_json(&run.stderr).ok()?;
    document["error"]["code"].as_str().map(str::to_owned)
}

pub fn failure_code(run: &Run) -> Option<String> {
    reported_code(run).or_else(|| run.crashed().then(|| "CRASH".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_assertions_check_success_exit_status_and_error_code_independently() {
        let ok = Run {
            status: ExitStatus::from_raw(0),
            stdout: "hello".to_owned(),
            stderr: String::new(),
        };
        assert_eq!(ok.assert_ok().stdout, "hello");
        let failed = Run {
            status: ExitStatus::from_raw(2 << 8),
            stdout: String::new(),
            stderr: r#"{"error":{"code":"USAGE"}}"#.to_owned(),
        };
        failed.assert_exit(2).assert_error_code("USAGE");
        assert!(std::panic::catch_unwind(|| failed.assert_ok()).is_err());
        assert!(std::panic::catch_unwind(|| failed.assert_exit(1)).is_err());
        assert!(std::panic::catch_unwind(|| failed.assert_error_code("IO")).is_err());
    }
}
