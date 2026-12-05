use std::path::PathBuf;
use std::time::Duration;

use beadroll_store::glob_ending;
use beadroll_test_support::{
    Gate, Machine, Run, Sandbox, beside, executable, git, shell_quoted, within,
};

struct ClaimedTarget {
    a: Machine,
    b: Machine,
    key: String,
}

fn claimed_target(
    sandbox: &Sandbox,
    name: &str,
    make: fn(&Sandbox, &str) -> Machine,
) -> ClaimedTarget {
    let a = make(sandbox, &format!("{name}-a"));
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "release target"]).unwrap();
    let key = created["id"]
        .as_str()
        .expect("the new issue's id")
        .to_owned();
    a.bead(["sync"]);
    let b = make(sandbox, &format!("{name}-b"));
    b.bead(["sync"]);
    a.bead(["claim", &key]);
    ClaimedTarget { a, b, key }
}

fn pending(machine: &Machine) -> Vec<PathBuf> {
    glob_ending(&machine.store().join("pending"), ".json")
}

fn remote_kinds(sandbox: &Sandbox) -> Vec<String> {
    let args = ["log", "--reverse", "--format=%s", "refs/beads/journal"];
    let subjects = git(args, Some(sandbox.origin()));
    let words = subjects.split_whitespace();
    let kinds = words.filter(|word| ["claim", "fence", "sync"].contains(word));
    kinds.map(str::to_owned).collect()
}

fn hold_first_push(sandbox: &Sandbox, name: &str) -> PathBuf {
    let first = sandbox.root().join(format!("{name}-first-push"));
    let go = sandbox.root().join(format!("{name}-go"));
    let hook = sandbox.origin().join("hooks").join("pre-receive");
    let script = format!(
        "#!/bin/sh\nif mkdir {} 2>/dev/null; then\n  i=0\n  while [ ! -e {} ] && [ $i -lt 1200 ]; \
         do\n    sleep 0.05\n    i=$((i + 1))\n  done\nfi\nexit 0\n",
        shell_quoted(&first),
        shell_quoted(&go)
    );
    executable(&hook, script);
    go
}

fn release(a: &Machine, key: &str, between: &Gate) -> Run {
    let failpoints = format!("backoff@always={}", between.action());
    let release = a.cmd(["release", key, "--json"]);
    let release = release.env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH);
    release.env("BEAD_FAILPOINTS", &failpoints).run()
}

#[test]
fn timed_out_accepted_release_returns_success() {
    let sandbox = crate::sandbox();
    let ClaimedTarget { a, b, key } = claimed_target(&sandbox, "timeout", crate::rust_only);
    let go = hold_first_push(&sandbox, "timeout");
    let before = remote_kinds(&sandbox);
    let between = Gate::new(&sandbox, "timeout-between-rounds");
    let (result, landed) = beside(
        || release(&a, &key, &between),
        |finished| {
            between.meet(finished, || {
                std::fs::write(&go, b"").unwrap();
                within(Duration::from_secs(60), || {
                    remote_kinds(&sandbox).len() > before.len()
                })
            })
        },
    );
    std::fs::write(&go, b"").unwrap();
    assert_eq!(
        landed,
        Some(true),
        "bead did not wait between rounds, or the held push never landed: {}",
        result.stderr
    );
    assert_eq!(
        result.returncode(),
        0,
        "remote accepted the release, but recovery rebuilt it: {}",
        result.stderr
    );
    assert_eq!(remote_kinds(&sandbox)[before.len()..], ["claim"]);
    b.bead(["sync"]);
    assert!(a.show(&key).get("claim").is_none());
    assert!(b.show(&key).get("claim").is_none());
    assert_eq!(pending(&a), Vec::<PathBuf>::new());
}

#[test]
fn timed_out_release_fenced_by_its_own_next_round_is_built_again() {
    let sandbox = crate::sandbox();
    let ClaimedTarget { a, b, key } = claimed_target(&sandbox, "fenced", crate::rust_only);
    let go = hold_first_push(&sandbox, "fenced");
    let before = remote_kinds(&sandbox);
    let between = Gate::new(&sandbox, "fenced-between-rounds");
    let (result, met) = beside(
        || release(&a, &key, &between),
        |finished| between.meet(finished, || ()),
    );
    std::fs::write(&go, b"").unwrap();
    assert_eq!(
        met,
        Some(()),
        "bead did not wait between rounds: {}",
        result.stderr
    );
    assert_eq!(result.returncode(), 0, "{}", result.stderr);
    assert_eq!(remote_kinds(&sandbox)[before.len()..], ["fence", "claim"]);
    b.bead(["sync"]);
    assert!(a.show(&key).get("claim").is_none());
    assert!(b.show(&key).get("claim").is_none());
    assert_eq!(pending(&a), Vec::<PathBuf>::new());
}

#[test]
fn crash_after_accepted_release_can_be_retried_idempotently() {
    let sandbox = crate::sandbox();
    let ClaimedTarget { a, b, key } = claimed_target(&sandbox, "crash", Machine::new);

    let crashed = a
        .cmd(["release", &key, "--json"])
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let retry = a.run(["release", &key, "--json"]);
    b.bead(["sync"]);
    assert!(a.show(&key).get("claim").is_none());
    assert!(b.show(&key).get("claim").is_none());
    assert_eq!(pending(&a), Vec::<PathBuf>::new());
    assert_eq!(
        retry.returncode(),
        0,
        "accepted release was confirmed, but a command retry reports: {}",
        retry.stderr
    );
}
