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

#[test]
fn prime_sync_and_diff_sync_redact_remote_query_and_userinfo_credentials() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    create(&a, &["Local issue"]);
    let secret_remote = "https://demo:USERSECRET@127.0.0.1:1/org/repo.git?access_token=QUERYSECRET";

    for cmd in [
        ["prime", "--sync", "--remote", secret_remote, "--json"],
        ["diff", "--sync", "--remote", secret_remote, "--json"],
    ] {
        let out = a.cmd(cmd).failpoints("backoff@always=skip").run();
        out.assert_ok();
        for secret in ["USERSECRET", "QUERYSECRET"] {
            assert!(
                !out.stdout.contains(secret) && !out.stderr.contains(secret),
                "{cmd:?} leaked {secret}: stdout={} stderr={}",
                out.stdout,
                out.stderr
            );
        }
        let body = parse_json(&out.stdout).unwrap();
        let note = body["sync_note"].as_str().unwrap();
        assert!(
            note.contains("REMOTE_UNREACHABLE")
                && note.contains("https://127.0.0.1:1/org/repo.git"),
            "{cmd:?} sync_note should retain redacted URL and code: {note}"
        );
    }
}

#[test]
fn prime_sync_and_diff_sync_distinguish_uncertain_push_from_skipped_sync() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    a.bead(["sync"]);
    b.bead(["sync"]);

    let first = create(&a, &["Offline before prime", "--offline"]);
    let prime_out = a
        .cmd(["prime", "--sync", "--json"])
        .failpoints("push.reply=fail-reply;backoff@always=skip")
        .run();
    prime_out.assert_ok();
    let prime_body = parse_json(&prime_out.stdout).unwrap();
    let prime_note = prime_body["sync_note"].as_str().unwrap();
    assert!(
        prime_note.starts_with("Sync uncertain (REMOTE_UNREACHABLE):"),
        "uncertain push must not say Sync skipped: {prime_note}"
    );
    b.bead(["sync"]);
    assert_eq!(b.show(&first)["id"].as_str(), Some(first.as_str()));

    let second = create(&a, &["Offline before diff", "--offline"]);
    let diff_out = a
        .cmd(["diff", "--sync", "--json"])
        .failpoints("push.reply=fail-reply;backoff@always=skip")
        .run();
    diff_out.assert_ok();
    let diff_body = parse_json(&diff_out.stdout).unwrap();
    let diff_note = diff_body["sync_note"].as_str().unwrap();
    assert!(
        diff_note.starts_with("Sync uncertain (REMOTE_UNREACHABLE):"),
        "uncertain push must not say Sync skipped: {diff_note}"
    );
    b.bead(["sync"]);
    assert_eq!(b.show(&second)["id"].as_str(), Some(second.as_str()));
}

#[test]
fn prime_sync_and_diff_sync_redact_split_rewrite_config_errors() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    create(&a, &["Local issue"]);
    let coord = "https://coord.invalid/org/repo.git";

    for cmd in [
        ["prime", "--sync", "--remote", coord, "--json"],
        ["diff", "--sync", "--remote", coord, "--json"],
    ] {
        let out = a
            .cmd(cmd)
            .env("GIT_CONFIG_COUNT", "2")
            .env(
                "GIT_CONFIG_KEY_0",
                "url.https://fetchuser:FETCHSECRET@fetch.invalid/org/repo.git?token=FETCHTOK.insteadOf",
            )
            .env("GIT_CONFIG_VALUE_0", coord)
            .env(
                "GIT_CONFIG_KEY_1",
                "url.https://pushuser:PUSHSECRET@push.invalid/org/repo.git?token=PUSHTOK.pushInsteadOf",
            )
            .env("GIT_CONFIG_VALUE_1", coord)
            .run();
        assert_eq!(out.returncode(), 1, "{}", out.stdout);
        assert_eq!(code(&out), "CONFIG", "{}", out.stderr);
        for secret in ["FETCHSECRET", "FETCHTOK", "PUSHSECRET", "PUSHTOK"] {
            assert!(
                !out.stdout.contains(secret) && !out.stderr.contains(secret),
                "{cmd:?} leaked {secret}: stdout={} stderr={}",
                out.stdout,
                out.stderr
            );
        }
    }
}
