use crate::hardening::status_and_owner;
use beadroll_test_support::{Machine, Sandbox};

const BEFORE_ANY_PUSH: &str = "push.before=exit(98)";

struct SetUp {
    _sandbox: Sandbox,
    a: Machine,
    b: Machine,
    key: String,
}

fn set_up() -> SetUp {
    let sandbox = crate::sandbox();
    let (a, b) = (
        crate::rust_only(&sandbox, "a"),
        crate::rust_only(&sandbox, "b"),
    );
    a.bead(["init", "--prefix", "gc"]);
    let created = a.bead(["create", "work"]).expect("the new issue");
    let key = created["id"].as_str().expect("an id").to_owned();
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["claim", &key]);
    b.bead(["sync"]);
    assert!(
        b.show(&key).get("claim").is_some(),
        "b does not see the claim"
    );
    SetUp {
        _sandbox: sandbox,
        a,
        b,
        key,
    }
}

fn crash_then_retry(command: &str, rest: &[&str]) -> (String, Option<String>) {
    let s = set_up();
    let argv: Vec<&str> = [command, s.key.as_str()]
        .into_iter()
        .chain(rest.iter().copied())
        .chain(["--json"])
        .collect();
    let crashed = s.a.cmd(&argv).env("BEAD_FAILPOINTS", BEFORE_ANY_PUSH).run();
    assert_eq!(
        crashed.returncode(),
        98,
        "the failpoint did not stop bead before the push: {}",
        crashed.stderr
    );
    s.b.bead(["sync"]);
    assert_eq!(
        status_and_owner(&s.b, &s.key).0,
        "in_progress",
        "the crashed run published after all"
    );
    let retry = s.a.run(&argv);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    s.b.bead(["sync"]);
    status_and_owner(&s.b, &s.key)
}

fn unpublished(command: &str, seen: &(String, Option<String>)) -> String {
    format!(
        "the retried {command} answered success, yet the other machine still sees the issue \
         {} and claimed by {:?}: the end of the claim was never published",
        seen.0, seen.1
    )
}

fn ended(status: &str) -> (String, Option<String>) {
    (status.to_owned(), None)
}

#[test]
fn retried_close_publishes_the_end_of_the_claim() {
    let seen = crash_then_retry("close", &["--reason", "done"]);
    assert_eq!(seen, ended("closed"), "{}", unpublished("close", &seen));
}

#[test]
fn retried_delete_publishes_the_end_of_the_claim() {
    let seen = crash_then_retry("delete", &["--reason", "gone"]);
    assert_eq!(seen, ended("tombstone"), "{}", unpublished("delete", &seen));
}

#[test]
fn retried_update_status_closed_publishes_the_end_of_the_claim() {
    let seen = crash_then_retry("update", &["--status", "closed"]);
    assert_eq!(
        seen,
        ended("closed"),
        "{}",
        unpublished("update --status closed", &seen)
    );
}
