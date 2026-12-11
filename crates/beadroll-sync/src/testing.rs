use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;

use beadroll_store::{Configuration, Settings, Workspace};
use beadroll_test_support::{Machine, Sandbox};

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
    Workspace::new(
        settings_in(sandbox, &[]),
        name,
        None,
        None,
        Configuration::default(),
    )
    .expect("the scratch workspace")
}

pub(crate) fn machine_workspace(sandbox: &Sandbox, machine: &Machine, faults: &str) -> Workspace {
    let mut env = machine.env(None, "codex");
    env.insert("BEAD_FAILPOINTS".into(), faults.into());
    let settings = Settings::from_process(
        env,
        Some(machine.checkout().to_path_buf()),
        std::env::var_os("HOME").unwrap_or_default(),
        std::env::temp_dir(),
        &|_| None,
    )
    .expect("the machine's settings");
    let store = machine.store();
    let id = store
        .file_name()
        .and_then(|s| s.to_str())
        .expect("store id");
    Workspace::new(
        Arc::new(settings),
        id,
        None,
        Some(sandbox.origin().as_os_str().to_owned()),
        Configuration::default(),
    )
    .expect("the machine's workspace")
}
