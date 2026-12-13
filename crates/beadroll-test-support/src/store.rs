mod window;

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use beadroll_core::json::{Format, write};
use beadroll_store::{Actor, Configuration, Settings, Workspace};

use crate::{Json, Machine, PublishedPair, json};
pub use window::{Arrival, MergeWindow};

pub fn receipt_signature(actor: &Actor, args: Json, request: Json) -> String {
    let receipt = json!({"actor": (actor.value.clone()), "args": args, "request": request});
    write(&receipt, Format::SORTED_ASCII).expect("a receipt")
}

pub fn command_signature(actor: &Actor, command: &str) -> String {
    receipt_signature(actor, json!({"command": command}), Json::Null)
}

pub fn settings(machine: &Machine, vars: &[(&str, &str)]) -> Arc<Settings> {
    let mut env = machine.env(None, "codex");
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

pub fn configured_workspace(
    machine: &Machine,
    settings: Arc<Settings>,
    origin: Option<&Path>,
    config: Configuration,
) -> Workspace {
    let store = machine.store();
    let id = store
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_else(|| panic!("{} names no workspace", store.display()));
    let origin = origin.map(|path| path.as_os_str().to_owned());
    Workspace::new(settings, id, None, origin, config).expect("the store")
}

pub fn workspace(machine: &Machine, origin: &Path, vars: &[(&str, &str)]) -> Workspace {
    configured_workspace(
        machine,
        settings(machine, vars),
        Some(origin),
        Configuration::default(),
    )
}

pub fn without_origin(machine: &Machine, config: Configuration) -> Workspace {
    configured_workspace(machine, settings(machine, &[]), None, config)
}

pub fn actor(machine: &Machine) -> Actor {
    Actor::writable(json!({"agent": "codex", "thread": (machine.default_thread())}))
}

impl PublishedPair {
    pub fn ws(&self, failpoints: &str) -> Workspace {
        workspace(
            &self.a,
            self.sandbox.origin(),
            &[("BEAD_FAILPOINTS", failpoints)],
        )
    }
}
