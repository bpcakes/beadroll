use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_test_support::{Machine, Run, Sandbox, code, json_id, parse_json};

use super::{PublishedThree, durable_inputs, json, published_three};
use crate::fixtures::read_json;

struct MaximumCount {
    machine: Machine,
    files: PublishedThree,
    key: String,
    edited: String,
    sandbox: Sandbox,
}

fn maximum_count() -> MaximumCount {
    let (sandbox, machine) = crate::fresh_rust_machine("r");
    let files = published_three(&machine);
    let key = json_id(&json(&machine, &["list"])["issues"][0]);
    let edited = files.write_count(&format!("\"{}\"", 3 - i128::MAX));
    let listed = machine.run(["list", "--json"]);
    listed.assert_ok();
    assert!(
        listed
            .stdout
            .contains(&format!("\"unpublished\": {}", i128::MAX))
    );
    MaximumCount {
        machine,
        files,
        key,
        edited,
        sandbox,
    }
}

impl MaximumCount {
    fn extra_import(&self) -> PathBuf {
        let path = self.sandbox.root().join("extra.jsonl");
        std::fs::write(&path, "{\"id\":\"ex-imported\",\"title\":\"imported\"}\n").unwrap();
        path
    }

    fn assert_published(&self, path: &Path, bytes: &[u8]) {
        let relative = path
            .strip_prefix(self.machine.store())
            .unwrap()
            .to_str()
            .unwrap();
        let object = format!("refs/beads/journal:{relative}");
        assert_eq!(self.sandbox.origin_git(["show", &object]).as_bytes(), bytes);
    }

    fn events(&self) -> Vec<(PathBuf, Vec<u8>)> {
        durable_inputs(&self.machine.store().join("events"))
    }

    fn assert_unchanged(&self, after: &[(PathBuf, Vec<u8>)]) {
        let saved = read_json(&self.files.meta);
        assert_eq!(
            saved["published"],
            parse_json(&self.edited).unwrap()["published"]
        );
        let refused = self.machine.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO");
        assert_eq!(self.events(), after);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteCase {
    Comment,
    Update,
    SilentCreate,
    HumanComment,
    Init,
    Claim,
}

use WriteCase::{Claim, Comment, HumanComment, Init, SilentCreate, Update};

fn assert_one_comment(machine: &Machine, key: &str) {
    let shown = json(machine, &["show", key]);
    let comments = shown[0]["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["text"].as_str(), Some("once"));
}

#[test]
fn a_committed_write_keeps_its_result_when_the_unpublished_count_overflows() {
    for shape in [Comment, Update, SilentCreate, HumanComment, Init] {
        let counts = maximum_count();
        let r = &counts.machine;
        let path = r.store().join(&counts.files.segment);
        let before = std::fs::read_to_string(&path).unwrap();
        let import = counts.extra_import();
        let mut args = write_args(shape, &counts.key, &import);
        args.push("--offline");
        if shape != HumanComment {
            args.push("--json");
        }
        let written = r.run(args);
        if shape == HumanComment {
            written.assert_ok();
            assert!(written.stdout.contains("Comment added"));
            assert!(
                written
                    .stderr
                    .starts_with("Warning: write recorded locally;")
            );
        } else {
            check_recorded_write(shape, &written, &counts.key);
        }
        assert!(written.stderr.contains("repair it, or run"));
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&before));
        assert_eq!(
            after.lines().count(),
            before.lines().count() + 1,
            "{shape:?}"
        );
        let refused = r.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        counts.files.restore();
        if matches!(shape, Comment | HumanComment) {
            assert_one_comment(r, &counts.key);
        }
    }
}

fn write_args<'a>(shape: WriteCase, key: &'a str, import: &'a Path) -> Vec<&'a str> {
    match shape {
        Update => vec!["update", key, "--title", "after"],
        SilentCreate => vec!["create", "third", "--silent"],
        Init => vec![
            "init",
            "--remote",
            "origin",
            "--import",
            import.to_str().unwrap(),
        ],
        Claim => vec!["claim", key],
        HumanComment | Comment => vec!["comments", "add", key, "once"],
    }
}

#[track_caller]
fn check_recorded_write(shape: WriteCase, written: &Run, key: &str) -> Value {
    assert_eq!(written.returncode(), 0, "{shape:?}: {}", written.stderr);
    let warning = parse_json(&written.stderr).unwrap();
    assert_eq!(warning["warning"]["code"].as_str(), Some("IO"));
    assert!(
        warning["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("write recorded locally;")
    );
    let result = parse_json(&written.stdout).unwrap();
    match shape {
        Update => assert_eq!(result[0]["title"].as_str(), Some("after")),
        SilentCreate => assert!(result["id"].as_str().unwrap().starts_with("ex-")),
        Init => assert_eq!(result["imported"].as_i64(), Some(1)),
        Claim => assert_eq!(result[0]["id"].as_str(), Some(key)),
        HumanComment | Comment => assert_eq!(result["text"].as_str(), Some("once")),
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recovery {
    RetryRound,
    Restart,
}

#[test]
fn a_published_write_keeps_its_result_when_saving_counts_fails() {
    for shape in [Comment, Init, Claim] {
        let counts = maximum_count();
        let before = counts.events();
        let import = counts.extra_import();
        let mut args = write_args(shape, &counts.key, &import);
        let fault = if shape == Init {
            "atomic-write:meta.json@nth(2)=errno(ENOSPC)"
        } else {
            "atomic-write:meta.json=errno(ENOSPC)"
        };
        args.push("--json");
        let written = counts.machine.cmd(args).env("BEAD_FAILPOINTS", fault).run();
        check_recorded_write(shape, &written, &counts.key);
        let after = counts.events();
        assert_ne!(after, before, "{shape:?}");
        for (path, bytes) in &after {
            counts.assert_published(path, bytes);
        }
        counts.assert_unchanged(&after);
        counts.files.restore();
        if shape == Comment {
            assert_one_comment(&counts.machine, &counts.key);
        }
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
    let counts = maximum_count();
    let before = counts.events();
    let args = ["claim", counts.key.as_str(), "--json"];
    let fault = if restart == Recovery::Restart {
        let stopped = counts
            .machine
            .cmd(args)
            .env("BEAD_FAILPOINTS", "ownership.after-publish-ok=exit(97)")
            .run();
        assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);
        "ownership.before-transaction=exit(96);atomic-write:meta.json=errno(ENOSPC)"
    } else {
        "push.reply=fail-reply;ownership.after-publish-ok=exit(95);atomic-write:meta.json=errno(ENOSPC);backoff@always=skip"
    };
    let recovered = counts.machine.cmd(args).env("BEAD_FAILPOINTS", fault).run();
    let result = check_recorded_write(Claim, &recovered, &counts.key);
    assert_eq!(result[0]["claim"]["generation"].as_i64(), Some(1));
    assert_eq!(result[0]["claim"]["mode"].as_str(), Some("online"));
    let after = counts.events();
    let added: Vec<_> = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .collect();
    assert_eq!(added.len(), 1, "one accepted attempt, never a duplicate");
    let (path, bytes) = added[0];
    let text = std::str::from_utf8(bytes).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert_eq!(parse_json(text).unwrap()["op"].as_str(), Some("claim"));
    counts.assert_published(path, bytes);
    counts.assert_unchanged(&after);
}
