use beadroll_test_support::{Machine, code, git, parse_json};

use super::super::fixtures::{clone_mirror, create, machine, rust_machine};

#[test]
fn prime_sync_reads_adopted_workspace_after_remote_move() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = clone_mirror(&sandbox, "moved-prime.git");
    let c = Machine::new(&sandbox, "c");
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(c.checkout()),
    );

    let primed = c.bead(["prime", "--sync"]).unwrap();
    assert_eq!(primed["prefix"].as_str(), Some("ex"), "{primed:?}");
    assert_eq!(primed["ready_count"].as_i64(), Some(1), "{primed:?}");
}

#[test]
fn prime_sync_propagates_config_errors_while_local_prime_succeeds() {
    let sandbox = crate::sandbox();
    let broken = Machine::new(&sandbox, "broken-cfg");
    std::fs::write(broken.checkout().join(".beadroll.json"), "{not valid json").unwrap();

    let prime_sync = broken.run(["prime", "--sync", "--json"]);
    assert_eq!(prime_sync.returncode(), 1, "{}", prime_sync.stdout);
    assert_eq!(code(&prime_sync), "CONFIG");

    let prime_local = broken.run(["prime", "--json"]);
    prime_local.assert_ok();
}

#[test]
fn prime_sync_keeps_adopted_workspace_when_retry_exchange_fails() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = clone_mirror(&sandbox, "moved-prime-retry.git");
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(c.checkout()),
    );

    let prime_fallback = c
        .cmd(["prime", "--sync", "--json"])
        .failpoints("fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    prime_fallback.assert_ok();
    let prime_body = parse_json(&prime_fallback.stdout).unwrap();
    assert_eq!(prime_body["prefix"].as_str(), Some("ex"), "{prime_body:?}");
    assert_eq!(
        prime_body["ready_count"].as_i64(),
        Some(1),
        "{prime_body:?}"
    );
}

#[test]
fn prime_sync_preserves_fallback_details_and_propagates_fatal_errors() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    create(&a, &["Local issue"]);

    let prime_unreachable = a
        .cmd(["prime", "--sync", "--json"])
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    prime_unreachable.assert_ok();
    let prime_body = parse_json(&prime_unreachable.stdout).unwrap();
    let prime_note = prime_body["sync_note"].as_str().unwrap();
    assert!(
        prime_note.contains("REMOTE_UNREACHABLE") && prime_note.contains("fetch.result"),
        "prime fallback sync_note must retain error details: {prime_note}"
    );

    let fatal_prime = a
        .cmd(["prime", "--sync", "--json"])
        .failpoints("fetch.result@always=error(FORMAT_UNSUPPORTED)")
        .run();
    assert_eq!(fatal_prime.returncode(), 1, "{}", fatal_prime.stdout);
    assert_eq!(code(&fatal_prime), "FORMAT_UNSUPPORTED");
}
