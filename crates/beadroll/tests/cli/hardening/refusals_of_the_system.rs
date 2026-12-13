use std::process::Command;
use std::time::Duration;

use beadroll_test_support::{Machine, Run, Sandbox, UNPROFILED, run_within, skipped_as_root};
use rustix::fs::{Access, access};

mod descriptor_exhaustion;
mod file_size_limit;
mod identity_and_config_shapes;
mod store_damage;
mod user_supplied_paths;

fn permission_case() -> Option<(Sandbox, Machine, String)> {
    if skipped_as_root("chmod 0 does not deny access, so EACCES cannot be produced") {
        return None;
    }
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a").initialized("ex");
    let key = machine.create("x");
    Some((sandbox, machine, key))
}

pub(super) fn limited(machine: &Machine, limit: &str, argv: &[&str]) -> Run {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &format!("ulimit {limit} && exec \"$@\""), "sh"])
        .arg(machine.executable())
        .args(argv)
        .arg("--json")
        .current_dir(machine.checkout())
        .env_clear()
        .envs(machine.env(None, "codex"))
        .envs([UNPROFILED]);
    run_within(command, Duration::from_secs(120))
}

fn with_sh() -> bool {
    let found = access("/bin/sh", Access::EXEC_OK).is_ok();
    if !found {
        eprintln!("skipped: no /bin/sh to apply a ulimit with");
    }
    found
}
