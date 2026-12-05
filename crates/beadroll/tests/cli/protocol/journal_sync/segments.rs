use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use beadroll_test_support::{
    Gate, Json, Machine, ProcessGroup, UNPROFILED, parse_json, pool_map, segments, ulimit_block,
};

use super::{own_segment, setup, setup_with};

const TORN: &[u8] = br#"{"v":1,"id":"interrupted"#;

fn append(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn events(path: &Path) -> Vec<Json> {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines().map(|line| parse_json(line).unwrap()).collect()
}

#[test]
fn torn_tail_reader_ignores_only_unterminated_fragment() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let segment = own_segment(&a);
    append(&segment, TORN);
    assert_eq!(a.show(&key)["title"].as_str(), Some("Original issue"));
    assert_eq!(a.bead(["info"]).unwrap()["events"].as_i64(), Some(2));
}

#[test]
fn bug_torn_tail_followed_by_successful_append_must_stay_readable() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let segment = own_segment(&a);
    append(&segment, TORN);
    assert_eq!(a.show(&key)["title"].as_str(), Some("Original issue"));
    let created = a.run(["create", "Acknowledged after interruption", "--json"]);
    assert_eq!(created.returncode(), 0, "{}", created.stderr);
    let read = a.run(["list", "--all", "--json"]);
    assert_eq!(
        read.returncode(),
        0,
        "successful append poisoned the journal: {}",
        read.stderr
    );
    assert_eq!(parse_json(&read.stdout).unwrap()["total"].as_i64(), Some(2));
}

#[test]
fn bug_file_size_limit_partial_append_must_not_poison_next_write() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let segment = own_segment(&a);
    let block = ulimit_block(sandbox.root());
    let blocks = (size(&segment) + 100).div_ceil(block);
    let limit = blocks * block;
    let description = "x".repeat(100_000);
    let proc = Command::new("/bin/sh")
        .args(["-c", &format!("ulimit -f {blocks}; exec \"$@\""), "sh"])
        .arg(a.executable())
        .args([
            "create",
            "disk-full simulation",
            "-d",
            &description,
            "--json",
        ])
        .current_dir(a.checkout())
        .env_clear()
        .envs(a.env(None, "codex"))
        .envs([UNPROFILED])
        .output()
        .unwrap();
    assert!(!proc.status.success(), "{:?}", proc.status);
    assert_eq!(size(&segment), limit);
    assert_eq!(a.show(&key)["title"].as_str(), Some("Original issue"));
    let after = a.run(["create", "After full disk cleared", "--json"]);
    assert_eq!(after.returncode(), 0, "{}", after.stderr);
    let read = a.run(["list", "--all", "--json"]);
    assert_eq!(
        read.returncode(),
        0,
        "partial failed write poisons the next accepted append: {}",
        read.stderr
    );
    assert!(
        read.stdout.contains("After full disk cleared"),
        "{}",
        read.stdout
    );
}

#[test]
fn bug_kill_mid_append_then_successful_write_must_stay_readable() {
    let sandbox = crate::sandbox();
    let (a, key) = setup_with(&sandbox, crate::rust_only);
    let appending = Gate::new(&sandbox, "append-started");
    let spec = appending.at("append.mid@always");
    let writing = a.cmd(["create", "killed writer", "--json"]);
    let mut worker = writing
        .env("BEAD_FAILPOINTS", spec)
        .spawn(ProcessGroup::Own);
    worker.wait_for(&appending.ready(), Duration::from_secs(15));
    assert_eq!(a.show(&key)["title"].as_str(), Some("Original issue"));
    worker.kill().expect("the writer's process group");
    let killed = worker.communicate(Duration::from_secs(5));
    assert_eq!(killed.returncode(), -9, "{}", killed.stderr);
    assert_eq!(a.show(&key)["title"].as_str(), Some("Original issue"));
    let later = a.run(["create", "accepted after killed writer", "--json"]);
    assert_eq!(later.returncode(), 0, "{}", later.stderr);
    let result = a.run(["sync", "--json"]);
    assert_eq!(
        result.returncode(),
        0,
        "killed append and next accepted write prevent sync: {}",
        result.stderr
    );
    let read = a.run(["list", "--all", "--json"]);
    assert_eq!(read.returncode(), 0, "{}", read.stderr);
    assert!(
        read.stdout.contains("accepted after killed writer"),
        "{}",
        read.stdout
    );
}

#[test]
fn parallel_rotation_preserves_causal_predecessor_and_all_events() {
    let sandbox = crate::sandbox();
    let (mut a, _) = setup(&sandbox);
    a.extra.insert("BEAD_ROTATE_BYTES".into(), "600".into());
    let jobs: Vec<String> = (0..50).map(|i| format!("parallel {i}")).collect();
    let results = pool_map(12, &jobs, |title| a.run(["create", title, "--json"]));
    let failed: Vec<&str> = results
        .iter()
        .filter(|p| p.returncode() != 0)
        .map(|p| p.stderr.as_str())
        .collect();
    assert!(failed.is_empty(), "{failed:?}");
    let segments = segments(&a.store());
    assert!(segments.len() > 10, "{} segments", segments.len());
    let events: Vec<Json> = segments.iter().flat_map(|p| events(p)).collect();
    assert_eq!(events.len(), 52);
    for pair in events.windows(2) {
        let (previous, event) = (&pair[0], &pair[1]);
        let deps = event["deps"].as_array();
        let deps = deps.unwrap_or_else(|| panic!("no deps in {event:?}"));
        assert!(
            deps.contains(&previous["id"]),
            "{previous:?} not in {deps:?}"
        );
    }
    assert_eq!(
        a.bead(["info"]).unwrap()["waiting_events"].as_i64(),
        Some(0)
    );
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export());
}

#[test]
fn deleted_local_segment_is_restored_from_remote() {
    let sandbox = crate::sandbox();
    let (mut a, _) = setup(&sandbox);
    a.extra.insert("BEAD_ROTATE_BYTES".into(), "200".into());
    for i in 0..4 {
        a.bead(["create", &format!("rotated {i}")]);
    }
    a.bead(["sync"]);
    let expected = a.export();
    let paths = segments(&a.store());
    std::fs::remove_file(&paths[1]).unwrap();
    let waiting = a.bead(["info"]).unwrap()["waiting_events"].as_i64();
    assert!(waiting.is_some_and(|waiting| waiting > 0), "{waiting:?}");
    a.bead(["sync"]);
    assert_eq!(a.export(), expected);
    assert_eq!(
        a.bead(["info"]).unwrap()["waiting_events"].as_i64(),
        Some(0)
    );
}
