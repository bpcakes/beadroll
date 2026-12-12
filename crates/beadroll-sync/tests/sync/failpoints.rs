use beadroll_store::Endpoint;
use beadroll_sync::{Error, Link, PublishMode, PushOutcome, locked};
use beadroll_test_support::{Machine, executable, git, git_on_path, shell_quoted};

use crate::support::{sandbox, workspace};

#[test]
fn a_lost_reply_drops_acceptance_whatever_the_exit_status() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let wrapper = sandbox.root().join("git-wrapper");
    std::fs::create_dir(&wrapper).unwrap();
    let real = shell_quoted(git_on_path());
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = push ]; then\n  {real} \"$@\" || exit $?\n  exit 1\nfi\nexec {real} \"$@\"\n"
    );
    executable(wrapper.join("git"), script);
    let path = format!(
        "{}:{}",
        wrapper.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let origin = sandbox.origin().as_os_str();
    let tip = || {
        let args = [
            "--git-dir".as_ref(),
            origin,
            "rev-parse".as_ref(),
            "refs/beads/journal".as_ref(),
        ];
        git(args, None)
    };
    let real_path = std::env::var("PATH").unwrap_or_default();
    for (path, failpoints, answer) in [
        (&path, "", PushOutcome::Ok),
        (&path, "push.reply=fail-reply", PushOutcome::Uncertain),
        (&real_path, "push.reply=fail-reply", PushOutcome::Uncertain),
    ] {
        let ws = workspace(
            &a,
            sandbox.origin(),
            &[("PATH", path), ("BEAD_FAILPOINTS", failpoints)],
        );
        let before = tip();
        let outcome = locked(&ws, || -> Result<PushOutcome, Error> {
            let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap())?;
            let fetched = link.fetch()?;
            link.merge(fetched.as_deref())?;
            link.publish(fetched.as_deref(), "fence", None, PublishMode::Fence)
        })
        .unwrap();
        assert_eq!(outcome, answer, "{failpoints:?}");
        assert_ne!(tip(), before, "the remote took the push: {failpoints:?}");
        let fired = u64::from(!failpoints.is_empty());
        assert_eq!(ws.settings.failpoints.hits("push.reply"), fired);
    }
}
