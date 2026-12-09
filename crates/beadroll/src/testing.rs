use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use beadroll_store::{Actor, Configuration, Settings, Workspace};
use beadroll_test_support::{Machine, Sandbox, built_bead, git, json};

use crate::commands::Held;

pub(crate) fn settings(machine: &Machine, vars: &[(&str, &str)]) -> Arc<Settings> {
    let mut env: BTreeMap<OsString, OsString> = machine.env(None, "codex");
    for (name, value) in vars {
        env.insert((*name).into(), (*value).into());
    }
    let settings = Settings::from_process(
        env,
        Some(machine.checkout().to_path_buf()),
        std::env::var_os("HOME").unwrap_or_default(),
        std::env::temp_dir(),
        &|_| None,
    );
    Arc::new(settings.expect("the machine's settings"))
}

pub(crate) fn workspace(machine: &Machine, origin: &Path, vars: &[(&str, &str)]) -> Workspace {
    let store = machine.store();
    let id = store
        .file_name()
        .and_then(OsStr::to_str)
        .expect("a store id");
    let origin = Some(origin.as_os_str().to_owned());
    Workspace::new(
        settings(machine, vars),
        id,
        None,
        origin,
        Configuration::default(),
    )
    .expect("the store")
}

pub(crate) fn without_origin(machine: &Machine, config: Configuration) -> Workspace {
    let store = machine.store();
    let id = store
        .file_name()
        .and_then(OsStr::to_str)
        .expect("a store id");
    Workspace::new(settings(machine, &[]), id, None, None, config).expect("the store")
}

pub(crate) fn actor(machine: &Machine) -> Actor {
    let thread = format!("{}-thread-0001", machine.name());
    Actor::writable(json!({"agent": "codex", "thread": thread}))
}

pub(crate) fn tracker() -> (Sandbox, Machine) {
    let sandbox = Sandbox::new(built_bead());
    let machine = Machine::new(&sandbox, "a").with_bead(built_bead());
    machine.bead(["init", "--prefix", "ex"]);
    (sandbox, machine)
}

pub(crate) fn tracker_without_remote() -> (Sandbox, Machine) {
    let sandbox = Sandbox::new(built_bead());
    let machine = Machine::new(&sandbox, "a").with_bead(built_bead());
    git(["remote", "remove", "origin"], Some(machine.checkout()));
    machine.bead(["init", "--prefix", "ex"]);
    (sandbox, machine)
}

#[derive(Debug)]
pub(crate) struct Probe(Arc<AtomicUsize>);

impl Held for Probe {}

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) fn probe() -> (Probe, Arc<AtomicUsize>) {
    let freed = Arc::new(AtomicUsize::new(0));
    (Probe(Arc::clone(&freed)), freed)
}
