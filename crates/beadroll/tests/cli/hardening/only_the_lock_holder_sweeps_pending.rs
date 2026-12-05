use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use beadroll_store::glob_ending;
use beadroll_test_support::{
    Gate, Machine, Run, Sandbox, beside, code, printed_id, skipped_as_root,
};

const CRASH_AFTER_PUSH: &str = "BEAD_TEST_CRASH_AFTER_PUSH";

fn set_up(sandbox: &Sandbox, make: fn(&Sandbox, &str) -> Machine) -> (Machine, String) {
    let a = make(sandbox, "a");
    a.bead(["init", "--prefix", "gp"]);
    let key = printed_id(a.bead(["create", "x"]));
    a.bead(["sync"]);
    (a, key)
}

fn with_json(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).chain(["--json"]).collect()
}

fn lose_ack(a: &Machine, argv: &[String]) -> PathBuf {
    let crashed = a.cmd(with_json(argv)).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let attempts = glob_ending(&a.store().join("pending"), ".json");
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].with_extension("command").exists());
    attempts[0].clone()
}

fn release_with_lost_ack(a: &Machine) -> (Vec<String>, PathBuf) {
    let key = printed_id(a.bead(["create", "held"]));
    a.bead(["claim", &key]);
    let argv = vec!["release".to_owned(), key];
    let attempt = lose_ack(a, &argv);
    (argv, attempt)
}

fn chmod(path: &Path, mode: u32) {
    let set = std::fs::set_permissions(path, Permissions::from_mode(mode));
    set.unwrap_or_else(|error| panic!("chmod {mode:o} {}: {error}", path.display()));
}

fn chmod_tree(mode: &str, path: &Path) {
    let status = Command::new("chmod")
        .args(["-R", mode])
        .arg(path)
        .status()
        .expect("chmod starts");
    assert!(status.success(), "chmod -R {mode} {}", path.display());
}

#[test]
fn reader_keeps_an_unreadable_accepted_attempt_and_its_receipt() {
    if skipped_as_root("root reads a mode-000 file and writes a read-only store") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, Machine::new);
    for name in ["update --claim --status closed", "release"] {
        let (argv, attempt) = if name == "release" {
            release_with_lost_ack(&a)
        } else {
            let argv = ["update", &key, "--claim", "--status", "closed"];
            let argv: Vec<String> = argv.map(str::to_owned).into();
            let attempt = lose_ack(&a, &argv);
            (argv, attempt)
        };
        let receipt = attempt.with_extension("command");
        chmod(&attempt, 0);
        let shown = a.run(["show", &key, "--json"]);
        if attempt.exists() {
            chmod(&attempt, 0o600);
        }
        assert_eq!(shown.returncode(), 0, "{name}: {}", shown.stderr);
        assert_eq!(
            (attempt.exists(), receipt.exists()),
            (true, true),
            "{name}: a read-only command deleted an accepted attempt it could not read, and its \
             receipt"
        );
        let retry = a.cmd(with_json(&argv)).run();
        assert_eq!(retry.returncode(), 0, "{name}: {}", retry.stderr);
    }
}

#[test]
fn reader_racing_a_sync_keeps_the_receipt_the_sync_kept() {
    let sandbox = crate::sandbox();
    let (a, _) = set_up(&sandbox, crate::rust_only);
    let (argv, attempt) = release_with_lost_ack(&a);
    let receipt = attempt.with_extension("command");
    let listed = Gate::new(&sandbox, "g28-pending-listed");
    let failpoints = format!("pending.after-list={}", listed.action());
    let (shown, paused) = beside(
        || {
            let show = a.cmd(["show", &argv[1], "--json"]).thread("reader");
            show.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| {
            listed.meet(finished, || {
                let synced = a.run(["sync", "--json"]);
                let left = (attempt.exists(), receipt.exists());
                (synced.returncode(), synced.stderr, left.0, left.1)
            })
        },
    );
    assert_eq!(shown.returncode(), 0, "{}{}", shown.stdout, shown.stderr);
    let paused = paused.expect("the reader never reached pending/");
    assert_eq!(
        paused,
        (0, String::new(), false, true),
        "the sync confirms the attempt and keeps its receipt"
    );
    assert!(
        receipt.exists(),
        "a reader (show, no lock) deleted the receipt the locked sync kept"
    );
    let retry = a.cmd(with_json(&argv)).run();
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
}

#[test]
fn readers_work_on_a_read_only_store_with_a_junk_pending_file() {
    if skipped_as_root("root reads a mode-000 file and writes a read-only store") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, Machine::new);
    let store = a.store();
    let pending = store.join("pending");
    std::fs::create_dir_all(&pending).expect("the store's pending/");
    let junk = pending.join("01900000-0000-7000-8000-0000000000aa.json");
    std::fs::write(junk, "{").expect("a junk pending file");
    chmod_tree("a-w", &store);
    let exported = sandbox.root().join("exported.jsonl");
    let readers: [&[&str]; 5] = [
        &["show", &key],
        &["list"],
        &["ready"],
        &["export", "-o", exported.to_str().unwrap()],
        &["info"],
    ];
    let results: Vec<(&str, Run)> = readers
        .iter()
        .map(|argv| (argv[0], a.cmd(argv.iter().chain(&["--json"])).run()))
        .collect();
    chmod_tree("u+w", &store);
    for (name, run) in results {
        assert_eq!(run.returncode(), 0, "{name}: {}", run.stderr);
    }
}

#[test]
fn locked_sweep_does_not_delete_an_unreadable_attempt() {
    if skipped_as_root("root reads a mode-000 file and writes a read-only store") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, _) = set_up(&sandbox, Machine::new);
    let (argv, attempt) = release_with_lost_ack(&a);
    let receipt = attempt.with_extension("command");
    chmod(&attempt, 0);
    let synced = a.run(["sync", "--json"]);
    if attempt.exists() {
        chmod(&attempt, 0o600);
    }
    assert_eq!(
        (attempt.exists(), receipt.exists()),
        (true, true),
        "sync (exit {}) swept away an accepted attempt it could not read, and its receipt",
        synced.returncode()
    );
    assert_eq!(code(&synced), "IO", "{}", synced.stderr);
    let retry = a.cmd(with_json(&argv)).run();
    assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
}
