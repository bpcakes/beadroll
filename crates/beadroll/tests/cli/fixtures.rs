use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Invocation, Json, Machine, Sandbox, json, parse_json, printed_id};

pub(crate) struct SyncedPair {
    pub(crate) a: Machine,
    pub(crate) b: Machine,
    pub(crate) key: String,
}

pub(crate) fn published_issue(
    sandbox: &Sandbox,
    make: fn(&Sandbox, &str) -> Machine,
    name: &str,
    prefix: &str,
    title: &str,
) -> (Machine, String) {
    let a = make(sandbox, name);
    a.bead(["init", "--prefix", prefix]);
    let key = printed_id(a.bead(["create", title]));
    a.bead(["sync"]);
    (a, key)
}

pub(crate) fn synced_pair(sandbox: &Sandbox) -> SyncedPair {
    let (a, key) = published_issue(sandbox, Machine::new, "a", "ex", "x");
    let b = Machine::new(sandbox, "b");
    b.bead(["sync"]);
    SyncedPair { a, b, key }
}

pub(crate) fn crashing_after_push<'m>(machine: &'m Machine, args: &[&str]) -> Invocation<'m> {
    machine.cmd(args).env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
}

fn ending_in(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("{}: {error}", dir.display()),
    };
    let mut found: Vec<PathBuf> = entries
        .map(|entry| {
            entry
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
                .path()
        })
        .filter(|path| path.to_string_lossy().ends_with(suffix))
        .collect();
    found.sort();
    found
}

pub(crate) fn pending_receipts(machine: &Machine) -> Vec<PathBuf> {
    ending_in(&machine.store().join("pending"), ".command")
}

pub(crate) fn pending_attempts(machine: &Machine) -> Vec<PathBuf> {
    ending_in(&machine.store().join("pending"), ".json")
}

pub(crate) fn pending_ids(machine: &Machine) -> Vec<String> {
    let mut ids = Vec::new();
    for path in pending_attempts(machine) {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let event = parse_json(line)
                .unwrap_or_else(|error| panic!("{}: {error}: {line}", path.display()));
            ids.push(event["id"].as_str().expect("an event id").to_owned());
        }
    }
    ids
}

pub(crate) fn beads_record_of(key: &str, title: &str, kind: &str, deps: &[(&str, &str)]) -> Json {
    let mut record = json!({
        "id": key,
        "title": title,
        "status": "open",
        "priority": 2,
        "issue_type": kind,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
    });
    if let (false, Json::Object(members)) = (deps.is_empty(), &mut record) {
        let dependencies: Vec<Json> = deps
            .iter()
            .map(|&(target, dep_kind)| {
                json!({"issue_id": key, "depends_on_id": target, "type": dep_kind})
            })
            .collect();
        members.insert("dependencies".into(), Json::Array(dependencies));
    }
    record
}

pub(crate) fn beads_record(key: &str, title: &str, deps: &[(&str, &str)]) -> Json {
    beads_record_of(key, title, "task", deps)
}

pub(crate) fn blocking_record(key: &str, depends_on: &[&str]) -> Json {
    let deps: Vec<(&str, &str)> = depends_on
        .iter()
        .map(|&target| (target, "blocks"))
        .collect();
    beads_record(key, &key.to_uppercase(), &deps)
}

pub(crate) fn edges(machine: &Machine, key: &str) -> Vec<(String, String)> {
    let shown = machine.show(key);
    let text = |dependency: &Json, name: &str| {
        dependency
            .get(name)
            .and_then(Json::as_str)
            .unwrap_or_else(|| panic!("no {name} in {dependency:?}"))
            .to_owned()
    };
    let mut edges: Vec<(String, String)> =
        shown.get("dependencies").map_or_else(Vec::new, |deps| {
            let deps = deps
                .as_array()
                .unwrap_or_else(|| panic!("dependencies that are not a list: {shown:?}"));
            deps.iter()
                .map(|d| (text(d, "id"), text(d, "dependency_type")))
                .collect()
        });
    edges.sort();
    edges
}

pub(crate) fn info_in(machine: &Machine, cwd: Option<&Path>) -> Json {
    let mut invocation = machine.cmd(["info", "--json"]);
    if let Some(cwd) = cwd {
        invocation = invocation.cwd(cwd);
    }
    let run = invocation.run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    parse_json(&run.stdout).unwrap_or_else(|error| panic!("{error}: {}", run.stdout))
}
