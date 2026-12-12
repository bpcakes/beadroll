use beadroll_test_support::{Json, Machine, code, executable};

use crate::commands::fixtures::{count, ops};
use crate::fixtures::{crash_after_push, crash_before_push};

#[test]
fn crash_before_push_of_a_later_command_keeps_the_accepted_close() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "crash").initialized("ex");
    let x = a.create("X");
    let y = a.create("Y");
    a.bead(["sync"]);
    let close = ["update", &x, "--claim", "--status", "closed", "--json"];
    crash_after_push(&a, &close);
    crash_before_push(a.cmd(["claim", &y, "--json"]));
    let retry = a.run(close);
    assert_eq!(
        retry.returncode(),
        0,
        "retry of the accepted close not recognised: {}",
        retry.stderr
    );
    assert_eq!(count(&ops(&a, &x), "close"), 1);
    assert_eq!(a.show(&x)["status"], Json::from("closed"));
}

#[test]
fn unresolved_later_command_keeps_the_accepted_release() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "unresolved").initialized("ex");
    let x = a.create("X");
    let y = a.create("Y");
    a.bead(["claim", &x]);
    a.bead(["sync"]);
    crash_after_push(&a, &["release", &x, "--json"]);
    let gate = sandbox.root().join("gate");
    std::fs::create_dir(&gate).unwrap();
    let hook = sandbox.origin().join("hooks").join("pre-receive");
    let script = format!(
        "#!/bin/sh\nwhile [ -d '{}' ]; do sleep 0.05; done\nexit 1\n",
        gate.display()
    );
    executable(&hook, script);
    let later = a
        .cmd(["claim", &y, "--json"])
        .env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH)
        .run();
    std::fs::remove_dir(&gate).unwrap();
    sandbox.await_remote_settled();
    std::fs::remove_file(&hook).unwrap();
    assert_eq!(later.returncode(), 1, "{}", later.stderr);
    assert_eq!(code(&later), "UNRESOLVED");
    let retry = a.run(["release", &x, "--json"]);
    assert_eq!(
        retry.returncode(),
        0,
        "retry of the accepted release not recognised: {}",
        retry.stderr
    );
    assert_eq!(count(&ops(&a, &x), "release"), 1);
    assert!(
        a.show(&x).get("claim").is_none(),
        "the release did not stand"
    );
}

#[test]
fn failed_later_command_does_not_make_the_retry_reapply_edits() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "overwrite").initialized("ex");
    let x = a.create("X");
    let y = a.create("Y");
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "overwrite-b").synced();
    let retitle = ["update", &x, "--claim", "--title", "from-A", "--json"];
    crash_after_push(&a, &retitle);
    b.bead(["sync"]);
    b.bead(["update", &x, "--title", "from-B"]);
    b.bead(["sync"]);
    crash_before_push(a.cmd(["claim", &y, "--json"]));
    let retry = a.run(retitle);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    a.bead(["sync"]);
    b.bead(["sync"]);
    assert_eq!(
        b.show(&x).get("title"),
        Some(&Json::from("from-B")),
        "the accepted update was applied a second time, over the other machine's later title"
    );
}
