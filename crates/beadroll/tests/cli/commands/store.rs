use std::path::{Path, PathBuf};
use std::process::Command;

use beadroll_store::glob_ending;
use beadroll_test_support::{
    Machine, Run, Sandbox, code, git, parse_json, printed_id, skipped_as_root,
};

use super::fixtures::machine;

fn attempts(machine: &Machine) -> Vec<PathBuf> {
    let Ok(replicas) = std::fs::read_dir(machine.store().join("events")) else {
        return Vec::new();
    };
    replicas
        .flat_map(|replica| glob_ending(&replica.unwrap().path().join("claims"), ".json"))
        .collect()
}

fn splitlines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < bytes.len() {
        let end = match (bytes[at], bytes.get(at + 1)) {
            (b'\r', Some(b'\n')) => at + 2,
            (b'\n' | b'\r', _) => at + 1,
            _ => {
                at += 1;
                continue;
            }
        };
        lines.push(&bytes[start..at]);
        (start, at) = (end, end);
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

fn journal_commits(sandbox: &Sandbox) -> u64 {
    let origin = sandbox.origin().to_str().unwrap();
    let count = git(
        [
            "--git-dir",
            origin,
            "rev-list",
            "--count",
            "refs/beads/journal",
        ],
        None,
    );
    count.trim().parse().unwrap()
}

fn chmod(mode: &str, path: &Path) {
    let status = Command::new("chmod")
        .args(["-R", mode])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "chmod -R {mode} {}", path.display());
}

fn assert_strict_json(info: &Run) {
    if let Err(error) = parse_json(&info.stdout) {
        let start: String = info.stdout.chars().take(240).collect();
        panic!("info --json was not strict JSON: {error}; {start}");
    }
}

#[test]
fn non_event_json_makes_the_whole_attempt_inert() {
    let sandbox = crate::sandbox();
    let writer = machine(&sandbox, "inert-writer");
    let key = printed_id(writer.bead(["create", "attempt"]));
    writer.bead(["sync"]);
    let reader = Machine::new(&sandbox, "inert-reader");
    reader.bead(["sync"]);
    writer.bead([
        "update",
        &key,
        "--claim",
        "--title",
        "kept",
        "--add-label",
        "kept",
    ]);
    reader.bead(["sync"]);
    let attempt = attempts(&reader)
        .into_iter()
        .find(|path| splitlines(&std::fs::read(path).unwrap()).len() >= 2)
        .expect("an attempt of two lines or more");
    let bytes = std::fs::read(&attempt).unwrap();
    let mut tampered = splitlines(&bytes)[0].to_vec();
    tampered.extend_from_slice(b"\nnull\n");
    std::fs::write(&attempt, tampered).unwrap();
    let shown = reader.show(&key);
    assert!(shown.get("claim").is_none(), "{shown:?}");
    assert_eq!(shown["title"].as_str(), Some("attempt"));
    assert!(reader.bead(["info"]).unwrap()["integrity"].truthy());
}

#[test]
fn stale_pending_twin_does_not_fork_a_matching_attempt() {
    let sandbox = crate::sandbox();
    let writer = machine(&sandbox, "twin-writer");
    let key = printed_id(writer.bead(["create", "twin"]));
    writer.bead(["sync"]);
    let reader = Machine::new(&sandbox, "twin-reader");
    reader.bead(["sync"]);
    writer.bead(["claim", &key]);
    reader.bead(["sync"]);
    let attempt = attempts(&reader).into_iter().next().expect("an attempt");
    let pending = reader.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let mut twin = std::fs::read(&attempt).unwrap();
    twin.push(b'\n');
    let stem = attempt.file_stem().unwrap().to_str().unwrap();
    std::fs::write(pending.join(format!("{stem}.json")), twin).unwrap();
    let synced = reader.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    assert!(!synced.stderr.contains("ATTEMPT_FORK"), "{}", synced.stderr);
    let shown = reader.show(&key);
    assert!(shown.get("claim").is_some(), "{shown:?}");
}

#[test]
fn a_pending_attempt_that_differs_from_the_remote_one_is_an_attempt_fork() {
    let sandbox = crate::sandbox();
    let writer = machine(&sandbox, "fork-writer");
    let key = printed_id(writer.bead(["create", "forked"]));
    writer.bead(["sync"]);
    let reader = Machine::new(&sandbox, "fork-reader");
    reader.bead(["sync"]);
    writer.bead(["claim", &key]);
    let attempt = attempts(&writer).into_iter().next().expect("an attempt");
    let mut other = std::fs::read(&attempt).unwrap();
    other.push(b'\n');
    let pending = reader.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let stem = attempt.file_stem().unwrap().to_str().unwrap();
    let planted = pending.join(format!("{stem}.json"));
    std::fs::write(&planted, &other).unwrap();
    let synced = reader.run(["sync", "--json"]);
    assert_eq!(code(&synced), "ATTEMPT_FORK", "{}", synced.stderr);
    assert!(
        synced.stderr.contains("in use somewhere else"),
        "{}",
        synced.stderr
    );
    assert_eq!(
        std::fs::read(&planted).unwrap(),
        other,
        "the pending attempt was not kept"
    );
    assert!(
        attempts(&reader).is_empty(),
        "the remote's attempt was taken in for it"
    );
}

#[test]
fn unreadable_pending_file_is_not_fenced_forever() {
    let sandbox = crate::sandbox();
    let machine = machine(&sandbox, "junk-pending");
    machine.bead(["create", "quiet"]);
    machine.bead(["sync"]);
    let pending = machine.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let junk = pending.join("01900000-0000-7000-8000-0000000000aa.json");
    std::fs::write(&junk, "{").unwrap();
    let before = journal_commits(&sandbox);
    let first = machine.run(["sync", "--json"]);
    let second = machine.run(["sync", "--json"]);
    let after = journal_commits(&sandbox);
    assert_eq!(first.returncode(), 0, "{}", first.stderr);
    assert_eq!(second.returncode(), 0, "{}", second.stderr);
    assert!(!junk.exists());
    assert!(
        after <= before + 1,
        "{before} commits before, {after} after"
    );
}

#[test]
fn local_state_files_are_strict_json() {
    let sandbox = crate::sandbox();
    let machine = machine(&sandbox, "strict-state");
    let meta = machine.store().join("meta.json");
    std::fs::write(meta, "{\"last_sync\": NaN, \"name\": \"ex\"}\n").unwrap();
    let info = machine.run(["info", "--json"]);
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
    assert!(!info.crashed(), "{}", info.stderr);
    assert_strict_json(&info);

    let replica = machine.home().join("replica.json");
    let saved = std::fs::read(&replica).unwrap();
    std::fs::write(&replica, "{\"id\": NaN}\n").unwrap();
    let info = machine.run(["info", "--json"]);
    assert_eq!(info.returncode(), 1, "{}", info.stdout);
    assert_eq!(code(&info), "IDENTITY", "{}", info.stderr);
    let created = machine.run(["create", "after nan identity", "--json"]);
    assert_eq!(created.returncode(), 1, "{}", created.stdout);
    assert_eq!(code(&created), "IDENTITY", "{}", created.stderr);
    std::fs::write(&replica, saved).unwrap();

    std::fs::write(machine.home().join("aliases.json"), "[1, 2]\n").unwrap();
    let listed = machine.run(["machines", "--json"]);
    assert!(!listed.crashed(), "{}", listed.stderr);
    assert_eq!(listed.returncode(), 0, "{}", listed.stderr);
}

#[test]
fn read_only_store_write_is_a_structured_error() {
    if skipped_as_root("root writes a read-only store") {
        return;
    }
    let sandbox = crate::sandbox();
    let machine = machine(&sandbox, "read-only");
    let key = printed_id(machine.bead(["create", "kept"]));
    let store = machine.store();
    chmod("a-w", &store);
    let created = machine.run(["create", "nope", "--json"]);
    assert_ne!(created.returncode(), 0, "{}", created.stdout);
    assert!(!created.crashed(), "{}", created.stderr);
    assert_eq!(code(&created), "IO", "{}", created.stderr);
    let shown = machine.run(["show", &key, "--json"]);
    assert_eq!(shown.returncode(), 0, "{}", shown.stderr);
    assert_eq!(
        parse_json(&shown.stdout).unwrap()[0]["title"].as_str(),
        Some("kept")
    );
    chmod("u+w", &store);
}

#[test]
fn invalid_config_types_return_structured_config_errors() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "bad-config");
    let config = machine.checkout().join(".beadroll.json");
    let cases = [
        "[]\n",
        "{\"workspace\":\"safe\",\"ref\":42}\n",
        "{\"workspace\":\"safe\",\"remote\":{\"url\":\"x\"}}\n",
    ];
    for body in cases {
        std::fs::write(&config, body).unwrap();
        let result = machine.run(["info", "--json"]);
        assert_ne!(result.returncode(), 0, "config {body:?}");
        assert!(!result.crashed(), "config {body:?}: {}", result.stderr);
        assert_eq!(code(&result), "CONFIG", "config {body:?}");
    }
}
