use std::path::{Path, PathBuf};

use beadroll_store::glob_ending;
use beadroll_test_support::{Machine, Sandbox, executable, git_command, path_text, shell_quoted};

use super::{config_env, git_with_exact_env, write_git_config};

struct Hooks {
    sandbox: Sandbox,
    log: PathBuf,
    config: PathBuf,
    a: Machine,
}

impl Hooks {
    fn set_up() -> Hooks {
        let sandbox = crate::sandbox();
        let log = sandbox.root().join("hook.log");
        let config = sandbox.root().join("global.gitconfig");
        let mut a = Machine::new(&sandbox, "a");
        write_git_config(&config, &[]);
        a.extra.extend(config_env(&config));
        Hooks {
            sandbox,
            log,
            config,
            a,
        }
    }

    fn hook(&self, path: &Path, body: &str) -> PathBuf {
        std::fs::create_dir_all(path.parent().expect("the hook's folder")).unwrap();
        let log = shell_quoted(&self.log);
        let script = format!("#!/bin/sh\necho \"$0 ran in $PWD\" >> {log}\n{body}\n");
        executable(path, script);
        path.to_path_buf()
    }

    fn ran(&self) -> String {
        if self.log.exists() {
            std::fs::read_to_string(&self.log).unwrap()
        } else {
            String::new()
        }
    }

    fn configure(&self, settings: &[(&str, &str)]) {
        write_git_config(&self.config, settings);
    }

    fn assert_claim_and_sync_work(&self, issue: &str) {
        let claim = self.a.run(["claim", issue, "--json"]);
        assert_eq!(
            claim.returncode(),
            0,
            "claim: {} (hook log: {:?})",
            claim.stderr,
            self.ran()
        );
        let sync = self.a.run(["sync", "--json"]);
        assert_eq!(
            sync.returncode(),
            0,
            "sync: {} (hook log: {:?})",
            sync.stderr,
            self.ran()
        );
        assert_eq!(
            glob_ending(&self.a.store().join("pending"), ".json"),
            Vec::<PathBuf>::new(),
            "an attempt stayed unsettled"
        );
        assert_eq!(self.ran(), "", "a client hook ran on bead's private push");
    }

    fn tracker(&self) -> String {
        self.a.bead(["init", "--prefix", "hk"]);
        self.a.create("one")
    }
}

#[test]
fn template_hook_is_not_copied_into_sync_git() {
    let h = Hooks::set_up();
    let template = h.sandbox.root().join("template");
    let blocked = "echo 'scanner: push blocked' >&2\nexit 1";
    h.hook(&template.join("hooks").join("pre-push"), blocked);
    h.configure(&[("init.templateDir", path_text(&template))]);
    let issue = h.tracker();
    h.a.run(["sync", "--json"]).assert_ok();
    h.configure(&[]);
    let copied = h.a.store().join("sync.git").join("hooks").join("pre-push");
    assert!(
        !copied.exists(),
        "the user's template hook was copied to {}",
        copied.display()
    );
    h.assert_claim_and_sync_work(&issue);
}

#[test]
fn global_hook_written_for_code_pushes_does_not_block_claims() {
    let h = Hooks::set_up();
    let hooks = h.sandbox.root().join("hooks");
    let body = "git rev-parse --show-toplevel >/dev/null || exit 1";
    h.hook(&hooks.join("pre-push"), body);
    let issue = h.tracker();
    h.a.bead(["sync"]);
    h.configure(&[("core.hooksPath", path_text(&hooks))]);
    let env = h.a.env(None, "codex");
    let commit = ["commit", "-q", "--allow-empty", "-m", "work"];
    git_with_exact_env(&commit, Some(h.a.checkout()), &env);
    let push = ["push", "-q", "origin", "HEAD:refs/heads/topic"];
    git_with_exact_env(&push, Some(h.a.checkout()), &env);
    assert!(
        h.ran().contains("ran in"),
        "the hook did not run on the user's own push"
    );
    std::fs::remove_file(&h.log).unwrap();
    h.assert_claim_and_sync_work(&issue);
}

#[test]
fn hook_already_in_an_existing_sync_git_is_not_run() {
    let h = Hooks::set_up();
    let issue = h.tracker();
    h.a.bead(["sync"]);
    let hook = h.a.store().join("sync.git").join("hooks").join("pre-push");
    h.hook(&hook, "echo 'policy: refused' >&2\nexit 1");
    h.assert_claim_and_sync_work(&issue);
}

#[test]
fn config_based_global_hook_does_not_block_claims() {
    let h = Hooks::set_up();
    let refusing = "echo 'policy: refused' >&2\nexit 1";
    let script = h.hook(&h.sandbox.root().join("policy-hook"), refusing);
    let command = shell_quoted(&script);
    let settings = [
        ("hook.policy.event", "pre-push"),
        ("hook.policy.command", &command),
    ];
    let probe_config = h.sandbox.root().join("probe.gitconfig");
    write_git_config(&probe_config, &settings);
    let listed = git_command()
        .arg("--git-dir")
        .arg(h.sandbox.origin())
        .args(["hook", "list", "pre-push"])
        .current_dir(h.sandbox.root())
        .env("GIT_CONFIG_GLOBAL", &probe_config)
        .output()
        .expect("git starts");
    if !String::from_utf8_lossy(&listed.stdout).contains("policy") {
        eprintln!("skipped: this git has no config-based hooks");
        return;
    }
    let issue = h.tracker();
    h.a.bead(["sync"]);
    h.configure(&settings);
    h.assert_claim_and_sync_work(&issue);
}
