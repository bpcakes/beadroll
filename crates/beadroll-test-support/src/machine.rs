use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use crate::sandbox::NO_GLOBAL_GIT_CONFIG;
use crate::{Json, Sandbox, parse_json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutableOrigin {
    Sandbox,
    Pinned,
}

const SCRUBBED: [&str; 9] = [
    "CLAUDE",
    "CODEX",
    "CURSOR",
    "ANTIGRAVITY",
    "BEAD_",
    "GIT_",
    "NO_COLOR",
    "CLICOLOR",
    "COLUMNS",
];

pub const UNPROFILED: (&str, &str) = ("LLVM_PROFILE_FILE", "/dev/null");

pub struct Machine {
    name: String,
    home: PathBuf,
    checkout: PathBuf,
    bead: PathBuf,
    origin: ExecutableOrigin,
    pub extra: BTreeMap<OsString, OsString>,
}

impl Machine {
    pub fn new(sandbox: &Sandbox, name: &str) -> Machine {
        Machine {
            name: name.to_owned(),
            home: sandbox.root().join(format!("home-{name}")),
            checkout: sandbox.clone(&format!("{name}-main"), None),
            bead: sandbox.bead().to_path_buf(),
            origin: ExecutableOrigin::Sandbox,
            extra: BTreeMap::new(),
        }
    }

    pub fn with_bead(mut self, bead: impl Into<PathBuf>) -> Machine {
        let bead = bead.into();
        assert!(
            bead.is_absolute(),
            "a machine's bead must be an absolute path, not {}",
            bead.display()
        );
        self.bead = bead;
        self.origin = ExecutableOrigin::Pinned;
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    pub fn executable(&self) -> &Path {
        &self.bead
    }

    pub fn initialized(self, prefix: &str) -> Self {
        self.bead(["init", "--prefix", prefix]);
        self
    }

    pub fn synced(self) -> Self {
        self.bead(["sync"]);
        self
    }

    pub fn default_thread(&self) -> String {
        format!("{}-thread-0001", self.name)
    }

    pub fn env(&self, thread: Option<&str>, agent: &str) -> BTreeMap<OsString, OsString> {
        let mut env = scrubbed(std::env::vars_os());
        env.extend(NO_GLOBAL_GIT_CONFIG.map(|(name, value)| (name.into(), value.into())));
        let thread = thread.map_or_else(|| self.default_thread(), str::to_owned);
        env.insert("BEAD_HOME".into(), self.home.clone().into_os_string());
        env.insert("BEAD_AGENT".into(), agent.into());
        env.insert("BEAD_THREAD".into(), thread.into());
        env.extend(self.extra.clone());
        env
    }

    pub fn cmd<I, S>(&self, args: I) -> Invocation<'_>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Invocation {
            machine: self,
            args: args.into_iter().map(|a| a.as_ref().to_owned()).collect(),
            cwd: None,
            thread: None,
            agent: "codex".to_owned(),
            more: BTreeMap::new(),
            stdin: None,
        }
    }

    pub fn run<I, S>(&self, args: I) -> Run
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd(args).run()
    }

    pub fn bead<I, S>(&self, args: I) -> Option<Json>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd(args).json()
    }

    pub fn git(&self, args: &[&str]) -> String {
        crate::git(
            crate::GIT_IDENTITY.iter().chain(args),
            Some(self.checkout()),
        )
        .trim()
        .to_owned()
    }

    pub fn export(&self) -> String {
        let run = self.run(["export"]);
        assert!(run.status.success(), "bead export failed: {}", run.stderr);
        run.stdout
    }

    pub fn create(&self, title: &str) -> String {
        self.create_with(title, &[])
    }

    pub fn create_with(&self, title: &str, options: &[&str]) -> String {
        let args = ["create", title].into_iter().chain(options.iter().copied());
        crate::printed_id(self.bead(args))
    }

    pub fn show(&self, key: &str) -> Json {
        let shown = self.bead(["show", key]).expect("bead show prints a list");
        shown[0].clone()
    }

    pub fn id(&self) -> String {
        let info = self.bead(["info"]).expect("bead info prints a document");
        info["machine"].as_str().expect("a machine id").to_owned()
    }

    pub fn replica_id(&self) -> String {
        let bytes = std::fs::read_to_string(self.home.join("replica.json")).expect("replica.json");
        let parsed = parse_json(&bytes).expect("replica.json is JSON");
        parsed["id"].as_str().expect("a replica id").to_owned()
    }

    pub fn ready(&self) -> BTreeSet<String> {
        let ready = self.bead(["ready"]).expect("bead ready prints a list");
        let issues = ready.as_array().expect("bead ready prints a list");
        issues
            .iter()
            .map(|issue| issue["id"].as_str().expect("an id").to_owned())
            .collect()
    }

    pub fn store(&self) -> PathBuf {
        let entries = std::fs::read_dir(&self.home).expect("the machine's home");
        entries
            .map(|entry| entry.expect("an entry of the home").path())
            .find(|path| path.is_dir())
            .expect("a store in the machine's home")
    }
}

pub(crate) fn scrubbed(
    vars: impl Iterator<Item = (OsString, OsString)>,
) -> BTreeMap<OsString, OsString> {
    vars.filter(|(key, _)| {
        let key = key.as_encoded_bytes();
        !SCRUBBED
            .iter()
            .any(|prefix| key.starts_with(prefix.as_bytes()))
    })
    .collect()
}

#[must_use = "an invocation does nothing until it runs"]
pub struct Invocation<'m> {
    machine: &'m Machine,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    thread: Option<String>,
    agent: String,
    more: BTreeMap<OsString, OsString>,
    stdin: Option<Vec<u8>>,
}

impl Invocation<'_> {
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn thread(mut self, thread: impl Into<String>) -> Self {
        self.thread = Some(thread.into());
        self
    }

    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = agent.into();
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.more.insert(key.into(), value.into());
        self
    }

    pub fn failpoints(self, spec: &str) -> Self {
        assert_eq!(
            self.machine.origin,
            ExecutableOrigin::Pinned,
            "failpoints require a machine pinned via rust_only or Machine::with_bead(built_bead()), \
             not Machine::new whose binary BEAD_UNDER_TEST can override"
        );
        let built = crate::built_bead();
        assert!(
            same_path(self.machine.executable(), &built),
            "failpoints require the built bead at {}, not {}",
            built.display(),
            self.machine.executable().display()
        );
        self.env("BEAD_FAILPOINTS", spec)
    }

    pub fn stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(input.into());
        self
    }

    pub fn command(&self) -> Command {
        let mut env = self.machine.env(self.thread.as_deref(), &self.agent);
        env.extend(self.more.clone());
        let mut command = Command::new(&self.machine.bead);
        command
            .args(&self.args)
            .current_dir(self.cwd.as_deref().unwrap_or(&self.machine.checkout))
            .env_clear()
            .envs(env);
        command
    }

    pub fn run(self) -> Run {
        run_command(self.command(), self.stdin)
    }

    pub fn json(mut self) -> Option<Json> {
        let args = self.args.clone();
        let insert_at = self
            .args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(self.args.len());
        self.args.insert(insert_at, "--json".into());
        let run = self.run();
        parse_json_output(&args, &run)
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (std::fs::canonicalize(left), std::fs::canonicalize(right)),
            (Ok(a), Ok(b)) if a == b
        )
}

pub(crate) fn run_command(mut command: Command, stdin: Option<Vec<u8>>) -> Run {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("cannot start {:?}: {error}", command.get_program()));
    let feeder = child.stdin.take().zip(stdin).map(|(mut pipe, input)| {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        })
    });
    let output = child.wait_with_output().expect("bead's output");
    if let Some(feeder) = feeder {
        feeder.join().expect("the stdin writer");
    }
    Run {
        status: output.status,
        stdout: text(output.stdout, "standard output"),
        stderr: text(output.stderr, "standard error"),
    }
}

pub(crate) fn parse_json_output(args: &[OsString], run: &Run) -> Option<Json> {
    let shown = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(run.status.success(), "bead {shown} failed: {}", run.stderr);
    if run.stdout.trim().is_empty() {
        return None;
    }
    let document = crate::parse_json(&run.stdout)
        .unwrap_or_else(|error| panic!("bead {shown} printed no JSON ({error}): {}", run.stdout));
    Some(document)
}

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
    pub fn assert_ok(&self) -> &Self {
        assert!(
            self.status.success(),
            "bead exited with {}: stderr={:?} stdout={:?}",
            self.status,
            self.stderr,
            self.stdout
        );
        self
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

pub fn converge(machines: &[&Machine]) {
    for machine in machines.iter().chain(machines) {
        machine.bead(["sync"]);
    }
    let exports: BTreeSet<String> = machines.iter().map(|machine| machine.export()).collect();
    assert!(exports.len() <= 1, "the machines did not converge");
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

    fn vars(names: &[&str]) -> impl Iterator<Item = (OsString, OsString)> {
        names
            .iter()
            .map(|name| (OsString::from(*name), OsString::from("x")))
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn the_scrub_drops_harness_store_and_repository_variables() {
        let kept = scrubbed(vars(&[
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDECODE",
            "CODEX_THREAD_ID",
            "CURSOR_CONVERSATION_ID",
            "CURSOR_AGENT",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_SOURCE_METADATA",
            "BEAD_UNDER_TEST",
            "BEAD_HOME",
            "GIT_DIR",
            "GIT_CONFIG_GLOBAL",
            "NO_COLOR",
            "CLICOLOR_FORCE",
            "COLUMNS",
            "PATH",
            "HOME",
            "TMPDIR",
            "LC_ALL",
        ]));
        let names: Vec<_> = kept.keys().map(|k| k.to_str().unwrap()).collect();
        assert_eq!(names, ["HOME", "LC_ALL", "PATH", "TMPDIR"]);
    }

    #[test]
    fn a_machine_reads_no_git_configuration_but_the_one_its_test_gives() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let mut machine = Machine::new(&sandbox, "m");
        let configured = |env: BTreeMap<OsString, OsString>| {
            let get = |name: &str| {
                env.get(OsStr::new(name))
                    .and_then(|v| v.to_str())
                    .map(str::to_owned)
            };
            (get("GIT_CONFIG_GLOBAL"), get("GIT_CONFIG_NOSYSTEM"))
        };
        let none = (Some("/dev/null".to_owned()), Some("1".to_owned()));
        assert_eq!(configured(machine.env(None, "codex")), none);
        machine
            .extra
            .insert("GIT_CONFIG_GLOBAL".into(), "/scratch/extra".into());
        let extra = (Some("/scratch/extra".to_owned()), Some("1".to_owned()));
        assert_eq!(configured(machine.env(None, "codex")), extra);
        let command = machine
            .cmd(["x"])
            .env("GIT_CONFIG_GLOBAL", "/scratch/run")
            .command();
        let run: BTreeMap<OsString, OsString> = command
            .get_envs()
            .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
            .collect();
        let once = (Some("/scratch/run".to_owned()), Some("1".to_owned()));
        assert_eq!(configured(run), once);
    }

    #[test]
    #[should_panic(expected = "failpoints require a machine pinned")]
    fn failpoints_refuses_an_unpinned_machine() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "m");
        let _ = machine.cmd(["x"]).failpoints("backoff@always=skip");
    }

    #[test]
    #[should_panic(expected = "failpoints require the built bead")]
    fn failpoints_refuses_a_machine_pinned_to_another_binary() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "m").with_bead("/bin/sh");
        let _ = machine.cmd(["x"]).failpoints("backoff@always=skip");
    }

    #[test]
    fn failpoints_sets_bead_failpoints_when_pinned_to_the_built_bead() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "m").with_bead(crate::built_bead());
        let command = machine
            .cmd(["x"])
            .failpoints("backoff@always=skip")
            .command();
        let value = command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("BEAD_FAILPOINTS"))
            .and_then(|(_, val)| val)
            .and_then(OsStr::to_str);
        assert_eq!(value, Some("backoff@always=skip"));
    }

    #[test]
    fn assert_ok_returns_self_when_zero_and_panics_when_nonzero() {
        let ok = Run {
            status: ExitStatus::from_raw(0),
            stdout: "hello".to_owned(),
            stderr: String::new(),
        };
        assert_eq!(ok.assert_ok().stdout, "hello");
        let failed = Run {
            status: ExitStatus::from_raw(2 << 8),
            stdout: String::new(),
            stderr: "boom".to_owned(),
        };
        let panic = std::panic::catch_unwind(|| {
            failed.assert_ok();
        });
        assert!(panic.is_err());
    }
}
