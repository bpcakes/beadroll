use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, waitpid};

use crate::runner::Env;

pub(crate) const IDENTITY: [&str; 4] = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];

pub(crate) fn clean_env(dir: Option<&Path>, home: &Path, extra: &[(&str, &OsString)]) -> Env {
    let mut vars: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_"))
        .collect();
    vars.insert("HOME".into(), home.as_os_str().to_owned());
    vars.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    vars.insert("GIT_CONFIG_GLOBAL".into(), home.join(".gitconfig").into());
    vars.insert("LC_ALL".into(), "C".into());
    for (name, value) in extra {
        vars.insert((*name).into(), (*value).clone());
    }
    Env::new(vars, dir.map(Path::to_path_buf), std::env::temp_dir()).unwrap()
}

pub(crate) fn scratch() -> (tempfile::TempDir, Env) {
    let dir = tempfile::tempdir().unwrap();
    let env = clean_env(Some(dir.path()), dir.path(), &[]);
    (dir, env)
}

pub(crate) fn bare(format: &str) -> (tempfile::TempDir, Env) {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("r.git");
    let made = clean_env(None, dir.path(), &[]);
    let object_format = format!("--object-format={format}");
    made.git([
        "init",
        "-q",
        "--bare",
        &object_format,
        git_dir.to_str().unwrap(),
    ])
    .check()
    .unwrap();
    let env = clean_env(None, dir.path(), &[("GIT_DIR", &git_dir.into_os_string())]);
    (dir, env)
}

pub(crate) fn assert_reaped(pid: Pid) {
    let status = waitpid(Some(pid), WaitOptions::NOHANG);
    assert!(
        matches!(status, Err(Errno::CHILD)),
        "session {pid} was not reaped: {status:?}"
    );
}

pub(crate) fn git_script(home: &Path, script: &str) -> Env {
    beadroll_test_support::timed_script(&home.join("git"), script);
    clean_env(Some(home), home, &[("PATH", &home.as_os_str().to_owned())])
}
