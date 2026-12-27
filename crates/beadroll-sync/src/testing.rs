pub(crate) mod tape;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;

use beadroll_store::{Actor, Configuration, Endpoint, Settings, Workspace};
use beadroll_test_support::store::command_signature;
use beadroll_test_support::{Machine, Sandbox, built_bead, json};

pub(crate) fn command_request(thread: &str, command: &str) -> (Actor, String) {
    let actor = Actor::writable(json!({"agent": "codex", "thread": thread}));
    let signature = command_signature(&actor, command);
    (actor, signature)
}

pub(crate) fn settings_in(sandbox: &Sandbox, extra: &[(&str, &str)]) -> Arc<Settings> {
    let home = sandbox.root().join("home");
    let mut vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
    for (name, value) in extra {
        vars.insert(OsString::from(name), OsString::from(value));
    }
    let root = sandbox.root();
    Arc::new(
        Settings::from_process(
            vars,
            None,
            root.as_os_str().to_owned(),
            root.to_path_buf(),
            &|_| None,
        )
        .expect("the scratch settings"),
    )
}

pub(crate) fn store(sandbox: &Sandbox, name: &str) -> Workspace {
    workspace(&settings_in(sandbox, &[]), name, None)
}

pub(crate) fn workspace(settings: &Arc<Settings>, name: &str, origin: Option<&str>) -> Workspace {
    Workspace::new(
        Arc::clone(settings),
        name,
        None,
        origin.map(OsString::from),
        Configuration::default(),
    )
    .expect("the scratch workspace")
}

pub(crate) fn this_build(sandbox: &Sandbox, name: &str) -> Machine {
    Machine::new(sandbox, name).with_bead(built_bead())
}

pub(crate) fn machine_workspace(sandbox: &Sandbox, machine: &Machine, faults: &str) -> Workspace {
    beadroll_test_support::store::workspace(
        machine,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", faults)],
    )
}

#[track_caller]
pub(crate) fn origin_link<'a>(sandbox: &Sandbox, ws: &'a Workspace) -> crate::Link<'a> {
    crate::Link::new(ws, &Endpoint::at(sandbox.origin()).expect("an origin")).expect("a link")
}
