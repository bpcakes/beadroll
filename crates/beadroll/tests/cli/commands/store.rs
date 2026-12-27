use std::path::{Path, PathBuf};
use std::process::Command;

use beadroll_test_support::{Machine, Run, Sandbox, code, git, parse_json, skipped_as_root};

use crate::fixtures::{confirmed_attempts, crash_before_push, pending_attempts};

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
    let (sandbox, writer) = crate::tracker("inert-writer");
    let key = writer.create("attempt");
    writer.sync();
    let reader = Machine::new(&sandbox, "inert-reader").synced();
    writer.bead([
        "update",
        &key,
        "--claim",
        "--title",
        "kept",
        "--add-label",
        "kept",
    ]);
    reader.sync();
    let (attempt, records) = confirmed_attempts(&reader)
        .into_iter()
        .map(|path| {
            let records = std::fs::read_to_string(&path).unwrap();
            (path, records)
        })
        .find(|(_, records)| records.lines().nth(1).is_some())
        .expect("an attempt of two lines or more");
    let first = records.lines().next().unwrap();
    std::fs::write(&attempt, format!("{first}\nnull\n")).unwrap();
    let shown = reader.show(&key);
    assert!(shown.get("claim").is_none(), "{shown:?}");
    assert_eq!(shown["title"].as_str(), Some("attempt"));
    assert!(reader.info()["integrity"].truthy());
}

/// Copies a confirmed attempt with one extra newline and returns the pending path and bytes.
fn plant_pending_twin(source: &Machine, reader: &Machine) -> (PathBuf, Vec<u8>) {
    let [attempt]: [PathBuf; 1] = confirmed_attempts(source)
        .try_into()
        .expect("one confirmed attempt");
    let mut bytes = std::fs::read(&attempt).unwrap();
    bytes.push(b'\n');
    let pending = reader.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let path = pending.join(attempt.file_name().unwrap());
    std::fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

#[test]
fn stale_pending_twin_does_not_fork_a_matching_attempt() {
    let (sandbox, writer) = crate::tracker("twin-writer");
    let key = writer.create("twin");
    writer.sync();
    let reader = Machine::new(&sandbox, "twin-reader").synced();
    writer.bead(["claim", &key]);
    reader.sync();
    plant_pending_twin(&reader, &reader);
    let synced = reader.run_json(["sync"]);
    synced.assert_ok();
    assert!(!synced.stderr.contains("ATTEMPT_FORK"), "{}", synced.stderr);
    let shown = reader.show(&key);
    assert!(shown.get("claim").is_some(), "{shown:?}");
}

#[test]
fn an_attempt_of_another_machine_does_not_confirm_a_damaged_pending_one() {
    let (sandbox, writer) = crate::tracker("foreign-writer");
    let key = writer.create("claimed by the writer");
    writer.sync();
    let reader = Machine::new(&sandbox, "foreign-reader").synced();
    writer.bead(["claim", &key]);
    let (planted, _) = plant_pending_twin(&writer, &reader);
    std::fs::write(&planted, "{").unwrap();
    let before = sandbox.journal_tip();

    let synced = reader.expect_json(["sync"]);
    let confirmed = synced["confirmed"].as_array().unwrap();
    assert!(confirmed.is_empty(), "{synced:?}");
    assert_ne!(
        sandbox.journal_tip(),
        before,
        "a fence goes before its files"
    );
    assert!(!planted.exists());
    assert!(reader.show(&key).get("claim").is_some());
}

/// A claim that was never sent, with its original pending bytes.
struct PendingClaim {
    sandbox: Sandbox,
    writer: Machine,
    claimer: Machine,
    pending: PathBuf,
    held: String,
}

impl PendingClaim {
    fn new() -> Self {
        let (sandbox, writer) = crate::this_build_tracker("published-by");
        let key = writer.create("claimed, but never sent");
        writer.sync();
        let claimer = crate::this_build(&sandbox, "claimed-by");
        std::fs::create_dir_all(claimer.home()).unwrap();
        std::fs::write(claimer.home().join("replica.json"), r#"{"id":"aaaa0001"}"#).unwrap();
        claimer.sync();
        crash_before_push(claimer.cmd(["claim", &key]));
        let pending = pending_attempts(&claimer).remove(0);
        let held = std::fs::read_to_string(&pending).unwrap();
        Self {
            sandbox,
            writer,
            claimer,
            pending,
            held,
        }
    }

    fn damaged() -> Self {
        let claim = Self::new();
        std::fs::write(&claim.pending, "{").unwrap();
        claim
    }

    /// Has the other machine publish an attempt under the same id.
    fn publish_as(&self, replica: &str, attempt: &str) {
        let claims = self.writer.store().join("events").join(replica);
        let claims = claims.join("claims");
        std::fs::create_dir_all(&claims).unwrap();
        std::fs::write(claims.join(self.pending.file_name().unwrap()), attempt).unwrap();
    }

    fn confirmed(&self) -> Vec<String> {
        self.writer.sync();
        let before = self.sandbox.journal_tip();
        let synced = self.claimer.expect_json(["sync"]);
        assert!(!self.pending.exists());
        let confirmed = synced["confirmed"].as_array().unwrap();
        if confirmed.is_empty() {
            assert_ne!(
                before,
                self.sandbox.journal_tip(),
                "a fence must land first"
            );
        }
        confirmed
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect()
    }
}

#[test]
fn an_attempt_that_names_another_replica_does_not_confirm_a_damaged_pending_one() {
    let claim = PendingClaim::damaged();
    let own = claim.claimer.id();
    let named = |replica: &str| format!("\"replica\":\"{replica}\"");
    let foreign = claim.held.replace(&named(&own), &named("00000001"));
    assert_ne!(foreign, claim.held);
    claim.publish_as(&own, &foreign);
    assert!(claim.confirmed().is_empty());
}

#[test]
fn an_attempt_under_the_wrong_id_does_not_confirm_a_pending_one() {
    let claim = PendingClaim::damaged();
    let id = claim.pending.file_stem().unwrap().to_str().unwrap();
    let other = claim
        .held
        .replace(id, &beadroll_test_support::events::id(1));
    assert_ne!(other, claim.held);
    claim.publish_as(&claim.claimer.id(), &other);
    assert!(claim.confirmed().is_empty());
}

#[test]
fn matching_bytes_in_another_replicas_directory_do_not_confirm_a_pending_attempt() {
    let claim = PendingClaim::new();
    claim.publish_as(&claim.writer.id(), &claim.held);
    assert!(claim.confirmed().is_empty());
}

#[test]
fn a_damaged_pending_attempt_is_confirmed_once_though_another_replica_has_its_id_too() {
    for another in ["00000001", "ffffffff"] {
        let claim = PendingClaim::damaged();
        claim.publish_as(&claim.claimer.id(), &claim.held);
        claim.publish_as(another, &claim.held);
        let id = claim.pending.file_stem().unwrap().to_str().unwrap();
        assert_eq!(claim.confirmed(), [id], "{another}");
    }
}

#[test]
fn sync_requires_every_attempt_to_be_read_before_confirming_an_installed_claim() {
    for (claim, disputed) in [
        (PendingClaim::damaged(), true),
        (PendingClaim::damaged(), false),
        (PendingClaim::new(), false),
    ] {
        let own = claim.claimer.replica_id();
        let install = |replica: &str, data: &str| {
            claim.publish_as(replica, data);
            let folder = claim
                .claimer
                .store()
                .join("events")
                .join(replica)
                .join("claims");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(claim.pending.file_name().unwrap()), data).unwrap();
        };
        install(&own, &claim.held);
        if disputed {
            install("aaaa0002", &claim.held.replace(&own, "aaaa0002"));
        }
        claim.writer.sync();
        let before = claim.sandbox.journal_tip();
        let cache = claim.claimer.store().join("projection");
        if cache.exists() {
            std::fs::remove_file(cache).unwrap();
        }
        let failed = claim
            .claimer
            .cmd(["sync", "--json"])
            .failpoints("journal.read-attempt@nth(1)=errno(EIO)")
            .run();
        failed.assert_error_code("IO");
        assert!(
            failed.stderr.contains("events/aaaa0001/claims/"),
            "{}",
            failed.stderr
        );
        assert!(claim.pending.exists());
        assert!(claim.pending.with_extension("command").exists());
        let id = claim.pending.file_stem().unwrap().to_str().unwrap();
        let expected = if disputed { vec![] } else { vec![id] };
        let report = claim.claimer.expect_json(["sync"]);
        let confirmed = report["confirmed"].as_array().unwrap();
        assert_eq!(
            confirmed
                .iter()
                .map(|id| id.as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(!claim.pending.exists());
        assert!(claim.pending.with_extension("command").exists());
        assert_eq!(claim.sandbox.journal_tip(), before);
    }
}

#[test]
fn a_partial_merge_preserves_a_recovered_claim_for_the_next_successful_sync() {
    let claim = PendingClaim::damaged();
    claim.publish_as(&claim.claimer.replica_id(), &claim.held);
    let event = parse_json(&claim.held).unwrap();
    let issue = event["issue"].as_str().unwrap();
    let comment = beadroll_test_support::events::id(1);
    crate::fixtures::plant_foreign_comments(
        &claim.writer,
        issue,
        &[(&comment, &[issue], "another writer")],
    );
    claim.writer.sync();
    let before = claim.sandbox.journal_tip();
    let sync = claim
        .claimer
        .cmd(["sync", "--json"])
        .failpoints("atomic-write:events/0000000f/000001.jsonl=errno(ENOSPC)");
    sync.run().assert_error_code("IO");
    let installed = claim
        .claimer
        .store()
        .join("events/aaaa0001/claims")
        .join(claim.pending.file_name().unwrap());
    assert_eq!(std::fs::read_to_string(installed).unwrap(), claim.held);
    assert!(claim.pending.exists());
    assert!(claim.pending.with_extension("command").exists());
    let id = claim.pending.file_stem().unwrap().to_str().unwrap();
    assert_eq!(claim.confirmed(), [id]);
    assert!(
        claim.claimer.expect_json(["sync"])["confirmed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(claim.sandbox.journal_tip(), before);
}

#[test]
fn a_foreign_match_cannot_hide_a_conflicting_local_writer_in_either_listing_order() {
    for other in ["aaaa0000", "aaaa0002"] {
        let claim = PendingClaim::new();
        let own = claim.claimer.replica_id();
        let foreign = claim.held.replace(&own, other);
        std::fs::write(&claim.pending, &foreign).unwrap();
        claim.publish_as(&own, &claim.held);
        claim.publish_as(other, &foreign);
        claim.writer.sync();
        let before = claim.sandbox.journal_tip();

        for command in [&["sync"][..], &["claim", "--next"][..]] {
            claim
                .claimer
                .run_json(command)
                .assert_error_code("ATTEMPT_FORK");
            assert_eq!(std::fs::read_to_string(&claim.pending).unwrap(), foreign);
            assert!(claim.pending.with_extension("command").exists());
            assert_eq!(claim.sandbox.journal_tip(), before);
        }
    }
}

#[test]
fn a_cached_foreign_attempt_cannot_hide_a_fork_in_the_pending_replica() {
    let claim = PendingClaim::new();
    let own = claim.claimer.replica_id();
    let foreign = claim.held.replace(&own, "aaaa0000");
    claim.publish_as("aaaa0000", &foreign);
    let cache = claim.claimer.store().join("events/aaaa0000/claims");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join(claim.pending.file_name().unwrap()), foreign).unwrap();
    claim.publish_as(&own, &format!("{}\n", claim.held));
    claim.writer.sync();

    let check_fork = || {
        claim
            .claimer
            .run_json(["sync"])
            .assert_error_code("ATTEMPT_FORK");
        assert_eq!(std::fs::read_to_string(&claim.pending).unwrap(), claim.held);
    };
    check_fork();
    std::fs::remove_file(claim.claimer.home().join("replica.json")).unwrap();
    check_fork();
}

#[test]
fn a_pending_attempt_that_differs_from_the_remote_one_is_an_attempt_fork() {
    let (sandbox, writer) = crate::tracker("fork-writer");
    let key = writer.create("forked");
    writer.sync();
    let reader = Machine::new(&sandbox, "fork-reader").synced();
    writer.bead(["claim", &key]);
    let (planted, other) = plant_pending_twin(&writer, &reader);
    let synced = reader.run_json(["sync"]);
    synced.assert_error_code("ATTEMPT_FORK");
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
        confirmed_attempts(&reader).is_empty(),
        "the remote's attempt was taken in for it"
    );
}

#[test]
fn unreadable_pending_file_is_not_fenced_forever() {
    let (sandbox, machine) = crate::tracker("junk-pending");
    machine.bead(["create", "quiet"]);
    machine.sync();
    let pending = machine.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let junk = pending.join("01900000-0000-7000-8000-0000000000aa.json");
    std::fs::write(&junk, "{").unwrap();
    let before = journal_commits(&sandbox);
    let first = machine.run_json(["sync"]);
    let second = machine.run_json(["sync"]);
    let after = journal_commits(&sandbox);
    first.assert_ok();
    second.assert_ok();
    assert!(!junk.exists());
    assert!(
        after <= before + 1,
        "{before} commits before, {after} after"
    );
}

#[test]
fn local_state_files_are_strict_json() {
    let (_sandbox, machine) = crate::tracker("strict-state");
    let meta = machine.store().join("meta.json");
    std::fs::write(meta, "{\"last_sync\": NaN, \"name\": \"ex\"}\n").unwrap();
    let info = machine.run_json(["info"]);
    info.assert_ok();
    assert!(!info.crashed(), "{}", info.stderr);
    assert_strict_json(&info);

    let replica = machine.home().join("replica.json");
    let saved = std::fs::read(&replica).unwrap();
    std::fs::write(&replica, "{\"id\": NaN}\n").unwrap();
    let info = machine.run_json(["info"]);
    info.assert_exit(1).assert_error_code("IDENTITY");
    let created = machine.run_json(["create", "after nan identity"]);
    created.assert_exit(1).assert_error_code("IDENTITY");
    std::fs::write(&replica, saved).unwrap();

    std::fs::write(machine.home().join("aliases.json"), "[1, 2]\n").unwrap();
    let listed = machine.run_json(["machines"]);
    assert!(!listed.crashed(), "{}", listed.stderr);
    listed.assert_ok();
}

#[test]
fn read_only_store_write_is_a_structured_error() {
    if skipped_as_root("root writes a read-only store") {
        return;
    }
    let (_sandbox, machine) = crate::tracker("read-only");
    let key = machine.create("kept");
    let store = machine.store();
    chmod("a-w", &store);
    let created = machine.run_json(["create", "nope"]);
    assert_ne!(created.returncode(), 0, "{}", created.stdout);
    assert!(!created.crashed(), "{}", created.stderr);
    created.assert_error_code("IO");
    let shown = machine.run_json(["show", &key]);
    assert_eq!(shown.assert_json()[0]["title"].as_str(), Some("kept"));
    chmod("u+w", &store);
}

#[test]
fn invalid_config_types_return_structured_config_errors() {
    let (_sandbox, machine) = crate::fresh_machine("bad-config");
    let config = machine.checkout().join(".beadroll.json");
    let cases = [
        "[]\n",
        "{\"workspace\":\"safe\",\"ref\":42}\n",
        "{\"workspace\":\"safe\",\"remote\":{\"url\":\"x\"}}\n",
    ];
    for body in cases {
        std::fs::write(&config, body).unwrap();
        let result = machine.run_json(["info"]);
        assert_ne!(result.returncode(), 0, "config {body:?}");
        assert!(!result.crashed(), "config {body:?}: {}", result.stderr);
        assert_eq!(code(&result), "CONFIG", "config {body:?}");
    }
}
