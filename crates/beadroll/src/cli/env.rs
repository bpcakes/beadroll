use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_store::Settings;

use super::paint::{self, Colors, When};
use crate::commands::{Failure, OutputMode, VERSION};

pub(super) struct Request {
    pub(super) output: OutputMode,
    pub(super) name: Option<OsString>,
    pub(super) color: Option<Option<OsString>>,
    pub(super) args: Vec<OsString>,
}

pub(super) fn read_request(argv: Vec<OsString>) -> Request {
    let cut = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let (head, tail) = argv.split_at(cut);
    let output = if head.iter().any(|a| a == "--json") {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let mut head: Vec<OsString> = head.iter().filter(|a| *a != "--json").cloned().collect();
    let mut name = None;
    for index in 0..head.len() {
        if head[index] == "--actor" && index + 1 < head.len() {
            name = Some(head[index + 1].clone());
            head.drain(index..index + 2);
            break;
        }
        if let Some(value) = head[index].as_bytes().strip_prefix(b"--actor=") {
            name = Some(OsString::from(std::ffi::OsStr::from_bytes(value)));
            head.remove(index);
            break;
        }
    }
    let mut color = None;
    let mut index = 0;
    while index < head.len() {
        if head[index] == "--color" {
            color = Some(head.get(index + 1).cloned());
            head.drain(index..(index + 2).min(head.len()));
        } else if let Some(value) = head[index].as_bytes().strip_prefix(b"--color=") {
            color = Some(Some(OsString::from(std::ffi::OsStr::from_bytes(value))));
            head.remove(index);
        } else {
            index += 1;
        }
    }
    head.extend(tail.iter().cloned());
    Request {
        output,
        name,
        color,
        args: head,
    }
}

pub(super) fn colors_for(request: &Request) -> Result<Colors, Failure> {
    let when = match &request.color {
        None => When::Auto,
        Some(given) => given.as_deref().and_then(When::named).ok_or_else(|| {
            let shown = given
                .as_deref()
                .map_or_else(String::new, |g| g.to_string_lossy().into_owned());
            Failure::usage(
                format!(
                    "invalid value '{shown}' for '--color <WHEN>' [possible values: auto, \
                     always, never]"
                ),
                "",
            )
        })?,
    };
    if request.output == OutputMode::Json {
        return Ok(Colors::default());
    }
    Ok(paint::colors(when, &|key| std::env::var_os(key)))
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
    Ok(settings)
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
