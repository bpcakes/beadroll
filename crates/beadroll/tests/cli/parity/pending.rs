use beadroll_test_support::events::claim_data;
use beadroll_test_support::{Machine, code, descendants, parse_json, skipped_as_root};

mod publication;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::json::{Format, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_core::replay::replay;
use beadroll_store::{
    FileMode, Workspace, find_workspace, load_journal, write_atomic, write_attempt_file,
};
use beadroll_sync::{Link, PublishMode, PushOutcome, Tx, locked};

use super::json;
use crate::commands::fixtures::machine_settings;
use crate::fixtures::{crash_after_push, crash_before_push, pending_attempts, pending_receipts};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingSetup {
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
    SettledState {
        pending_json: pending_attempts(machine).len(),
        pending_command: pending_receipts(machine).len(),
        claimed: machine.show(key).get("claim").is_some(),
    }
}

#[track_caller]
fn assert_settlement(machine: &Machine, key: &str, setup: PendingSetup) {
    let before = SettledState {
        pending_json: 1,
        pending_command: 1,
        claimed: false,
    };
    assert_eq!(settled(machine, key), before, "{setup:?}, before sync");
    json(machine, &["sync"]);
    let expected = match setup {
        PendingSetup::Published => SettledState {
            pending_json: 0,
            pending_command: 1,
            claimed: true,
        },
        PendingSetup::Local => SettledState {
            pending_json: 0,
            pending_command: 0,
            claimed: false,
        },
    };
    assert_eq!(settled(machine, key), expected, "{setup:?}, after sync");
}

#[test]
fn this_build_settles_the_selected_writers_stopped_claims() {
    for setup in [PendingSetup::Published, PendingSetup::Local] {
        let (_sandbox, m) = crate::tracker("m");
        let key = m.create("x");
        m.bead(["sync"]);
        let claim = ["claim", &key];
        match setup {
            PendingSetup::Published => crash_after_push(&m, &claim),
            PendingSetup::Local => crash_before_push(m.cmd(claim)),
        }
        let reader = m.with_bead(beadroll_test_support::built_bead());
        assert_settlement(&reader, &key, setup);
    }
}

fn leave_pending(ws: &Workspace, actor: &Value, issue: &str, publish: PendingSetup) {
    let remote = ws.endpoint(None).unwrap().unwrap();
    let mut link = Link::new(ws, &remote).unwrap();
    locked(ws, || -> Result<(), beadroll_sync::Error> {
        let tip = link.fetch()?;
        link.merge(tip.as_ref())?;
        let mut tx = Tx::new(ws, &beadroll_store::Actor::writable(actor.clone()))?;
        let data = claim_data("online", 1);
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
                tip.as_ref(),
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
fn the_selected_reader_settles_claims_left_in_process_by_this_build() {
    for setup in [PendingSetup::Published, PendingSetup::Local] {
        let (sandbox, r) = crate::rust_only_tracker("r");
        let x = r.create("x");
        r.bead(["sync"]);
        let settings = machine_settings(&r);
        let ws = find_workspace(&settings).unwrap();
        let st = replay(load_journal(&ws).unwrap()).unwrap();
        let uid = st.resolve(&x).unwrap().uid().to_string();
        let actor = beadroll_test_support::json!({"agent": "codex", "thread": "r-thread-0001"});
        leave_pending(&ws, &actor, &uid, setup);
        let reader = r.with_bead(sandbox.bead());
        assert_settlement(&reader, &x, setup);
    }
}

#[test]
fn an_unremovable_invalid_pending_file_is_an_io_error() {
    if skipped_as_root("root removes a file from a read-only directory") {
        return;
    }
    let (_sandbox, r) = crate::fresh_machine("r");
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
    synced.assert_exit(1).assert_error_code("IO");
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
    meta: PathBuf,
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

impl PublishedThree {
    fn write_count(&self, count: &str) -> String {
        let entry = format!("\"{}\": {count}", self.segment);
        let edited = self.original.replacen(&self.published, &entry, 1);
        std::fs::write(&self.meta, &edited).unwrap();
        edited
    }

    fn restore(&self) {
        std::fs::write(&self.meta, &self.original).unwrap();
    }
}

#[test]
fn unpublished_counts_handle_metadata_json_shapes() {
    let (_sandbox, r) = crate::fresh_machine("r");
    let files = published_three(&r);
    for (count, unpublished) in COUNTS {
        files.write_count(count);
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
    let (_sandbox, r) = crate::fresh_rust_machine("r");
    let files = published_three(&r);
    for count in [
        "\"x\"",
        "\" 1_0 \"",
        "-99999999999999999999999999999999999999999999",
    ] {
        files.write_count(count);
        let refused = r.run(["list", "--json"]);
        assert_eq!(code(&refused), "IO", "{count}: {}", refused.stderr);
        let wanted = format!("the published count of {} is not a number", files.segment);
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
        let (_sandbox, r) = crate::fresh_rust_machine("r");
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

fn durable_inputs(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = descendants(dir)
        .into_iter()
        .filter(|path| !path.is_dir())
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    files.sort();
    files
}
