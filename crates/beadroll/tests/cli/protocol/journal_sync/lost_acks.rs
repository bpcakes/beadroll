use std::time::Duration;

use crate::fixtures::crash_after_push;
use beadroll_test_support::{Invocation, Json, Machine, ProcessGroup, Sandbox, code, parse_json};
use std::path::Path;

use super::{git_wrapper, setup, two};
use crate::protocol::journal_sync::HookPosition;

fn claim(issue: &Json) -> Json {
    let claim = issue.get("claim").cloned();
    claim.unwrap_or_else(|| panic!("no claim in {issue:?}"))
}

fn ops(rows: &Json) -> Vec<&str> {
    let rows = rows
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {rows:?}"));
    rows.iter()
        .map(|row| {
            row["op"]
                .as_str()
                .unwrap_or_else(|| panic!("no op in {row:?}"))
        })
        .collect()
}

fn claim_paused_after_push<'a>(
    sandbox: &Sandbox,
    a: &'a Machine,
    key: &str,
    marker: &Path,
) -> Invocation<'a> {
    let path = git_wrapper(sandbox, "push", marker, HookPosition::After);
    a.cmd(["claim", key, "--json"]).env("PATH", path)
}

#[test]
fn claim_lost_ack_after_real_push_kill_is_recovered() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let b = two(&sandbox, &a);
    let marker = sandbox.root().join("pushed");
    let mut worker = claim_paused_after_push(&sandbox, &a, &key, &marker).spawn(ProcessGroup::Own);
    worker.wait_for(&marker, Duration::from_secs(15));
    worker.kill().expect("the claim's process group");
    let _ = worker.communicate(Duration::from_secs(5));
    assert!(a.show(&key).get("claim").is_none());
    let recovered = claim(&a.bead(["claim", &key]).unwrap()[0]);
    assert_eq!(recovered["generation"].as_i64(), Some(1));
    let log = a.bead(["log", &key]).unwrap();
    let claims = ops(&log).into_iter().filter(|op| *op == "claim").count();
    assert_eq!(claims, 1);
    b.bead(["sync"]);
    assert_eq!(claim(&b.show(&key)), recovered);
}

#[test]
fn bug_local_write_after_lost_ack_must_not_fork_accepted_claim() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let b = two(&sandbox, &a);
    crash_after_push(&a, &["claim", &key, "--json"]);
    assert!(a.show(&key).get("claim").is_none());
    let text = "local work after lost acknowledgement";
    let local = a.run(["comments", "add", &key, text, "--json"]);
    assert_eq!(local.returncode(), 0, "{}", local.stderr);
    b.bead(["sync"]);
    let accepted = claim(&b.show(&key));
    let recovered = a.run(["sync", "--json"]);
    assert_eq!(
        recovered.returncode(),
        0,
        "an accepted online claim and acknowledged local comment now occupy forked own journals: {}",
        recovered.stderr
    );
    assert_eq!(claim(&a.show(&key)), accepted);
    assert_eq!(a.show(&key)["comments"][0]["text"].as_str(), Some(text));
}

#[test]
fn claim_timeout_after_real_applied_push_is_recovered() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let b = two(&sandbox, &a);
    let marker = sandbox.root().join("pushed");
    let claiming = claim_paused_after_push(&sandbox, &a, &key, &marker);
    let result = claiming.env("BEAD_NET_TIMEOUT", "2").run();
    assert!(marker.exists());
    let recovered = if result.returncode() == 0 {
        claim(&parse_json(&result.stdout).unwrap()[0])
    } else {
        let code = code(&result);
        assert!(
            ["REMOTE_UNREACHABLE", "UNRESOLVED"].contains(&code.as_str()),
            "{code}"
        );
        assert!(a.show(&key).get("claim").is_none());
        claim(&a.bead(["claim", &key]).unwrap()[0])
    };
    assert_eq!(recovered["generation"].as_i64(), Some(1));
    assert_eq!(claim(&a.show(&key)), recovered);
    b.bead(["sync"]);
    assert_eq!(claim(&b.show(&key)), recovered);
}
