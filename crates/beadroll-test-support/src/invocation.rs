use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::machine::isolated_env;
use crate::{InputMode, Json, Machine, Run, Sandbox, output_with_input};

pub type Invocation<'m> = BeadCommand<Session<'m>>;
pub type SandboxInvocation<'s> = BeadCommand<&'s Sandbox>;

pub struct Session<'m> {
    pub(crate) machine: &'m Machine,
    pub(crate) thread: Option<String>,
    pub(crate) agent: String,
}

pub trait Context {
    fn name(&self) -> &str;
    fn executable(&self) -> &Path;
    fn directory(&self) -> &Path;
    fn configure(&self, env: &mut BTreeMap<OsString, OsString>);
}

impl Context for Session<'_> {
    fn name(&self) -> &str {
        self.machine.name()
    }

    fn executable(&self) -> &Path {
        self.machine.executable()
    }

    fn directory(&self) -> &Path {
        self.machine.checkout()
    }

    fn configure(&self, env: &mut BTreeMap<OsString, OsString>) {
        self.machine
            .configure(env, self.thread.as_deref(), &self.agent);
    }
}

impl Context for &Sandbox {
    fn name(&self) -> &str {
        "sandbox"
    }

    fn executable(&self) -> &Path {
        self.bead()
    }

    fn directory(&self) -> &Path {
        self.root()
    }

    fn configure(&self, env: &mut BTreeMap<OsString, OsString>) {
        env.insert(
            "HOME".into(),
            self.root().join("user-home").into_os_string(),
        );
        env.insert(
            "BEAD_HOME".into(),
            self.root().join("home").into_os_string(),
        );
    }
}

#[must_use = "an invocation does nothing until it runs"]
pub struct BeadCommand<C> {
    source: C,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    overrides: BTreeMap<OsString, Option<OsString>>,
    stdin: Option<Vec<u8>>,
}

impl Invocation<'_> {
    pub fn thread(mut self, thread: impl Into<String>) -> Self {
        self.source.thread = Some(thread.into());
        self
    }

    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.source.agent = agent.into();
        self
    }

    pub fn failpoints(self, spec: &str) -> Self {
        self.source.machine.assert_pinned();
        self.env("BEAD_FAILPOINTS", spec)
    }

    pub(crate) fn append_failpoint(mut self, spec: &str) -> Self {
        let key = OsString::from("BEAD_FAILPOINTS");
        let existing = match self.overrides.get(&key) {
            Some(Some(value)) => Some(value.clone()),
            Some(None) => None,
            None => self.source.machine.extra.get(&key).cloned(),
        };
        let combined = match existing {
            Some(mut current) if !current.is_empty() => {
                current.push(";");
                current.push(spec);
                current
            }
            _ => OsString::from(spec),
        };
        self.overrides.insert(key, Some(combined));
        self
    }
}

impl SandboxInvocation<'_> {
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.overrides.insert(key.into(), None);
        self
    }
}

/// Returns owned arguments without converting them to UTF-8.
pub fn os_args(words: impl IntoIterator<Item: AsRef<OsStr>>) -> Vec<OsString> {
    words.into_iter().map(|w| w.as_ref().to_owned()).collect()
}

impl<C: Context> BeadCommand<C> {
    pub(crate) fn new(source: C, args: impl IntoIterator<Item: AsRef<OsStr>>) -> Self {
        Self {
            source,
            args: os_args(args),
            cwd: None,
            overrides: BTreeMap::new(),
            stdin: None,
        }
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.overrides.insert(key.into(), Some(value.into()));
        self
    }

    pub fn stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(input.into());
        self
    }

    fn build_env(
        &self,
        inherited: impl Iterator<Item = (OsString, OsString)>,
    ) -> BTreeMap<OsString, OsString> {
        let mut env = isolated_env(inherited);
        self.source.configure(&mut env);
        for (key, value) in &self.overrides {
            if let Some(value) = value {
                env.insert(key.clone(), value.clone());
            } else {
                env.remove(key);
            }
        }
        env
    }

    pub fn command(&self) -> Command {
        let env = self.build_env(std::env::vars_os());
        let mut command = Command::new(self.source.executable());
        command
            .args(&self.args)
            .current_dir(
                self.cwd
                    .as_deref()
                    .unwrap_or_else(|| self.source.directory()),
            )
            .env_clear()
            .envs(env);
        command
    }

    #[track_caller]
    pub fn run(self) -> Run {
        self.execute()
    }

    #[track_caller]
    fn execute(&self) -> Run {
        let mut command = self.command();
        let output = output_with_input(&mut command, self.stdin.as_deref(), InputMode::BestEffort)
            .unwrap_or_else(|error| panic!("cannot run {:?}: {error}", command.get_program()));
        Run::utf8(output)
    }

    fn insert_json_flag(&mut self) {
        let insert_at = self
            .args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(self.args.len());
        self.args.insert(insert_at, "--json".into());
    }

    fn label(&self) -> String {
        let args = self
            .args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        format!("[{}] bead {}", self.source.name(), args.join(" "))
    }

    #[track_caller]
    fn execute_json(&mut self) -> Run {
        self.insert_json_flag();
        self.execute()
    }

    /// Returns the raw result with the JSON flag set, including failures.
    #[track_caller]
    pub fn run_json(mut self) -> Run {
        self.execute_json()
    }

    #[track_caller]
    fn successful_json(&mut self) -> Run {
        let run = self.execute_json();
        run.check_success(|| self.label());
        run
    }

    /// Returns the printed JSON, allowing a successful command to print nothing.
    #[track_caller]
    pub fn json(mut self) -> Option<Json> {
        let run = self.successful_json();
        if run.stdout.trim().is_empty() {
            return None;
        }
        Some(run.json_document(|| self.label()))
    }

    /// Returns the document printed by a successful command.
    #[track_caller]
    pub fn expect_json(mut self) -> Json {
        self.successful_json().json_document(|| self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "[quiet] bead -c true --json printed no JSON")]
    fn required_output_rejects_a_successful_silent_command() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "quiet");
        machine.expect_json(["-c", "true"]);
    }

    #[test]
    #[should_panic(expected = "exited with")]
    fn silent_failure_is_an_error_even_for_optional_output() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        sandbox.cmd(["-c", "exit 3"]).json();
    }

    #[test]
    #[should_panic(expected = "exited with")]
    fn required_output_checks_success_even_with_a_valid_document() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        sandbox.cmd(["-c", "echo 42; exit 1"]).expect_json();
    }

    #[test]
    #[should_panic(expected = "printed no JSON")]
    fn optional_output_rejects_a_malformed_document() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        sandbox.cmd(["-c", "echo broken"]).json();
    }

    #[test]
    fn a_json_null_is_a_document_and_whitespace_is_silence() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "speaker");
        let null = ["-c", "echo null"];
        assert_eq!(machine.bead(null), Some(Json::Null));
        assert_eq!(machine.expect_json(null), Json::Null);
        assert_eq!(machine.bead(["-c", "echo '  '"]), None);
    }

    #[test]
    #[should_panic(expected = "bead exited with")]
    fn a_valid_document_does_not_make_a_failed_command_succeed() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        sandbox.cmd(["-c", "echo 42; exit 1"]).run().assert_json();
    }

    #[test]
    #[should_panic(expected = "printed no JSON")]
    fn empty_output_is_allowed_only_when_the_document_is_optional() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let quiet = ["-c", "true"];
        assert_eq!(sandbox.cmd(quiet).json(), None);
        sandbox.cmd(quiet).run().assert_json();
    }

    #[test]
    fn both_commands_put_json_before_the_first_separator_and_forward_stdin() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = crate::Machine::new(&sandbox, "writer");
        let probe = [
            "-c",
            r#"read -r line && printf '"%s|%s"' "$line" "$*""#,
            "probe",
        ];
        for (tail, expected) in [
            (&["list"][..], "input|list --json"),
            (&["show", "--", "--", "x"][..], "input|show --json -- -- x"),
        ] {
            let args = probe.into_iter().chain(tail.iter().copied());
            let expected = Json::from(expected);
            assert_eq!(
                sandbox.cmd(args.clone()).stdin("input\n").expect_json(),
                expected
            );
            assert_eq!(
                machine.cmd(args.clone()).stdin("input\n").expect_json(),
                expected
            );
            let expected = Some(expected);
            assert_eq!(sandbox.cmd(args.clone()).stdin("input\n").json(), expected);
            assert_eq!(machine.cmd(args).stdin("input\n").json(), expected);
        }
    }

    #[test]
    fn raw_json_runs_keep_both_streams_and_the_exit_status() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "raw");
        let args = [
            "-c",
            r#"printf '%s' "$*"; printf 'refused' >&2; exit 2"#,
            "probe",
            "show",
            "--",
            "--json",
        ];
        for result in [machine.run_json(args), sandbox.cmd(args).run_json()] {
            result.assert_exit(2);
            assert_eq!(result.stdout, "show --json -- --json");
            assert_eq!(result.stderr, "refused");
        }
    }

    #[test]
    fn command_overrides_follow_machine_defaults_and_the_last_sandbox_setting_wins() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let mut machine = crate::Machine::new(&sandbox, "writer");
        machine.extra.insert("BEAD_AGENT".into(), "extra".into());
        let probe = ["-c", r#"printf '%s|%s' "$BEAD_AGENT" "$BEAD_THREAD""#];
        let run = machine.cmd(probe).agent("agent").thread("thread").run();
        assert_eq!(run.assert_ok().stdout, "extra|thread");
        let run = machine.cmd(probe).env("BEAD_AGENT", "override").run();
        assert_eq!(run.assert_ok().stdout, "override|writer-thread-0001");
        let run = sandbox
            .cmd(probe)
            .env("BEAD_AGENT", "first")
            .env_remove("BEAD_AGENT")
            .env("BEAD_THREAD", "temporary")
            .env_remove("BEAD_THREAD")
            .env("BEAD_THREAD", "last")
            .run();
        assert_eq!(run.assert_ok().stdout, "|last");
    }

    #[test]
    fn sandbox_cmd_scrubs_environment_isolates_home_and_runs_in_sandbox_root() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let inherited = [
            ("BEAD_HOME", "/real/home"),
            ("BEAD_ACTOR", "leaked"),
            ("BEAD_AGENT", "leaked"),
            ("BEAD_THREAD", "leaked"),
            ("BEAD_UNDER_TEST", "/other/bead"),
            ("CLAUDE_CODE_SESSION_ID", "c1"),
            ("CODEX_THREAD_ID", "x1"),
            ("CURSOR_CONVERSATION_ID", "r1"),
            ("ANTIGRAVITY_CONVERSATION_ID", "a1"),
            ("GIT_DIR", "/real/.git"),
            ("GIT_CONFIG_GLOBAL", "/real/.gitconfig"),
            ("PATH", "/usr/bin"),
            ("HOME", "/tmp/home"),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let env = sandbox.cmd(["-c", "true"]).build_env(inherited);
        assert_eq!(
            env.get(OsStr::new("HOME")).map(OsString::as_os_str),
            Some(sandbox.root().join("user-home").as_os_str())
        );
        assert_eq!(
            env.get(OsStr::new("BEAD_HOME")).map(OsString::as_os_str),
            Some(sandbox.root().join("home").as_os_str())
        );
        assert_eq!(
            env.get(OsStr::new("GIT_CONFIG_GLOBAL"))
                .and_then(|v| v.to_str()),
            Some("/dev/null")
        );
        assert_eq!(
            env.get(OsStr::new("GIT_CONFIG_NOSYSTEM"))
                .and_then(|v| v.to_str()),
            Some("1")
        );
        assert_eq!(
            env.get(OsStr::new("PATH")).and_then(|v| v.to_str()),
            Some("/usr/bin")
        );
        for absent in [
            "BEAD_AGENT",
            "BEAD_THREAD",
            "BEAD_ACTOR",
            "BEAD_UNDER_TEST",
            "CLAUDE_CODE_SESSION_ID",
            "CODEX_THREAD_ID",
            "CURSOR_CONVERSATION_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "GIT_DIR",
        ] {
            assert!(
                !env.contains_key(OsStr::new(absent)),
                "unexpected {absent} in sandbox command env"
            );
        }

        let command = sandbox.cmd(["-c", "true"]).command();
        assert_eq!(command.get_program(), OsStr::new("/bin/sh"));
        assert_eq!(command.get_current_dir(), Some(sandbox.root()));

        let custom_dir = sandbox.root().join("sub");
        std::fs::create_dir(&custom_dir).unwrap();
        let custom_home = custom_dir.join("state");
        let run = sandbox
            .cmd(["-c", "printf '%s|%s' \"$PWD\" \"$BEAD_HOME\""])
            .cwd(&custom_dir)
            .env("BEAD_HOME", &custom_home)
            .run();
        run.assert_ok();
        assert_eq!(
            run.stdout,
            format!("{}|{}", custom_dir.display(), custom_home.display())
        );

        let cleared = sandbox
            .cmd(["-c", "printf '%s|%s' \"${BEAD_HOME-unset}\" \"$HOME\""])
            .env_remove("BEAD_HOME")
            .run();
        cleared.assert_ok();
        assert_eq!(
            cleared.stdout,
            format!("unset|{}", sandbox.root().join("user-home").display())
        );

        let mut with_dash = sandbox.cmd(["schema", "--", "list"]);
        with_dash.insert_json_flag();
        assert_eq!(
            with_dash.args,
            ["schema", "--json", "--", "list"].map(OsString::from)
        );
    }
}
