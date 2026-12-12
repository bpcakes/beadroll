use beadroll_store::Endpoint;
use beadroll_sync::{Error, Link, PublishMode, PushOutcome, locked};
use beadroll_test_support::Machine;

use crate::support::{sandbox, workspace};

#[test]
fn a_lost_reply_drops_acceptance_whatever_the_exit_status() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex").synced();
    let path = sandbox
        .nonzero_after_push()
        .into_string()
        .expect("a UTF-8 test PATH");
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
        let before = sandbox.journal_tip();
        let outcome = locked(&ws, || -> Result<PushOutcome, Error> {
            let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap())?;
            let fetched = link.fetch()?;
            link.merge(fetched.as_ref())?;
            link.publish(fetched.as_ref(), "fence", None, PublishMode::Fence)
        })
        .unwrap();
        assert_eq!(outcome, answer, "{failpoints:?}");
        assert_ne!(
            sandbox.journal_tip(),
            before,
            "the remote took the push: {failpoints:?}"
        );
        let fired = u64::from(!failpoints.is_empty());
        assert_eq!(ws.settings.failpoints.hits("push.reply"), fired);
    }
}
