use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::json::{Format, Object, write};
use beadroll_store::Settings;
use beadroll_test_support::{Json, Machine, Sandbox, json, parse_json};

pub(crate) fn machine(sandbox: &Sandbox, name: &str) -> Machine {
    let machine = Machine::new(sandbox, name);
    machine.bead(["init", "--prefix", "ex"]);
    machine
}

pub(crate) fn ok(machine: &Machine, args: &[&str]) -> String {
    let run = machine.run(args);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    run.stdout
}

pub(crate) fn ops(machine: &Machine, key: &str) -> Vec<String> {
    let log = machine.bead(["log", key, "--limit", "0"]).expect("a log");
    let events = log.as_array().expect("bead log prints a list");
    events
        .iter()
        .map(|event| event["op"].as_str().expect("an op").to_owned())
        .collect()
}

pub(crate) fn count(ops: &[String], op: &str) -> usize {
    ops.iter().filter(|each| *each == op).count()
}

pub(crate) fn metas(machine: &Machine) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(machine.home()) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.expect("a directory entry").path().join("meta.json"))
        .filter(|path| path.exists())
        .collect()
}

pub(crate) fn record_fields() -> Json {
    json!({
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
    })
}

pub(crate) fn record(key: &str, title: &str, more: Json) -> Json {
    let mut members = Object::new();
    members.insert("id".into(), Json::from(key));
    members.insert("title".into(), Json::from(title));
    for part in [record_fields(), more] {
        match part {
            Json::Object(part) => members.extend(*part),
            other => panic!("{other:?} is not an object"),
        }
    }
    Json::from(members)
}

pub(crate) fn linked_record(key: &str, more: Json, parents: &[&str], blocked_by: &[&str]) -> Json {
    let links = [("parent-child", parents), ("blocks", blocked_by)];
    let deps: Vec<Json> = links
        .into_iter()
        .flat_map(|(kind, targets)| {
            targets.iter().map(move |to| {
                json!({"issue_id": key, "depends_on_id": (*to), "type": kind,
                       "created_at": "2026-01-01T00:00:00Z", "created_by": "seed"})
            })
        })
        .collect();
    let mut made = record(key, key, more);
    if let Json::Object(members) = &mut made
        && !deps.is_empty()
    {
        members.insert("dependencies".into(), Json::Array(deps));
    }
    made
}

pub(crate) fn strict_json(text: &str) -> Json {
    parse_json(text).unwrap_or_else(|error| panic!("not strict JSON ({error}): {text:?}"))
}

pub(crate) fn record_text(head: Json, tail: Json) -> String {
    let mut members = Object::new();
    for part in [head, record_fields(), tail] {
        let Json::Object(part) = part else {
            panic!("members, not {part:?}");
        };
        members.extend(*part);
    }
    write(&Json::from(members), Format::ASCII).expect("a record")
}

pub(crate) const STAND_IN: char = '\u{E000}';

pub(crate) fn published_issue(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "root2-a");
    a.bead(["init", "--prefix", "re"]);
    let created = a.bead(["create", "root re-audit"]).expect("the issue");
    let key = created["id"].as_str().expect("an id").to_owned();
    a.bead(["sync"]);
    (a, key)
}

pub(crate) fn set_stamps(machine: &Machine, key: &str) -> Vec<i64> {
    let log = machine.bead(["log", key, "--limit", "0"]).expect("a log");
    let rows = log.as_array().expect("bead log prints a list");
    let sets = rows.iter().filter(|row| row["op"].as_str() == Some("set"));
    sets.map(|row| {
        let id = row["event"].as_str().expect("an event id").replace('-', "");
        i64::from_str_radix(&id[..12], 16).expect("a UUIDv7")
    })
    .collect()
}

pub(crate) fn machine_settings(machine: &Machine) -> Arc<Settings> {
    let settings = Settings::from_process(
        machine.env(None, "codex"),
        Some(machine.checkout().to_path_buf()),
        std::env::var_os("HOME").unwrap_or_default(),
        std::env::temp_dir(),
        &|_| None,
    );
    Arc::new(settings.expect("the machine's settings"))
}

pub(crate) fn as_written(value: &Json) -> String {
    write(value, Format::COMPACT).unwrap()
}

pub(crate) fn alone(machine: &Machine, keys: &[&str]) -> String {
    let shown: Vec<Json> = keys.iter().map(|key| machine.show(key)).collect();
    as_written(&Json::Array(shown))
}
