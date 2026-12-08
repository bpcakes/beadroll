use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use beadroll_test_support::{Machine, Sandbox, executable, git_command, path_text};

#[test]
fn fixture_git_writes_ignore_inherited_repository_and_object_routing() {
    beadroll_test_support::assert_git_isolation(&[
        "commands::end_to_end::checkouts::a_commit_made_with_the_clock_ahead_is_merged_once_main_has_it",
        "hardening::non_utf8_git_and_ps_output_is_not_a_traceback::every_command_with_an_origin_url_that_is_not_utf8",
        "hardening::non_utf8_git_and_ps_output_is_not_a_traceback::create_on_a_branch_whose_name_is_not_utf8",
        "hardening::non_utf8_git_and_ps_output_is_not_a_traceback::show_closed_issue_when_origin_head_names_a_latin1_branch",
        "hardening::unexpected_input::foreign_folder_default_quote_path::non_utf8_ref_folder_does_not_crash_sync_under_default_quotepath",
    ]);
}

const HOOKS: [&str; 9] = [
    "post-checkout",
    "pre-commit",
    "commit-msg",
    "post-commit",
    "reference-transaction",
    "pre-push",
    "pre-receive",
    "update",
    "post-receive",
];

// A scratch home, never the real one, whose `.gitconfig` signs every commit with a failing `gpg`
// and hooks everything; each hook and the `gpg` note their name in `ran`.
struct Planted {
    home: PathBuf,
    config: PathBuf,
    ran: PathBuf,
}

impl Planted {
    fn new(sandbox: &Sandbox) -> Planted {
        let home = sandbox.root().join("planted-home");
        let hooks = home.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let ran = home.join("ran");
        let noting = |name: &str| format!("#!/bin/sh\necho {name} >> '{}'\n", path_text(&ran));
        for hook in HOOKS {
            executable(hooks.join(hook), noting(hook));
        }
        let gpg = home.join("gpg");
        executable(&gpg, noting("gpg") + "exit 1\n");
        let config = home.join(".gitconfig");
        let text = format!(
            "[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = {}\n[core]\n\thooksPath = {}\n",
            path_text(&gpg),
            path_text(&hooks),
        );
        std::fs::write(&config, text).unwrap();
        Planted { home, config, ran }
    }

    fn ran(&self) -> String {
        std::fs::read_to_string(&self.ran).unwrap_or_default()
    }

    fn at_home<'c>(&self, command: &'c mut Command) -> &'c mut Command {
        command
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
    }
}

fn git_at_home(
    planted: &Planted,
    global: Option<&Path>,
    dir: &Path,
    args: &[&str],
) -> (bool, String) {
    let mut command = git_command();
    planted.at_home(&mut command);
    if let Some(global) = global {
        command.env("GIT_CONFIG_GLOBAL", global);
    }
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let output = command
        .args(identity)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("git starts");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.success(), stderr)
}

#[test]
fn a_fixtures_git_reads_no_global_git_configuration() {
    let sandbox = crate::sandbox();
    let planted = Planted::new(&sandbox);
    for (name, global) in [
        ("isolated", None),
        ("chosen", Some(planted.config.as_path())),
    ] {
        let checkout = sandbox.root().join(name);
        let origin = path_text(sandbox.origin());
        let at = |args: &[&str]| git_at_home(&planted, global, sandbox.root(), args);
        let in_checkout = |args: &[&str]| git_at_home(&planted, global, &checkout, args);
        let cloned = at(&["clone", "-q", origin, path_text(&checkout)]);
        let committed = in_checkout(&["commit", "-q", "--allow-empty", "-m", name]);
        let pushed = in_checkout(&["push", "-q", "origin", "HEAD:main"]);
        if global.is_none() {
            for (step, (done, stderr)) in
                [("clone", cloned), ("commit", committed), ("push", pushed)]
            {
                assert!(done, "{step}: {stderr}");
            }
            assert_eq!(planted.ran(), "", "the planted configuration took effect");
            let commit = sandbox.origin_git(["cat-file", "commit", "main"]);
            assert!(!commit.contains("gpgsig"), "{commit}");
        } else {
            let (done, stderr) = committed;
            assert!(
                !done,
                "a commit the failing gpg was to sign was made: {stderr}"
            );
            let ran = planted.ran();
            for noted in ["post-checkout", "reference-transaction", "gpg"] {
                assert!(ran.lines().any(|line| line == noted), "no {noted}: {ran}");
            }
        }
    }
}

#[test]
fn a_machines_bead_reads_no_global_git_configuration() {
    let sandbox = crate::sandbox();
    let planted = Planted::new(&sandbox);
    let isolated = Machine::new(&sandbox, "isolated");
    for args in [
        &["init", "--prefix", "ex"][..],
        &["create", "planted"],
        &["sync"],
    ] {
        let mut command = isolated.cmd(args.iter().chain(&["--json"])).command();
        let output = planted.at_home(&mut command).output().expect("bead starts");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
    }
    assert_eq!(planted.ran(), "", "the planted configuration took effect");
    let journal = sandbox.origin_git(["cat-file", "commit", "refs/beads/journal"]);
    assert!(!journal.contains("gpgsig"), "{journal}");

    // bead commits with commit-tree, which git never signs: only the hooks show the config here
    let mut chosen = Machine::new(&sandbox, "chosen");
    let config = planted.config.clone().into_os_string();
    chosen.extra.insert("GIT_CONFIG_GLOBAL".into(), config);
    chosen.run(["sync", "--json"]).assert_ok();
    chosen.run(["create", "hooked", "--json"]).assert_ok();
    let ran = planted.ran();
    for noted in ["reference-transaction", "pre-receive"] {
        assert!(ran.lines().any(|line| line == noted), "no {noted}: {ran}");
    }
}
