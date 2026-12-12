use std::path::Path;
use std::time::Duration;

use beadroll_test_support::{
    Invocation, Json, Machine, ProcessGroup, Sandbox, code, json_member, parse_json,
};

use super::{HookPosition, git_wrapper, setup, two};
use crate::fixtures::{assert_claim_recovered, crash_after_push};

fn pair(sandbox: &Sandbox) -> (Machine, Machine, String) {
    let (a, key) = setup(sandbox);
    let b = two(sandbox, &a);
    (a, b, key)
}

fn claim(issue: &Json) -> Json {
    json_member(issue, "claim").clone()
}

fn retry_claim(a: &Machine, key: &str) -> Json {
    assert!(a.show(key).get("claim").is_none());
    claim(&a.bead(["claim", key]).unwrap()[0])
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
    let (a, b, key) = pair(&sandbox);
    let marker = sandbox.root().join("pushed");
    let mut worker = claim_paused_after_push(&sandbox, &a, &key, &marker).spawn(ProcessGroup::Own);
    worker.wait_for(&marker, Duration::from_secs(15));
    worker.kill().expect("the claim's process group");
    let _ = worker.communicate(Duration::from_secs(5));
    let recovered = retry_claim(&a, &key);
    assert_claim_recovered(&a, &b, &key, &recovered);
}

#[test]
fn bug_local_write_after_lost_ack_must_not_fork_accepted_claim() {
    let sandbox = crate::sandbox();
    let (a, b, key) = pair(&sandbox);
    crash_after_push(&a, &["claim", &key, "--json"]);
    assert!(a.show(&key).get("claim").is_none());
    let text = "local work after lost acknowledgement";
    a.bead(["comments", "add", &key, text]);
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
    let (a, b, key) = pair(&sandbox);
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
        retry_claim(&a, &key)
    };
    assert_claim_recovered(&a, &b, &key, &recovered);
}
