use beadroll_test_support::{Machine, code, json_id, parse_json, skipped_as_root};

mod publication;

use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::json::{Format, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_core::replay::replay;
use beadroll_store::{
    FileMode, Workspace, find_workspace, load_journal, write_atomic, write_attempt_file,
};
use beadroll_sync::{Link, PublishMode, PushOutcome, Tx, locked};

use super::json;
use crate::commands::fixtures::machine_settings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingSetup {
    Local,
    Published,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SettledState {
    pending_json: usize,
    pending_command: usize,
    claimed: bool,
}

fn settled(machine: &Machine, key: &str) -> SettledState {
    let pending = machine.store().join("pending");
    let names: Vec<String> = std::fs::read_dir(&pending)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let count = |suffix: &str| names.iter().filter(|n| n.ends_with(suffix)).count();
    let shown = json(machine, &["show", key]);
    SettledState {
        pending_json: count(".json"),
        pending_command: count(".command"),
        claimed: shown[0].get("claim").is_some(),
    }
}

#[test]
fn pending_attempts_a_stopped_claim_left_are_settled_by_sync() {
    let cases = [
        (
            "BEAD_TEST_CRASH_AFTER_PUSH",
            99,
            SettledState {
                pending_json: 0,
                pending_command: 1,
                claimed: true,
            },
        ),
        (
            "BEAD_TEST_CRASH_BEFORE_PUSH",
            98,
            SettledState {
                pending_json: 0,
                pending_command: 0,
                claimed: false,
            },
        ),
    ];
    for (hook, status, expected) in cases {
        let sandbox = crate::sandbox();
        let m = Machine::new(&sandbox, "m");
        json(&m, &["init", "--prefix", "ex"]);
        let x = json_id(&json(&m, &["create", "x"]));
        json(&m, &["sync"]);
        let stopped = m.cmd(["claim", &x]).env(hook, "1").run();
        assert_eq!(stopped.returncode(), status, "{hook}: {}", stopped.stderr);
        assert_eq!(
            settled(&m, &x),
            SettledState {
                pending_json: 1,
                pending_command: 1,
                claimed: false,
            },
            "{hook}: before settling"
        );
        json(&m, &["sync"]);
        assert_eq!(settled(&m, &x), expected, "{hook}, settled");
    }
}

fn leave_pending(ws: &Workspace, actor: &Value, issue: &str, publish: PendingSetup) {
    let remote = ws.endpoint(None).unwrap().unwrap();
    let mut link = Link::new(ws, &remote).unwrap();
    locked(ws, || -> Result<(), beadroll_sync::Error> {
        let tip = link.fetch()?;
        link.merge(tip.as_deref())?;
        let mut tx = Tx::new(ws, &beadroll_store::Actor::writable(actor.clone()))?;
        let mut data = Object::new();
        data.insert("mode".into(), Value::from("online"));
        data.insert("generation".into(), Value::from(1));
        let issue = beadroll_core::id::EventId::parse(issue).unwrap();
        let first = tx.emit(OpName::Claim, Some(issue), data, None)?;
        let folder = ws.dir.join("pending");
        let receipt = format!(
            "{{\"actor\": {}, \"args\": {{\"command\": \"claim\"}}, \"request\": null}}",
            write(actor, Format::SORTED_ASCII).unwrap()
        );
        write_atomic(
            &folder.join(format!("{first}.command")),
            receipt.as_bytes(),
            FileMode::Private,
            &ws.settings.failpoints,
        )?;
        write_attempt_file(
            ws,
            &folder.join(format!("{first}.json")),
            tx.ownership().payload()?.events(),
        )?;
        if publish == PendingSetup::Published {
            let outcome = link.publish(
                tip.as_deref(),
                "claim",
                Some(tx.ownership().payload()?),
                PublishMode::IfChanged,
            )?;
            assert_eq!(outcome, PushOutcome::Ok);
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn pending_attempts_left_in_process_are_settled_by_sync() {
    for (publish, expected) in [
        (
            true,
            SettledState {
                pending_json: 0,
                pending_command: 1,
                claimed: true,
            },
        ),
        (
            false,
            SettledState {
                pending_json: 0,
                pending_command: 0,
                claimed: false,
            },
        ),
    ] {
        let sandbox = crate::sandbox();
        let r = crate::rust_only(&sandbox, "r");
        json(&r, &["init", "--prefix", "ex"]);
        let x = json_id(&json(&r, &["create", "x"]));
        json(&r, &["sync"]);
        let settings = machine_settings(&r);
        let ws = find_workspace(&settings).unwrap();
        let st = replay(load_journal(&ws).unwrap()).unwrap();
        let uid = st.resolve(&x).unwrap().uid().to_string();
        let actor = beadroll_test_support::json!({"agent": "codex", "thread": "r-thread-0001"});
        leave_pending(
            &ws,
            &actor,
            &uid,
            if publish {
                PendingSetup::Published
            } else {
                PendingSetup::Local
            },
        );
        assert_eq!(
            settled(&r, &x),
            SettledState {
                pending_json: 1,
                pending_command: 1,
                claimed: false,
            },
            "before settling"
        );
        json(&r, &["sync"]);
        assert_eq!(settled(&r, &x), expected, "published={publish}, settled");
    }
}

#[test]
fn an_unremovable_invalid_pending_file_is_an_io_error() {
    if skipped_as_root("root removes a file from a read-only directory") {
        return;
    }
    let sandbox = crate::sandbox();
    let r = Machine::new(&sandbox, "r");
    json(&r, &["init", "--prefix", "ex"]);
    json(&r, &["sync"]);
    let pending = r.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let junk = pending.join("0190aaaa-0000-7000-8000-000000000001.json");
    std::fs::write(&junk, "not an attempt\n").unwrap();
    let mode = |bits: u32| {
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    mode(0o500);
    let synced = r.run(["sync", "--json"]);
    mode(0o700);
    assert_eq!(synced.returncode(), 1, "{}", synced.stdout);
    assert_eq!(code(&synced), "IO", "{}", synced.stderr);
    let error = parse_json(&synced.stderr).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("0190aaaa-0000-7000-8000-000000000001.json"),
        "{message}"
    );
    assert!(junk.exists(), "the file stays until it can be removed");
}

const COUNTS: [(&str, Option<&str>); 10] = [
    ("-9223372036854775808", Some("9223372036854775811")),
    (
        "-999999999999999999999999999999",
        Some("1000000000000000019884624838659"),
    ),
    ("1e20", None),
    ("-2.5", Some("5")),
    ("\" 10 \"", None),
    ("true", Some("2")),
    ("null", Some("3")),
    ("1", Some("2")),
    ("0", Some("3")),
    ("[]", Some("3")),
];

struct PublishedThree {
    meta: std::path::PathBuf,
    original: String,
    segment: String,
    published: String,
}

fn published_three(machine: &Machine) -> PublishedThree {
    json(machine, &["init", "--prefix", "ex"]);
    json(machine, &["create", "one"]);
    json(machine, &["create", "two"]);
    let meta = machine.store().join("meta.json");
    let original = std::fs::read_to_string(&meta).unwrap();
    let journals = std::fs::read_dir(machine.store().join("events")).unwrap();
    let replica = journals.map(|entry| entry.unwrap().file_name()).next();
    let replica = replica.unwrap().to_str().unwrap().to_owned();
    let segment = format!("events/{replica}/000001.jsonl");
    let published = format!("\"{segment}\": 3");
    assert!(original.contains(&published), "{original}");
    PublishedThree {
        meta,
        original,
        segment,
        published,
    }
}

#[test]
fn unpublished_counts_handle_metadata_json_shapes() {
    let sandbox = crate::sandbox();
    let r = Machine::new(&sandbox, "r");
    let PublishedThree {
        meta,
        original,
        segment,
        published,
    } = published_three(&r);
    for (count, unpublished) in COUNTS {
        let edited = original.replacen(&published, &format!("\"{segment}\": {count}"), 1);
        std::fs::write(&meta, edited).unwrap();
        let listed = r.run(["list", "--json"]);
        assert_eq!(listed.returncode(), 0, "{count}: {}", listed.stderr);
        let said = listed.stdout.split("\"unpublished\": ").nth(1);
        let said = said.map(|rest| rest.trim_end_matches(['}', '\n', ' ']));
        assert_eq!(said, unpublished, "published count {count}");
        let human = r.run(["list"]);
        let tail = " events not yet published: bead sync";
        match unpublished {
            Some(n) => {
                let last = human.stdout.lines().last();
                assert_eq!(last, Some(format!("{n}{tail}").as_str()), "{count}");
            }
            None => assert!(!human.stdout.contains(tail), "{count}: {}", human.stdout),
        }
    }
}

#[test]
fn a_published_count_that_is_not_a_number_is_an_io_error() {
    let sandbox = crate::sandbox();
    let r = crate::rust_only(&sandbox, "r");
    let PublishedThree {
        meta,
        original,
        segment,
        published,
    } = published_three(&r);
    for count in [
        "\"x\"",
        "\" 1_0 \"",
        "-99999999999999999999999999999999999999999999",
    ] {
        let edited = original.replacen(&published, &format!("\"{segment}\": {count}"), 1);
        std::fs::write(&meta, edited).unwrap();
        let refused = r.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO", "{count}: {}", refused.stderr);
        let wanted = format!("the published count of {segment} is not a number");
        assert!(
            refused.stderr.contains(&wanted),
            "{count}: {}",
            refused.stderr
        );
        let quiet = "an error prints nothing on standard output";
        assert_eq!(refused.stdout, "", "{count}: {quiet}");
    }
}

#[test]
fn unpublished_count_arithmetic_overflow_is_an_unchanged_store_error() {
    for boundary in ["subtraction", "aggregate", "attempt"] {
        let sandbox = crate::sandbox();
        let r = crate::rust_only(&sandbox, "r");
        let PublishedThree {
            meta,
            original,
            segment,
            ..
        } = published_three(&r);
        let mut edited = parse_json(&original).unwrap().as_object().unwrap().clone();
        let mut counts = Object::new();
        let known = match boundary {
            "subtraction" => i128::MIN,
            "aggregate" => {
                let second = segment.replace("000001.jsonl", "000002.jsonl");
                std::fs::write(r.store().join(&second), b"").unwrap();
                counts.insert(second, Value::from((-i128::MAX / 2).to_string()));
                -i128::MAX / 2
            }
            "attempt" => {
                let listed = json(&r, &["list"]);
                let key = listed["issues"][0]["id"].as_str().unwrap();
                json(&r, &["claim", key]);
                assert!(
                    durable_inputs(&r.store().join("events"))
                        .iter()
                        .any(|(path, _)| path.parent().unwrap().file_name().unwrap() == "claims")
                );
                3 - i128::MAX
            }
            _ => unreachable!(),
        };
        counts.insert(segment, Value::from(known.to_string()));
        edited.insert("published".into(), Value::from(counts));
        let bytes = write(&Value::from(edited), Format::INDENTED).unwrap();
        std::fs::write(&meta, &bytes).unwrap();
        let events = durable_inputs(&r.store().join("events"));
        let refused = r.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO", "{boundary}: {}", refused.stderr);
        let what = if boundary == "attempt" {
            "attempt files"
        } else {
            "published counts"
        };
        assert!(
            refused.stderr.contains(&format!(
                "the {what} put the unpublished count beyond what bead counts"
            )),
            "{boundary}: {}",
            refused.stderr
        );
        assert_eq!(refused.stdout, "", "{boundary}");
        assert_eq!(std::fs::read_to_string(&meta).unwrap(), bytes, "{boundary}");
        assert_eq!(
            durable_inputs(&r.store().join("events")),
            events,
            "{boundary}"
        );
    }
}

#[test]
fn a_committed_write_keeps_its_result_when_the_unpublished_count_overflows() {
    for shape in ["object", "array", "silent", "human", "init"] {
        let sandbox = crate::sandbox();
        let r = crate::rust_only(&sandbox, "r");
        let PublishedThree {
            meta,
            original,
            segment,
            published,
        } = published_three(&r);
        let listed = json(&r, &["list"]);
        let key = json_id(&listed["issues"][0]);
        let edited = original.replacen(
            &published,
            &format!("\"{segment}\": \"{}\"", 3 - i128::MAX),
            1,
        );
        std::fs::write(&meta, &edited).unwrap();
        let listed = r.run(["list", "--json"]);
        assert_eq!(listed.returncode(), 0, "{}", listed.stderr);
        assert!(
            listed
                .stdout
                .contains(&format!("\"unpublished\": {}", i128::MAX))
        );
        let path = r.store().join(&segment);
        let before = std::fs::read_to_string(&path).unwrap();
        let import = sandbox.root().join("extra.jsonl");
        std::fs::write(&import, "{\"id\":\"ex-imported\",\"title\":\"imported\"}\n").unwrap();
        let mut args = match shape {
            "array" => vec!["update", &key, "--title", "after"],
            "silent" => vec!["create", "third", "--silent"],
            "init" => vec![
                "init",
                "--remote",
                "origin",
                "--import",
                import.to_str().unwrap(),
            ],
            _ => vec!["comments", "add", &key, "once"],
        };
        args.push("--offline");
        if shape != "human" {
            args.push("--json");
        }
        let written = r.run(args);
        assert_eq!(written.returncode(), 0, "{shape}: {}", written.stderr);
        assert_count_warning(shape, &written.stdout, &written.stderr);
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&before));
        assert_eq!(after.lines().count(), before.lines().count() + 1, "{shape}");
        let refused = r.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        std::fs::write(&meta, &original).unwrap();
        if matches!(shape, "object" | "human") {
            let shown = json(&r, &["show", &key]);
            let comments = shown[0]["comments"].as_array().unwrap();
            assert_eq!(comments.len(), 1);
            assert_eq!(comments[0]["text"].as_str(), Some("once"));
        }
    }
}

fn assert_count_warning(shape: &str, stdout: &str, stderr: &str) {
    if shape == "human" {
        assert!(stdout.contains("Comment added"));
        assert!(stderr.starts_with("Warning: write recorded locally;"));
    } else {
        let warning = parse_json(stderr).unwrap();
        assert_eq!(warning["warning"]["code"].as_str(), Some("IO"));
        assert!(
            warning["warning"]["message"]
                .as_str()
                .unwrap()
                .contains("write recorded locally;")
        );
        let result = parse_json(stdout).unwrap();
        match shape {
            "array" => assert_eq!(result[0]["title"].as_str(), Some("after")),
            "silent" => assert!(result["id"].as_str().unwrap().starts_with("ex-")),
            "init" => assert_eq!(result["imported"].as_i64(), Some(1)),
            _ => assert_eq!(result["text"].as_str(), Some("once")),
        }
    }
    assert!(stderr.contains("repair it, or run"));
}

fn durable_inputs(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(durable_inputs(&path));
        } else {
            let bytes = std::fs::read(&path).unwrap();
            files.push((path, bytes));
        }
    }
    files.sort();
    files
}
