use beadroll_test_support::{
    HeldPush, Json, Machine, REMOTE_SETTLES, Sandbox, json_line, json_member, wait_until,
};

fn set_up(sandbox: &Sandbox) -> (Machine, String) {
    crate::fixtures::published_issue(sandbox, Machine::new, "a", "ex", "one")
}

fn release(sandbox: &Sandbox, held: HeldPush) {
    assert!(
        held.stalled(),
        "bead did not return during the stalled receive"
    );
    held.release();
    wait_until("the stalled receive side to finish", REMOTE_SETTLES, || {
        held.finished.exists()
    });
    sandbox.await_remote_settled();
    held.uninstall();
}

#[test]
fn stalled_receive_with_a_stderr_flood_is_given_up_before_the_stall_ends() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    let held = sandbox.hold_first_receive(
        "pre-receive",
        "cat >/dev/null\nhead -c 204800 /dev/zero | tr '\\0' x >&2 || exit 1",
    );
    a.bead(["comments", "add", &key, "stalled", "--offline"]);
    let stalled = a
        .cmd(["sync"])
        .env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH)
        .run_json();
    release(&sandbox, held);
    stalled.assert_error_code("REMOTE_UNREACHABLE");
    let settled = a.run_json(["sync"]);
    settled.assert_ok();
    let info = a.info();
    assert_eq!(
        json_member(&info, "pending_ownership"),
        &Json::Array(Vec::new())
    );
    let b = Machine::new(&sandbox, "b").synced();
    let shown = json_line(&b.show(&key));
    assert!(shown.contains("stalled"), "{shown}");
}

#[test]
fn claim_whose_ack_is_held_by_a_slow_post_receive_is_recovered() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    let held = sandbox.hold_first_receive("post-receive", "cat >/dev/null");
    let printed = a
        .cmd(["claim", &key])
        .env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH)
        .expect_json();
    release(&sandbox, held);
    let claim = json_member(&printed[0], "claim");
    assert_eq!(
        json_member(claim, "generation").as_i64(),
        Some(1),
        "{claim:?}"
    );
    let info = a.info();
    assert_eq!(
        json_member(&info, "pending_ownership"),
        &Json::Array(Vec::new())
    );
}
