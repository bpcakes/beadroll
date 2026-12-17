use std::collections::BTreeMap;
use std::ffi::OsString;

use beadroll_store::Settings;

use super::paint::{self, Colors, When};
use crate::commands::{Failure, OutputMode, VERSION};

pub(super) fn colors_for(output: OutputMode, when: When) -> Colors {
    if output == OutputMode::Json {
        return Colors::default();
    }
    paint::colors(when, &|key| std::env::var_os(key))
}

pub(super) fn settings() -> Result<Settings, Failure> {
    let vars: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let user_home = match vars.get(std::ffi::OsStr::new("HOME")) {
        Some(home) => home.clone(),
        None => std::env::home_dir().map(OsString::from).unwrap_or_default(),
    };
    let cwd = std::env::current_dir().ok();
    let mut settings =
        Settings::from_process(vars, cwd, user_home, std::env::temp_dir(), &home_of)?;
    settings.build = build();
    settings.prepare_workers = prepare_workers();
    Ok(settings)
}

fn prepare_workers() -> usize {
    std::thread::available_parallelism().map_or(0, |cpus| cpus.get().saturating_sub(1))
}

fn build() -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    Some(format!(
        "{} {}:{} {} {}.{:09}",
        VERSION,
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

pub(super) fn home_of(name: &std::ffi::OsStr) -> Option<OsString> {
    let name = name.to_str()?;
    let user = nix::unistd::User::from_name(name).ok()??;
    Some(user.dir.into_os_string())
}

pub(super) fn run_ps(pid: u32) -> Option<(i32, String)> {
    let output = std::process::Command::new("ps")
        .args(["-o", "ppid=,args=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let status = output.status.code().unwrap_or(-1);
    Some((status, String::from_utf8_lossy(&output.stdout).into_owned()))
}
