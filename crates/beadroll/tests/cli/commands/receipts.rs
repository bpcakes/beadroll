use beadroll_test_support::{Json, code, parse_json, printed_id};

use super::fixtures::{count, create, machine, ops, rust_machine, workspace_dir};
use crate::fixtures::{crashing_after_push, pending_receipts};

fn receipts(machine: &beadroll_test_support::Machine) -> usize {
    pending_receipts(machine).len()
}

#[test]
fn failed_command_does_not_forget_an_accepted_retry() {
    let sandbox = crate::sandbox();
    let owner = machine(&sandbox, "f01");
    let key = printed_id(owner.bead(["create", "close once"]));
    owner.bead(["sync"]);
    let close = ["update", &key, "--claim", "--status", "closed", "--json"];
    let crashed = crashing_after_push(&owner, &close).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let missed = owner.run(["claim", "missing-id", "--json"]);
    assert_ne!(missed.returncode(), 0, "{}", missed.stdout);
    assert_eq!(receipts(&owner), 1);
    let retry = owner.run(close);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(count(&ops(&owner, &key), "close"), 1);

    let parent = machine(&sandbox, "f01-parent");
    let first = printed_id(parent.bead(["create", "first"]));
    let second = printed_id(parent.bead(["create", "second"]));
    let child = printed_id(parent.bead(["create", "child", "--parent", &first]));
    parent.bead(["sync"]);
    let move_child = ["update", &child, "--claim", "--parent", &second, "--json"];
    let crashed = crashing_after_push(&parent, &move_child).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let missed = parent.run(["claim", "missing-id", "--json"]);
    assert_ne!(missed.returncode(), 0, "{}", missed.stdout);
    let retry = parent.run(move_child);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(
        parent.show(&child).get("parent").and_then(|p| p.as_str()),
        Some(second.as_str())
    );
    assert_eq!(count(&ops(&parent, &child), "dep_remove"), 1);
}

#[test]
fn locale_retry_keeps_the_accepted_description() {
    let sandbox = crate::sandbox();
    let body = sandbox.root().join("cafe.txt");
    std::fs::write(&body, "café body\n".as_bytes()).unwrap();
    let body = body.to_str().unwrap();
    let latin = machine(&sandbox, "f02-latin");
    let key = printed_id(latin.bead(["create", "locale"]));
    latin.bead(["sync"]);
    let describe = [
        "update",
        &key,
        "--claim",
        "--description-file",
        body,
        "--json",
    ];
    let crashed = crashing_after_push(&latin, &describe).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let retry = latin
        .cmd(describe)
        .env("LC_ALL", "en_US.ISO8859-1")
        .env("LANG", "en_US.ISO8859-1")
        .env("PYTHONUTF8", "0")
        .env("PYTHONCOERCECLOCALE", "0")
        .run();
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(
        latin.show(&key).get("description").and_then(|d| d.as_str()),
        Some("café body\n")
    );
    assert_eq!(count(&ops(&latin, &key), "set"), 1);

    let sea = machine(&sandbox, "f02-c");
    let key = printed_id(sea.bead(["create", "locale c"]));
    sea.bead(["sync"]);
    let describe = [
        "update",
        &key,
        "--claim",
        "--description-file",
        body,
        "--json",
    ];
    let crashed = crashing_after_push(&sea, &describe).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let retry = sea
        .cmd(describe)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("PYTHONUTF8", "0")
        .env("PYTHONCOERCECLOCALE", "0")
        .run();
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert!(!retry.crashed(), "{}", retry.stderr);
    assert_eq!(
        sea.show(&key).get("description").and_then(|d| d.as_str()),
        Some("café body\n")
    );
    assert_eq!(count(&ops(&sea, &key), "set"), 1);
}

#[test]
fn receipt_identity_holds_for_actor_sync_stdin_and_json() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "receipt-ok");
    let key = printed_id(m.bead(["create", "receipt"]));
    m.bead(["sync"]);
    let body = sandbox.root().join("body.txt");
    std::fs::write(&body, "first body").unwrap();
    let path = body.to_str().unwrap();
    let describe = [
        "update",
        &key,
        "--claim",
        "--description-file",
        path,
        "--json",
    ];
    let crashed = crashing_after_push(&m, &describe).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let other = m
        .cmd(["claim", "missing-id", "--json"])
        .thread("other-thread")
        .run();
    assert_ne!(other.returncode(), 0, "{}", other.stdout);
    assert_eq!(receipts(&m), 1);
    let synced = m.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    assert_eq!(receipts(&m), 1);
    std::fs::write(&body, "second body").unwrap();
    let retry = m.run(describe);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(m.show(&key)["description"].as_str(), Some("second body"));

    let piped = machine(&sandbox, "receipt-stdin");
    let key = printed_id(piped.bead(["create", "stdin"]));
    piped.bead(["sync"]);
    let from_stdin = [
        "update",
        &key,
        "--claim",
        "--description-file",
        "-",
        "--json",
    ];
    let crashed = crashing_after_push(&piped, &from_stdin)
        .stdin("stdin one")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let retry = piped.cmd(from_stdin).stdin("stdin two").run();
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(piped.show(&key)["description"].as_str(), Some("stdin two"));

    let flagged = machine(&sandbox, "receipt-json");
    let key = printed_id(flagged.bead(["create", "json flag"]));
    flagged.bead(["sync"]);
    let crashed =
        crashing_after_push(&flagged, &["update", &key, "--claim", "--title", "once"]).run();
    let retry = flagged.run(["update", &key, "--claim", "--title", "once", "--json"]);
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(count(&ops(&flagged, &key), "set"), 1);
}

#[test]
fn ascii_locale_cannot_turn_a_committed_create_into_failure() {
    let sandbox = crate::sandbox();
    let machine = machine(&sandbox, "e12-ascii");
    let result = machine
        .cmd(["create", "committed but failed"])
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("PYTHONUTF8", "0")
        .env("PYTHONCOERCECLOCALE", "0")
        .run();
    assert_eq!(result.returncode(), 0, "{}", result.stderr);
    assert!(!result.crashed(), "{}", result.stderr);
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    let issues = listed["issues"].as_array().expect("issues");
    let titles: Vec<Option<&str>> = issues.iter().map(|i| i["title"].as_str()).collect();
    assert_eq!(titles, [Some("committed but failed")]);
    let accented = machine
        .cmd(["create", "café"])
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .run();
    assert_eq!(accented.returncode(), 0, "{}", accented.stderr);
    let printed = machine
        .cmd(["list"])
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .run();
    assert!(printed.stdout.contains("café"), "{:?}", printed.stdout);
}

#[test]
fn receipt_identity_includes_resolved_file_content() {
    let sandbox = crate::sandbox();
    let machine = machine(&sandbox, "e13-receipt-file");
    let key = printed_id(machine.bead(["create", "receipt target"]));
    machine.bead(["sync"]);
    let body = sandbox.root().join("description.txt");
    let file = body.display().to_string();
    std::fs::write(&body, "first body").unwrap();
    let update = [
        "update",
        &key,
        "--claim",
        "--description-file",
        &file,
        "--json",
    ];
    let first = crashing_after_push(&machine, &update).run();
    assert_eq!(first.returncode(), 99, "{}", first.stderr);
    std::fs::write(&body, "second body").unwrap();
    let retry = machine.run(update);
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(
        machine.show(&key)["description"].as_str(),
        Some("second body")
    );
}

#[test]
fn an_unreadable_receipt_is_kept_and_reported() {
    use std::os::unix::fs::PermissionsExt as _;
    if beadroll_test_support::skipped_as_root("a mode-000 file is readable to root") {
        return;
    }
    let sandbox = crate::sandbox();
    let owner = crate::rust_only(&sandbox, "unreadable");
    owner.bead(["init", "--prefix", "ex"]);
    let key = printed_id(owner.bead(["create", "claimed once"]));
    let other = printed_id(owner.bead(["create", "claimed after"]));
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
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
    assert_eq!(
        count(&ops(&owner, &key), "claim"),
        1,
        "the retry was not recognised"
    );
}

#[test]
fn claim_next_retry_with_context_or_fields_recognizes_accepted_claim() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let first = create(&a, &["First ready", "-p", "0"]);
    let _second = create(&a, &["Second ready", "-p", "1"]);
    a.bead(["sync"]);

    let crashed = crashing_after_push(&a, &["claim", "--next", "--json"]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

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

#[test]
fn corrupt_accepted_attempt_is_unresolved_and_not_retryable() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");

    let key = create(&a, &["Attempt target"]);
    a.bead(["sync"]);
    let claim = ["claim", &key, "--json"];
    let crashed = a
        .cmd(claim)
        .failpoints("ownership.before-publish=exit(98)")
        .run();
    assert_eq!(crashed.returncode(), 98, "{}", crashed.stderr);

    let ws_a = workspace_dir(&a);
    let info_a = a.bead(["info"]).unwrap();
    let machine_a = info_a["machine"].as_str().unwrap();
    let pending_dir = ws_a.join("pending");
    let receipt = std::fs::read_dir(&pending_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().and_then(|e| e.to_str()) == Some("command"))
        .expect("pending receipt exists");
    let attempt_id = receipt.file_stem().unwrap().to_str().unwrap().to_owned();
    let _ = std::fs::remove_file(pending_dir.join(format!("{attempt_id}.json")));
    let claims_dir = ws_a.join("events").join(machine_a).join("claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    std::fs::write(claims_dir.join(format!("{attempt_id}.json")), "{}\n").unwrap();

    let broken = a.run(claim);
    assert_eq!(broken.returncode(), 1, "{}", broken.stdout);
    assert_eq!(code(&broken), "UNRESOLVED");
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
