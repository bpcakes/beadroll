use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;

use beadroll_test_support::{Machine, Sandbox};

use super::{git_with_exact_env as sh, scratch_git_config};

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

fn publish_one(a: &Machine) -> String {
    a.bead(["init"]);
    let issue = a.create("one");
    a.bead(["sync"]);
    issue
}

fn checkout(sandbox: &Sandbox, env: Env) -> (Machine, String, String) {
    let mut a = Machine::new(sandbox, "a");
    a.extra.extend(env);
    let issue = publish_one(&a);
    let info = a.bead(["info"]).expect("info");
    let workspace = info["workspace"].as_str().expect("a workspace").to_owned();
    std::fs::create_dir(a.checkout().join("src")).unwrap();
    (a, issue, workspace)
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
