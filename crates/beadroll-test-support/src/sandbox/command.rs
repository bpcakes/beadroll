use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;

use super::NO_GLOBAL_GIT_CONFIG;
use crate::machine::{parse_json_output, run_command, scrubbed};
use crate::{Json, Run, Sandbox};

#[must_use = "an invocation does nothing until it runs"]
pub struct SandboxInvocation<'s> {
    sandbox: &'s Sandbox,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    more: BTreeMap<OsString, OsString>,
    removed: BTreeSet<OsString>,
    stdin: Option<Vec<u8>>,
}

impl<'s> SandboxInvocation<'s> {
    pub(super) fn new<I, S>(sandbox: &'s Sandbox, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self {
            sandbox,
            args: args.into_iter().map(|a| a.as_ref().to_owned()).collect(),
            cwd: None,
            more: BTreeMap::new(),
            removed: BTreeSet::new(),
            stdin: None,
        }
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        let key = key.into();
        self.removed.remove(&key);
        self.more.insert(key, value.into());
        self
    }

    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        let key = key.into();
        self.more.remove(&key);
        self.removed.insert(key);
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
        let mut env = scrubbed(inherited);
        env.extend(NO_GLOBAL_GIT_CONFIG.map(|(name, value)| (name.into(), value.into())));
        env.insert(
            "HOME".into(),
            self.sandbox.root().join("user-home").into_os_string(),
        );
        env.insert(
            "BEAD_HOME".into(),
            self.sandbox.root().join("home").into_os_string(),
        );
        for key in &self.removed {
            env.remove(key);
        }
        env.extend(self.more.clone());
        env
    }

    pub fn command(&self) -> Command {
        let env = self.build_env(std::env::vars_os());
        let mut command = Command::new(self.sandbox.bead());
        command
            .args(&self.args)
            .current_dir(self.cwd.as_deref().unwrap_or_else(|| self.sandbox.root()))
            .env_clear()
            .envs(env);
        command
    }

    pub fn run(self) -> Run {
        run_command(self.command(), self.stdin)
    }

    fn insert_json_flag(&mut self) {
        let insert_at = self
            .args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(self.args.len());
        self.args.insert(insert_at, "--json".into());
    }

    pub fn json(mut self) -> Option<Json> {
        let args = self.args.clone();
        self.insert_json_flag();
        let run = self.run();
        parse_json_output(&args, &run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let expected = Some(Json::from(expected));
            assert_eq!(sandbox.cmd(args.clone()).stdin("input\n").json(), expected);
            assert_eq!(machine.cmd(args).stdin("input\n").json(), expected);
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
