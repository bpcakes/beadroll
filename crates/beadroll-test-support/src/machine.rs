use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::invocation::{Invocation, Session};
use crate::sandbox::NO_GLOBAL_GIT_CONFIG;
use crate::{Json, Run, Sandbox, parse_json};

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

    /// Runs one sync and accepts a successful command with no output.
    #[track_caller]
    pub fn sync(&self) {
        self.bead(["sync"]);
    }

    #[track_caller]
    pub fn synced(self) -> Self {
        self.sync();
        self
    }

    pub fn default_thread(&self) -> String {
        format!("{}-thread-0001", self.name)
    }

    pub fn env(&self, thread: Option<&str>, agent: &str) -> BTreeMap<OsString, OsString> {
        let mut env = isolated_env(std::env::vars_os());
        self.configure(&mut env, thread, agent);
        env
    }

    pub(crate) fn configure(
        &self,
        env: &mut BTreeMap<OsString, OsString>,
        thread: Option<&str>,
        agent: &str,
    ) {
        let thread = thread.map_or_else(|| self.default_thread(), str::to_owned);
        env.insert("BEAD_HOME".into(), self.home.clone().into_os_string());
        env.insert("BEAD_AGENT".into(), agent.into());
        env.insert("BEAD_THREAD".into(), thread.into());
        env.extend(self.extra.clone());
    }

    pub(crate) fn assert_pinned(&self) {
        assert_eq!(
            self.origin,
            ExecutableOrigin::Pinned,
            "failpoints require a machine pinned via this_build or Machine::with_bead(built_bead()), \
             not Machine::new whose binary BEAD_UNDER_TEST can override"
        );
        let built = crate::built_bead();
        assert!(
            same_path(self.executable(), &built),
            "failpoints require the built bead at {}, not {}",
            built.display(),
            self.executable().display()
        );
    }

    pub fn cmd<I, S>(&self, args: I) -> Invocation<'_>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let session = Session {
            machine: self,
            thread: None,
            agent: "codex".to_owned(),
        };
        Invocation::new(session, args)
    }

    #[track_caller]
    pub fn run<I, S>(&self, args: I) -> Run
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd(args).run()
    }

    /// Returns both streams and the exit status of a JSON invocation.
    #[track_caller]
    pub fn run_json<I, S>(&self, args: I) -> Run
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd(args).run_json()
    }

    /// Returns the JSON output, or None if the command succeeded silently.
    #[track_caller]
    pub fn bead<I, S>(&self, args: I) -> Option<Json>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd(args).json()
    }

    /// Returns the document printed by a successful command.
    #[track_caller]
    pub fn expect_json<I, S>(&self, args: I) -> Json
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd(args).expect_json()
    }

    /// Returns this machine's current tracker information.
    #[track_caller]
    pub fn info(&self) -> Json {
        self.expect_json(["info"])
    }

    pub fn git(&self, args: &[&str]) -> String {
        crate::git(
            crate::GIT_IDENTITY.iter().chain(args),
            Some(self.checkout()),
        )
        .trim()
        .to_owned()
    }

    pub fn set_origin(&self, url: impl AsRef<OsStr>) {
        crate::git(
            [
                "remote".as_ref(),
                "set-url".as_ref(),
                "origin".as_ref(),
                url.as_ref(),
            ],
            Some(self.checkout()),
        );
    }

    #[track_caller]
    pub fn export(&self) -> String {
        let run = self.run(["export"]);
        run.check_success(|| "bead export".to_owned());
        run.stdout
    }

    pub fn create(&self, title: &str) -> String {
        self.create_with(title, &[])
    }

    pub fn create_with(&self, title: &str, options: &[&str]) -> String {
        let args = ["create", title].into_iter().chain(options.iter().copied());
        crate::printed_id(self.bead(args))
    }

    #[track_caller]
    pub fn list(&self, options: &[&str]) -> Json {
        self.expect_json(std::iter::once("list").chain(options.iter().copied()))
    }

    #[track_caller]
    pub fn list_all(&self) -> Json {
        let listed = self.list(&["--all", "--limit", "0"]);
        let issues = listed["issues"].as_array().expect("the listed issues");
        assert_eq!(
            listed["total"].as_i64(),
            Some(i64::try_from(issues.len()).unwrap()),
            "{listed:?}"
        );
        listed
    }

    #[track_caller]
    pub fn show_listed(&self) -> Option<Json> {
        let ids = crate::json_ids(&self.list_all()["issues"]);
        self.bead(std::iter::once("show".to_owned()).chain(ids))
    }

    #[track_caller]
    pub fn show(&self, key: &str) -> Json {
        let shown = self.expect_json(["show", key]);
        shown[0].clone()
    }

    #[track_caller]
    pub fn id(&self) -> String {
        let info = self.info();
        info["machine"].as_str().expect("a machine id").to_owned()
    }

    pub fn replica_id(&self) -> String {
        let bytes = std::fs::read_to_string(self.home.join("replica.json")).expect("replica.json");
        let parsed = parse_json(&bytes).expect("replica.json is JSON");
        parsed["id"].as_str().expect("a replica id").to_owned()
    }

    #[track_caller]
    pub fn ready(&self) -> BTreeSet<String> {
        let ready = self.expect_json(["ready"]);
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
            .find(|path| path.is_dir() && path.file_name() != Some(OsStr::new(".boards")))
            .expect("a store in the machine's home")
    }
}

pub(crate) fn isolated_env(
    inherited: impl Iterator<Item = (OsString, OsString)>,
) -> BTreeMap<OsString, OsString> {
    let mut env = scrubbed(inherited);
    env.extend(NO_GLOBAL_GIT_CONFIG.map(|(name, value)| (name.into(), value.into())));
    env
}

pub fn isolated_git_env() -> BTreeMap<OsString, OsString> {
    isolated_env(std::env::vars_os())
}

pub fn scrubbed_env() -> BTreeMap<OsString, OsString> {
    scrubbed(std::env::vars_os())
}

fn scrubbed(vars: impl Iterator<Item = (OsString, OsString)>) -> BTreeMap<OsString, OsString> {
    vars.filter(|(key, _)| {
        let key = key.as_encoded_bytes();
        !SCRUBBED
            .iter()
            .any(|prefix| key.starts_with(prefix.as_bytes()))
    })
    .collect()
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (std::fs::canonicalize(left), std::fs::canonicalize(right)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Runs one sync per entry, in order, including repeated machines.
#[track_caller]
pub fn sync_in_order(machines: &[&Machine]) {
    for machine in machines {
        machine.sync();
    }
}

/// Run both passes in the same order, allowing each test to inspect every sync.
pub fn sync_two_rounds<T>(machines: &[T], mut sync: impl FnMut(&T)) {
    for machine in machines.iter().chain(machines) {
        sync(machine);
    }
}

#[track_caller]
pub fn converge(machines: &[&Machine]) {
    sync_in_order(machines);
    sync_in_order(machines);
    let exports: BTreeSet<String> = machines.iter().map(|machine| machine.export()).collect();
    assert!(exports.len() <= 1, "the machines did not converge");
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
    fn ordered_sync_keeps_repeated_machines_and_stops_on_failure() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let probe = sandbox.root().join("sync-probe");
        crate::executable(
            &probe,
            r#"#!/bin/sh
printf '%s %s\n' "$BEAD_THREAD" "$*" >> "$0.log"
case "$BEAD_THREAD" in
    a-thread-0001) echo null ;;
    stop-thread-0001) exit 1 ;;
esac
"#,
        );
        let a = Machine::new(&sandbox, "a").with_bead(&probe);
        let b = Machine::new(&sandbox, "b").with_bead(&probe);
        let stop = Machine::new(&sandbox, "stop").with_bead(&probe);
        sync_in_order(&[&a, &b, &a]);
        let failed = std::panic::catch_unwind(|| sync_in_order(&[&stop, &b]));
        assert!(failed.is_err());
        let log = std::fs::read_to_string(probe.with_extension("log")).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [
                "a-thread-0001 sync --json",
                "b-thread-0001 sync --json",
                "a-thread-0001 sync --json",
                "stop-thread-0001 sync --json",
            ]
        );
    }

    #[test]
    fn both_sync_rounds_keep_the_supplied_machine_order() {
        let mut order = Vec::new();
        sync_two_rounds(&["b", "a", "c"], |&name| order.push(name));
        assert_eq!(order, ["b", "a", "c", "b", "a", "c"]);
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
    fn machine_store_ignores_boards_directory() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let machine = Machine::new(&sandbox, "m");
        std::fs::create_dir_all(
            machine
                .home
                .join(".boards")
                .join("0123456789abcdef-fedcba9876543210"),
        )
        .unwrap();
        let tracker = machine.home.join("tracker-workspace");
        std::fs::create_dir_all(&tracker).unwrap();
        assert_eq!(machine.store(), tracker);
    }
}
