use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::hardening::scratch_git_config;

mod caller_git_environment;
mod checkout_hooks_do_not_run_on_beads_push;
mod every_checkout_shape_is_one_workspace;
mod harmless_global_git_settings;
mod transport_and_url_settings;

type Env = BTreeMap<OsString, OsString>;

fn git_env(genv: &Env) -> Env {
    let mut env: Env = std::env::vars_os()
        .filter(|(key, _)| !key.as_encoded_bytes().starts_with(b"GIT_"))
        .collect();
    env.extend(genv.clone());
    env
}

fn sh<S: AsRef<OsStr>>(args: &[S], cwd: Option<&Path>, env: &Env) -> String {
    let mut command = Command::new("git");
    command
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let output = command.output().expect("git starts");
    let shown: Vec<_> = args.iter().map(|a| a.as_ref().to_string_lossy()).collect();
    assert!(
        output.status.success(),
        "git {}: {}",
        shown.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git's output is UTF-8")
        .trim()
        .to_owned()
}

fn has_ref(git_dir: &Path, reference: &str) -> bool {
    beadroll_test_support::git_command()
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "-q", "--verify", reference])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git starts")
        .success()
}
