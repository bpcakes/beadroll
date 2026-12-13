use std::path::Path;

use beadroll_test_support::{Json, Machine, code, json, parse_json, path_text, printed_id};

use super::fixtures::{count, machine, ops, plant_accepted_attempt};
use crate::fixtures::{crash_after_push, crashing_after_push, in_locale, pending_receipts, titles};

fn receipts(machine: &Machine) -> usize {
    pending_receipts(machine).len()
}

#[test]
fn failed_command_does_not_forget_an_accepted_retry() {
    let retry = |m: &Machine, update: &[&str]| {
        m.bead(["sync"]);
        crash_after_push(m, update);
        let missed = m.run(["claim", "missing-id", "--json"]);
        assert_ne!(missed.returncode(), 0, "{}", missed.stdout);
        assert_eq!(receipts(m), 1);
        m.run(update).assert_ok();
    };
    let (sandbox, owner) = crate::tracker("owner");
    let key = owner.create("close once");
    retry(&owner, &claiming_update(&key, "--status", "closed"));
    assert_eq!(count(&ops(&owner, &key), "close"), 1);

    let parent = machine(&sandbox, "parent");
    let first = parent.create("first");
    let second = parent.create("second");
    let child = printed_id(parent.bead(["create", "child", "--parent", &first]));
    retry(&parent, &claiming_update(&child, "--parent", &second));
    assert_eq!(
        parent.show(&child).get("parent").and_then(|p| p.as_str()),
        Some(second.as_str())
    );
    assert_eq!(count(&ops(&parent, &child), "dep_remove"), 1);
}

fn claiming_update<'a>(key: &'a str, option: &'a str, value: &'a str) -> [&'a str; 6] {
    ["update", key, "--claim", option, value, "--json"]
}

#[test]
fn locale_retry_keeps_the_accepted_description() {
    let sandbox = crate::sandbox();
    let body = sandbox.root().join("cafe.txt");
    std::fs::write(&body, "café body\n".as_bytes()).unwrap();
    let body = body.to_str().unwrap();
    for (name, title, locale) in [
        ("latin", "locale", "en_US.ISO8859-1"),
        ("c-locale", "locale c", "C"),
    ] {
        let m = machine(&sandbox, name);
        let key = m.create(title);
        m.bead(["sync"]);
        let describe = claiming_update(&key, "--description-file", body);
        crash_after_push(&m, &describe);
        let retry = in_locale(m.cmd(describe), locale).run();
        retry.assert_ok();
        assert!(!retry.crashed(), "{locale}: {}", retry.stderr);
        assert_eq!(
            m.show(&key)["description"].as_str(),
            Some("café body\n"),
            "{locale}"
        );
        assert_eq!(count(&ops(&m, &key), "set"), 1, "{locale}");
    }
}

#[track_caller]
fn retry_changed_file(m: &Machine, key: &str, body: &Path, before_retry: impl FnOnce()) {
    m.bead(["sync"]);
    std::fs::write(body, "first body").unwrap();
    let describe = claiming_update(key, "--description-file", path_text(body));
    crash_after_push(m, &describe);
    before_retry();
    std::fs::write(body, "second body").unwrap();
    m.run(describe).assert_ok();
    assert_eq!(m.show(key)["description"].as_str(), Some("second body"));
}

#[test]
fn receipt_identity_holds_for_actor_sync_stdin_and_json() {
    let (sandbox, m) = crate::tracker("receipt-ok");
    let key = m.create("receipt");
    retry_changed_file(&m, &key, &sandbox.root().join("body.txt"), || {
        let other = m
            .cmd(["claim", "missing-id", "--json"])
            .thread("other-thread")
            .run();
        assert_ne!(other.returncode(), 0, "{}", other.stdout);
        assert_eq!(receipts(&m), 1);
        let synced = m.run(["sync", "--json"]);
        synced.assert_ok();
        assert_eq!(receipts(&m), 1);
    });

    let piped = machine(&sandbox, "receipt-stdin");
    let key = piped.create("stdin");
    piped.bead(["sync"]);
    let from_stdin = claiming_update(&key, "--description-file", "-");
    let crashed = crashing_after_push(&piped, &from_stdin)
        .stdin("stdin one")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let retry = piped.cmd(from_stdin).stdin("stdin two").run();
    retry.assert_ok();
    assert_eq!(piped.show(&key)["description"].as_str(), Some("stdin two"));

    let flagged = machine(&sandbox, "receipt-json");
    let key = flagged.create("json flag");
    flagged.bead(["sync"]);
    let crashed =
        crashing_after_push(&flagged, &["update", &key, "--claim", "--title", "once"]).run();
    let retry = flagged.run(claiming_update(&key, "--title", "once"));
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    retry.assert_ok();
    assert_eq!(count(&ops(&flagged, &key), "set"), 1);
}

#[test]
fn ascii_locale_cannot_turn_a_committed_create_into_failure() {
    let (_sandbox, machine) = crate::tracker("ascii");
    let run = |args: &[&str]| {
        let output = in_locale(machine.cmd(args), "C").run();
        output.assert_ok();
        assert!(!output.crashed(), "{}", output.stderr);
        output.stdout
    };
    run(&["create", "committed but failed"]);
    assert_eq!(titles(&machine), ["committed but failed"]);
    run(&["create", "café"]);
    let printed = run(&["list"]);
    assert!(printed.contains("café"), "{printed:?}");
}

#[test]
fn receipt_identity_includes_resolved_file_content() {
    let (sandbox, machine) = crate::tracker("receipt-file");
    let key = machine.create("receipt target");
    retry_changed_file(
        &machine,
        &key,
        &sandbox.root().join("description.txt"),
        || {},
    );
}

#[test]
fn an_unreadable_receipt_is_kept_and_reported() {
    use std::os::unix::fs::PermissionsExt as _;
    if beadroll_test_support::skipped_as_root("a mode-000 file is readable to root") {
        return;
    }
    let (_sandbox, owner) = crate::rust_only_tracker("unreadable");
    let key = owner.create("claimed once");
    let other = owner.create("claimed after");
    owner.bead(["sync"]);
    let claim = ["claim", key.as_str(), "--json"];
    let crashed = owner
        .cmd(claim)
        .failpoints("ownership.after-publish-ok=exit(99)")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let receipt = pending_receipts(&owner).pop().expect("the claim's receipt");
    let mode = |m: u32| std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(m));
    mode(0o000).expect("an unreadable receipt");
    let refused = owner.run(["claim", other.as_str(), "--json"]);
    mode(0o600).expect("the receipt readable again");
    assert_eq!(
        beadroll_test_support::code(&refused),
        "IO",
        "{}",
        refused.stderr
    );
    assert!(receipt.exists(), "the unreadable receipt was deleted");
    let retry = owner.run(claim);
    retry.assert_ok();
    assert_eq!(
        count(&ops(&owner, &key), "claim"),
        1,
        "the retry was not recognised"
    );
}

#[test]
fn corrupt_accepted_attempt_is_unresolved_and_not_retryable() {
    let (_sandbox, a) = crate::rust_only_tracker("a");

    let key = a.create("Attempt target");
    a.bead(["sync"]);
    let claim = ["claim", &key, "--json"];
    let receipt = plant_accepted_attempt(&a, &claim, |_| json!({}));

    let broken = a.run(claim);
    assert_eq!(broken.returncode(), 1, "{}", broken.stdout);
    assert_eq!(code(&broken), "UNRESOLVED");
    assert!(
        receipt.exists(),
        "an unresolved attempt must keep its receipt"
    );
    let err_json = parse_json(&broken.stderr).unwrap();
    assert_eq!(
        err_json["error"]["retryable"],
        Json::Bool(false),
        "corrupt accepted attempt must not be marked retryable: {err_json:?}"
    );
    assert!(
        err_json["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("will not repair it")),
        "corrupt accepted attempt must not prescribe bead sync retry: {err_json:?}"
    );
}

#[test]
fn claim_next_retry_with_context_or_fields_recognizes_accepted_claim() {
    let (_sandbox, a) = crate::tracker("a");
    let first = a.create_with("First ready", &["-p", "0"]);
    let _second = a.create_with("Second ready", &["-p", "1"]);
    a.bead(["sync"]);

    crash_after_push(&a, &["claim", "--next", "--json"]);

    let retried = a
        .bead(["claim", "--next", "--context", "--fields", "issue"])
        .unwrap();
    assert_eq!(
        retried["issue"]["id"].as_str(),
        Some(first.as_str()),
        "retry with output flags must recognize the accepted claim: {retried:?}"
    );
    let claims = a.bead(["claims"]).unwrap();
    let held = claims["claims"].as_array().unwrap();
    assert_eq!(
        held.len(),
        1,
        "output flags on retry must not claim a second issue: {held:?}"
    );
    assert_eq!(held[0]["id"].as_str(), Some(first.as_str()));
}
