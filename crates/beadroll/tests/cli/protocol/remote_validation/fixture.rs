use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::PathBuf;

pub(super) use beadroll_test_support::raw_tree_entry_literal;
use beadroll_test_support::{
    Json, Machine, Run, Sandbox, json, json_line, json_record, loose_object, parse_json,
    plumbing_in,
};

pub(super) use crate::fixtures::tree::{
    folder_names, plant_named_machine_folder, publish_events_tree_on, publish_root_tree_on,
};
use crate::fixtures::{assert_fallback_ran, error_message, refuse_kept_reader};

pub(super) const PLANTED_ATTEMPT_ID: &str = "019a5555-5555-7000-8000-000000000002";

#[derive(Clone, Copy)]
pub(super) enum TreePlacement {
    UnderEvents,
    AtRoot,
}

pub(super) fn set_up(sandbox: &Sandbox) -> Machine {
    crate::fixtures::published_issue(sandbox, Machine::new, "u05-a", "ex", "published").0
}

pub(super) fn first_issue(machine: &Machine) -> String {
    let listed = machine.list(&["--all"]);
    beadroll_test_support::json_id(&listed["issues"][0])
}

pub(super) fn synced_replica(sandbox: &Sandbox, alias: &str, id: &str) -> Machine {
    let machine = Machine::new(sandbox, alias);
    std::fs::create_dir_all(machine.home()).unwrap();
    let replica = json!({"id": id, "alias": alias});
    std::fs::write(machine.home().join("replica.json"), json_line(&replica)).unwrap();
    machine.synced()
}

#[track_caller]
pub(super) fn assert_no_pending(machine: &Machine) {
    let pending = folder_names(&machine.store().join("pending"));
    assert!(
        pending.is_empty(),
        "refused claim left pending files: {pending:?}"
    );
}

#[track_caller]
pub(super) fn assert_claim_refused(sandbox: &Sandbox, machine: &Machine, key: &str, reason: &str) {
    let before = sandbox.journal_tip();
    let message = error_message(&machine.run(["claim", key, "--json"]), "IO");
    assert!(message.contains(reason), "{message}");
    assert_eq!(
        sandbox.journal_tip(),
        before,
        "claim must fail before pushing to the remote"
    );
    assert_no_pending(machine);
}

pub(super) fn planted_lines_for(replica: &str, key: &str, title: &str) -> (String, String) {
    let created = json!({
        "v": 1,
        "id": "019a5555-5555-7000-8000-000000000001",
        "replica": replica,
        "deps": [],
        "actor": {"agent": "test"},
        "op": "create",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"key": key, "fields": {"title": title}},
    });
    let claimed = json!({
        "v": 1,
        "id": PLANTED_ATTEMPT_ID,
        "replica": replica,
        "deps": ["019a5555-5555-7000-8000-000000000001"],
        "actor": {"agent": "test"},
        "op": "claim",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"mode": "online"},
    });
    (json_record(&created), json_record(&claimed))
}

pub(super) fn planted_blobs_for(
    sandbox: &Sandbox,
    replica: &str,
    key: &str,
    title: &str,
) -> (String, String) {
    let (segment, attempt) = planted_lines_for(replica, key, title);
    (
        sandbox.origin_blob(segment.as_bytes()),
        sandbox.origin_blob(attempt.as_bytes()),
    )
}

pub(super) fn planted_blobs(sandbox: &Sandbox) -> (String, String) {
    planted_blobs_for(sandbox, "ffffffff", "ex-planted", "planted")
}

pub(super) fn planted_segment_and_folder(sandbox: &Sandbox) -> (String, String) {
    let (segment, attempt) = planted_blobs(sandbox);
    let folder = planted_machine_tree(sandbox, &segment, &attempt);
    (segment, folder)
}

pub(super) fn legacy_blobs(sandbox: &Sandbox) -> (String, String) {
    planted_blobs_for(sandbox, "legacy-box", "ex-legacy", "legacy-only")
}

pub(super) fn legacy_tree(sandbox: &Sandbox) -> String {
    let (segment, attempt) = legacy_blobs(sandbox);
    planted_machine_tree(sandbox, &segment, &attempt)
}

pub(super) fn planted_machine_tree(
    sandbox: &Sandbox,
    segment_blob: &str,
    attempt_blob: &str,
) -> String {
    let claim_entry = format!("100644 blob {attempt_blob}\t{PLANTED_ATTEMPT_ID}.json\n");
    let claims = sandbox.origin_tree(&claim_entry);
    let machine_entries =
        format!("100644 blob {segment_blob}\t000001.jsonl\n040000 tree {claims}\tclaims\n");
    sandbox.origin_tree(&machine_entries)
}

pub(super) fn raw_tree_entry(mode: &str, name: &[u8], oid: &str) -> Vec<u8> {
    raw_tree_entry_literal(mode.trim_start_matches('0'), name, oid)
}

pub(super) fn plant_raw_tree_entry_on(
    sandbox: &Sandbox,
    ref_name: &str,
    base_tip: &str,
    placement: TreePlacement,
    mode: &str,
    name: &[u8],
    oid: &str,
) -> String {
    let tip = sandbox.origin_plumbing(&["rev-parse", ref_name], None);
    let mut raw = raw_tree_entry(mode, name, oid);
    match placement {
        TreePlacement::UnderEvents => {
            raw.extend(sandbox.origin_bytes(&["cat-file", "tree", &format!("{base_tip}:events")]));
            let events = sandbox.literal_tree(&raw);
            publish_events_tree_on(sandbox, ref_name, &tip, &events)
        }
        TreePlacement::AtRoot => {
            raw.extend(sandbox.origin_bytes(&[
                "cat-file",
                "tree",
                &format!("{base_tip}^{{tree}}"),
            ]));
            let root = sandbox.literal_tree(&raw);
            publish_root_tree_on(sandbox, ref_name, &tip, &root)
        }
    }
}

pub(super) fn take_last_event(machine: &Machine) -> (PathBuf, String) {
    let dir = machine.store().join("events").join(machine.replica_id());
    let first = dir.join("000001.jsonl");
    let full = std::fs::read_to_string(&first).unwrap();
    let last = full
        .split_inclusive('\n')
        .next_back()
        .expect("an offline event");
    let earlier = full.strip_suffix(last).unwrap();
    assert!(!earlier.is_empty());
    std::fs::write(&first, earlier).unwrap();
    (dir, last.to_owned())
}

pub(super) fn issue_titles(machine: &Machine) -> BTreeSet<String> {
    crate::fixtures::titles(machine).into_iter().collect()
}

pub(super) fn assert_journal_layout(
    machine: &Machine,
    expected_folders: &BTreeSet<Vec<u8>>,
    label: &str,
) {
    let store = machine.store();
    for forbidden in [
        store.join("000001.jsonl"),
        store.join("claims"),
        store.join("events").join("000001.jsonl"),
        store.join("events").join("claims"),
    ] {
        assert!(
            !forbidden.exists(),
            "{label}: {} was written",
            forbidden.display()
        );
    }
    assert_eq!(
        folder_names(&store.join("events")),
        *expected_folders,
        "{label}"
    );
}

pub(super) struct PublishedJournal {
    folders: BTreeSet<Vec<u8>>,
    pub(super) titles: BTreeSet<String>,
}

impl PublishedJournal {
    pub(super) fn new(machine: &Machine) -> Self {
        Self {
            folders: folder_names(&machine.store().join("events")),
            titles: BTreeSet::from(["published".to_owned()]),
        }
    }

    pub(super) fn check(&self, machine: &Machine, label: &str) {
        assert_journal_layout(machine, &self.folders, label);
        assert_eq!(issue_titles(machine), self.titles, "{label}");
    }

    pub(super) fn assert_clean_sync(&self, machine: &Machine, label: &str) {
        let run = machine.run(["sync", "--json"]);
        assert!(!run.crashed(), "{label}: {}", run.stderr);
        assert_eq!(run.returncode(), 0, "{label}: {}", run.stderr);
        let synced = parse_json(&run.stdout).expect("a sync record");
        assert!(
            synced.get("sync_repo_rebuilt").is_none(),
            "{label}: {synced:?}"
        );
        self.check(machine, label);
    }
}

pub(super) fn plant_replica_entry(
    sandbox: &Sandbox,
    machine: &Machine,
    tip: &str,
    replica: &[u8],
    object: &str,
    dependencies: &[&str],
) -> String {
    let events = sandbox.literal_tree(&raw_tree_entry("40000", replica, object));
    let commit = publish_events_tree_on(sandbox, "refs/beads/journal", tip, &events);
    let root = sandbox.origin_plumbing(&["rev-parse", &format!("{commit}^{{tree}}")], None);

    // Give the reader the malformed objects locally so upload-pack cannot refuse them first.
    let sync_git = machine.store().join("sync.git");
    for oid in dependencies
        .iter()
        .copied()
        .chain([object, &events, &root, &commit])
    {
        if oid == tip {
            continue;
        }
        let src = loose_object(sandbox.origin(), oid);
        let dst = loose_object(&sync_git, oid);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        if !dst.exists() {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
    plumbing_in(
        &sync_git,
        &["update-ref", "refs/beads/fetched", &commit],
        None,
    );
    commit
}

pub(super) fn both_readers(sandbox: &Sandbox, label: &str, check: impl Fn(&str, Option<&OsStr>)) {
    check("kept", None);
    let name = format!("{label}-fallback");
    let log = sandbox.root().join(format!("{name}.log"));
    let shim = refuse_kept_reader(sandbox, &name, &log);
    check("fallback", Some(&shim));
    assert_fallback_ran(&log, label);
}

pub(super) fn sync_with_reader(machine: &Machine, shim: Option<&OsStr>) -> Run {
    let mut command = machine.cmd(["sync", "--json"]);
    if let Some(path) = shim {
        command = command.env("PATH", path);
    }
    command.run()
}

pub(super) fn assert_no_damaged_repos(machine: &Machine, label: &str) {
    let info = machine.bead(["info"]).expect("info");
    let damaged = info.get("damaged_sync_repos").and_then(Json::as_array);
    assert_eq!(damaged.map_or(0, <[Json]>::len), 0, "{label}: {info:?}");
}

pub(super) fn assert_sync_error_in_both_readers(
    sandbox: &Sandbox,
    machine: &Machine,
    label: &str,
    expected_code: &str,
    expected_message: &str,
) {
    both_readers(sandbox, label, |suffix, path| {
        let run = sync_with_reader(machine, path);
        let message = error_message(&run, expected_code);
        assert!(
            message.contains(expected_message),
            "{label}-{suffix}: {message}"
        );
        assert_no_damaged_repos(machine, &format!("{label}-{suffix}"));
    });
}

pub(super) fn plant_segment_tag(
    sandbox: &Sandbox,
    machine: &Machine,
    tip: &str,
    replica: &[u8],
    tag_body: &str,
    target_blob: Option<&str>,
) -> String {
    let tag = sandbox.origin_plumbing(
        &["hash-object", "-t", "tag", "--literally", "-w", "--stdin"],
        Some(tag_body.as_bytes()),
    );
    let folder = sandbox.literal_tree(&raw_tree_entry("100644", b"000001.jsonl", &tag));
    let mut dependencies: Vec<&str> = target_blob.into_iter().collect();
    dependencies.push(&tag);
    plant_replica_entry(sandbox, machine, tip, replica, &folder, &dependencies);
    tag
}
