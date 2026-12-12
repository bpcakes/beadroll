use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_test_support::{Machine, Sandbox, code, parse_json};

use super::{MaximumCount, durable_inputs, extra_import, json, maximum_count};

fn assert_count_warning(stderr: &str) {
    let warning = parse_json(stderr).unwrap();
    assert_eq!(warning["warning"]["code"].as_str(), Some("IO"));
    assert!(
        warning["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("write recorded locally;")
    );
}

fn assert_published(sandbox: &Sandbox, machine: &Machine, path: &Path, bytes: &[u8]) {
    let relative = path
        .strip_prefix(machine.store())
        .unwrap()
        .to_str()
        .unwrap();
    let object = format!("refs/beads/journal:{relative}");
    assert_eq!(sandbox.origin_git(["show", &object]).as_bytes(), bytes);
}

impl MaximumCount {
    fn assert_unchanged(&self, machine: &Machine, after: &[(PathBuf, Vec<u8>)]) {
        let saved = parse_json(&std::fs::read_to_string(&self.files.meta).unwrap()).unwrap();
        assert_eq!(
            saved["published"],
            parse_json(&self.edited).unwrap()["published"]
        );
        let refused = machine.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO");
        assert_eq!(durable_inputs(&machine.store().join("events")), after);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recovery {
    RetryRound,
    Restart,
}

#[test]
fn a_published_write_keeps_its_result_when_saving_counts_fails() {
    for command in ["comment", "init", "claim"] {
        let sandbox = crate::sandbox();
        let r = crate::rust_only(&sandbox, "r");
        let counts = maximum_count(&r);
        let key = &counts.key;
        let before = durable_inputs(&r.store().join("events"));
        let import = extra_import(&sandbox);
        let (mut args, fault) = match command {
            "init" => (
                vec![
                    "init",
                    "--remote",
                    "origin",
                    "--import",
                    import.to_str().unwrap(),
                ],
                "atomic-write:meta.json@nth(2)=errno(ENOSPC)",
            ),
            "claim" => (vec!["claim", key], "atomic-write:meta.json=errno(ENOSPC)"),
            _ => (
                vec!["comments", "add", key, "once"],
                "atomic-write:meta.json=errno(ENOSPC)",
            ),
        };
        args.push("--json");
        let written = r.cmd(args).env("BEAD_FAILPOINTS", fault).run();
        assert_eq!(written.returncode(), 0, "{command}: {}", written.stderr);
        let result = parse_json(&written.stdout).unwrap();
        assert_result(command, &result, key);
        assert_count_warning(&written.stderr);
        let after = durable_inputs(&r.store().join("events"));
        assert_ne!(after, before, "{command}");
        for (path, bytes) in &after {
            assert_published(&sandbox, &r, path, bytes);
        }
        counts.assert_unchanged(&r, &after);
        counts.files.restore();
        if command == "comment" {
            let shown = json(&r, &["show", key]);
            assert_eq!(shown[0]["comments"].as_array().unwrap().len(), 1);
        }
    }
}

fn assert_result(command: &str, result: &Value, key: &str) {
    match command {
        "init" => assert_eq!(result["imported"].as_i64(), Some(1)),
        "claim" => assert_eq!(result[0]["id"].as_str(), Some(key)),
        _ => assert_eq!(result["text"].as_str(), Some("once")),
    }
}

#[test]
fn a_claim_recovered_after_a_lost_reply_keeps_its_result() {
    recovered_claim_keeps_result(Recovery::RetryRound);
}

#[test]
fn an_earlier_invocations_accepted_receipt_keeps_its_result() {
    recovered_claim_keeps_result(Recovery::Restart);
}

fn recovered_claim_keeps_result(restart: Recovery) {
    let sandbox = crate::sandbox();
    let r = crate::rust_only(&sandbox, "r");
    let counts = maximum_count(&r);
    let key = &counts.key;
    let before = durable_inputs(&r.store().join("events"));
    let args = ["claim", key.as_str(), "--json"];
    let fault = if restart == Recovery::Restart {
        let stopped = r
            .cmd(args)
            .env("BEAD_FAILPOINTS", "ownership.after-publish-ok=exit(97)")
            .run();
        assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);
        "ownership.before-transaction=exit(96);atomic-write:meta.json=errno(ENOSPC)"
    } else {
        "push.reply=fail-reply;ownership.after-publish-ok=exit(95);atomic-write:meta.json=errno(ENOSPC);backoff@always=skip"
    };
    let recovered = r.cmd(args).env("BEAD_FAILPOINTS", fault).run();
    assert_eq!(recovered.returncode(), 0, "{}", recovered.stderr);
    let result = parse_json(&recovered.stdout).unwrap();
    assert_result("claim", &result, key);
    assert_eq!(result[0]["claim"]["generation"].as_i64(), Some(1));
    assert_eq!(result[0]["claim"]["mode"].as_str(), Some("online"));
    assert_count_warning(&recovered.stderr);
    let after = durable_inputs(&r.store().join("events"));
    let added: Vec<_> = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .collect();
    assert_eq!(added.len(), 1, "one accepted attempt, never a duplicate");
    let (path, bytes) = added[0];
    let text = std::str::from_utf8(bytes).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert_eq!(parse_json(text).unwrap()["op"].as_str(), Some("claim"));
    assert_published(&sandbox, &r, path, bytes);
    counts.assert_unchanged(&r, &after);
}
