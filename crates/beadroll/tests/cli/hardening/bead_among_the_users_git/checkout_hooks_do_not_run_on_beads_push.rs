use std::process::Command;

use beadroll_test_support::{Machine, executable, git, shell_quoted};

use super::scratch_git_config;

#[test]
fn checkout_and_husky_pre_push_hooks_never_run() {
    let sandbox = crate::sandbox();
    let marker = sandbox.root().join("hook's marker");
    let mut a = Machine::new(&sandbox, "a");
    a.extra.extend(scratch_git_config(&sandbox, &[]));
    let hooks = [
        a.checkout().join(".git").join("hooks").join("pre-push"),
        a.checkout().join(".husky").join("pre-push"),
    ];
    let script = format!("#!/bin/sh\ntouch {}\nexit 1\n", shell_quoted(&marker));
    for hook in hooks {
        std::fs::create_dir_all(hook.parent().expect("a hooks folder")).unwrap();
        executable(&hook, &script);
        let status = Command::new(&hook).status().expect("the hook starts");
        assert_eq!(status.code(), Some(1));
        std::fs::remove_file(&marker).expect("the hook leaves a marker when it runs");
    }
    git(["config", "core.hooksPath", ".husky"], Some(a.checkout()));
    let issue = super::publish_one(&a);
    assert!(
        !marker.exists(),
        "a checkout pre-push hook ran on bead sync"
    );
    a.bead(["claim", &issue]);
    assert!(
        !marker.exists(),
        "a checkout pre-push hook ran on bead claim"
    );
    assert_eq!(a.show(&issue)["status"].as_str(), Some("in_progress"));
}
