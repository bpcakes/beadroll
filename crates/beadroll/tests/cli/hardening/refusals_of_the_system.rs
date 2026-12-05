use std::process::Command;
use std::time::Duration;

use beadroll_test_support::{
    Json, Machine, ProcessGroup, Run, Spawned, UNPROFILED, json_member, parse_json,
};
use rustix::fs::{Access, access};

mod descriptor_exhaustion;
mod file_size_limit;
mod identity_and_config_shapes;
mod store_damage;
mod user_supplied_paths;

fn limited(machine: &Machine, limit: &str, argv: &[&str]) -> Run {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &format!("ulimit {limit}; exec \"$@\""), "sh"])
        .arg(machine.executable())
        .args(argv)
        .arg("--json")
        .current_dir(machine.checkout())
        .env_clear()
        .envs(machine.env(None, "codex"))
        .envs([UNPROFILED]);
    run_within(command, Duration::from_secs(120))
}

fn run_within(command: Command, timeout: Duration) -> Run {
    Spawned::start(command, ProcessGroup::Inherited).communicate(timeout)
}

fn with_sh() -> bool {
    let found = access("/bin/sh", Access::EXEC_OK).is_ok();
    if !found {
        eprintln!("skipped: no /bin/sh to apply a ulimit with");
    }
    found
}

fn replica_id(machine: &Machine) -> Json {
    let text = std::fs::read_to_string(machine.home().join("replica.json")).unwrap();
    let identity = parse_json(&text).unwrap();
    json_member(&identity, "id").clone()
}
