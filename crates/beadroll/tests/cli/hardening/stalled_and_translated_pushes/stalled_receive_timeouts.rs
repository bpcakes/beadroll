use std::path::Path;
use std::time::Instant;

use beadroll_core::json::{Format, write};
use beadroll_test_support::{
    Json, Machine, REMOTE_SETTLES, Sandbox, code, executable, json_member, parse_json, printed_id,
    shell_quoted, wait_until,
};

fn set_up(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "one"]));
    a.bead(["sync"]);
    (a, key)
}

fn wait_for(done: &Path) {
    wait_until("the stalled receive side to finish", REMOTE_SETTLES, || {
        done.exists()
    });
}

#[test]
fn stalled_receive_with_a_stderr_flood_is_given_up_before_the_stall_ends() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    let done = sandbox.root().join("hook-done");
    let hook = sandbox.origin().join("hooks").join("pre-receive");
    let script = format!(
        "#!/bin/sh\ncat >/dev/null\nhead -c 204800 /dev/zero | tr '\\0' x >&2\nsleep 8\ntouch \
         {}\nexit 0\n",
        shell_quoted(&done)
    );
    executable(&hook, &script);
    a.bead(["comments", "add", &key, "stalled", "--offline"]);
    let started = Instant::now();
    let stalled = a
        .cmd(["sync", "--json"])
        .env("BEAD_NET_TIMEOUT", "1.5")
        .run();
    let took = started.elapsed();
    assert!(
        !done.exists(),
        "bead waited for the stalled receive ({took:?})"
    );
    assert_eq!(code(&stalled), "REMOTE_UNREACHABLE");
    wait_for(&done);
    std::fs::remove_file(&hook).unwrap();
    sandbox.await_remote_settled();
    let settled = a.run(["sync", "--json"]);
    assert_eq!(settled.returncode(), 0, "{}", settled.stderr);
    let info = a.bead(["info"]).expect("bead info prints a record");
    assert_eq!(
        json_member(&info, "pending_ownership"),
        &Json::Array(Vec::new())
    );
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let shown = write(&b.show(&key), Format::ASCII).unwrap();
    assert!(shown.contains("stalled"), "{shown}");
}

#[test]
fn claim_whose_ack_is_held_by_a_slow_post_receive_is_recovered() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    let gate = sandbox.root().join("slow-once");
    let done = sandbox.root().join("slow-done");
    let hook = sandbox.origin().join("hooks").join("post-receive");
    let script = format!(
        "#!/bin/sh\ncat >/dev/null\nif mkdir {} 2>/dev/null; then sleep 4; touch {}; fi\nexit 0\n",
        shell_quoted(&gate),
        shell_quoted(&done)
    );
    executable(&hook, &script);
    let claimed = a
        .cmd(["claim", &key, "--json"])
        .env("BEAD_NET_TIMEOUT", "1.5")
        .run();
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    assert!(gate.exists(), "the slow post-receive never ran");
    let printed = parse_json(&claimed.stdout).unwrap();
    let claim = json_member(&printed[0], "claim");
    assert_eq!(
        json_member(claim, "generation").as_i64(),
        Some(1),
        "{claim:?}"
    );
    let info = a.bead(["info"]).expect("bead info prints a record");
    assert_eq!(
        json_member(&info, "pending_ownership"),
        &Json::Array(Vec::new())
    );
    wait_for(&done);
}
