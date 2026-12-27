use std::collections::BTreeMap;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::projection::project;
use beadroll_git::{Oid, PushOutcome};
use beadroll_store::{AttemptPayload, Sourced, Workspace, encode_events};
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{
    Json, Machine, Sandbox, built_bead, json, json_record, plumbing_in, replace_loose_object,
    unpack_objects,
};

use super::{
    Folders, PublishMode, check_publish_tree_budget, clean_replay_ids, published_tree_size,
};
use crate::Error;
use crate::testing::{machine_workspace, origin_link, this_build};
use crate::tx::with_lock_deferred;

pub(super) fn canonical_machine(sandbox: &Sandbox) -> Machine {
    let a = this_build(sandbox, "a").initialized("ex");
    a.create("canonical");
    a.synced()
}

pub(super) fn claimed_machine(sandbox: &Sandbox) -> Machine {
    let a = this_build(sandbox, "a").initialized("ex");
    let key = a.create("canonical");
    a.bead(["claim", &key]);
    a.synced()
}

pub(super) fn synced_peer(sandbox: &Sandbox) -> Workspace {
    let peer = this_build(sandbox, "b").synced();
    machine_workspace(sandbox, &peer, "")
}

/// Returns the blob ID and the exact byte count charged to the scan budget.
pub(super) fn event_blob_with_size(sandbox: &Sandbox, event: &Json) -> (String, usize) {
    let record = json_record(event);
    (sandbox.origin_blob(record.as_bytes()), record.len())
}

pub(super) fn event_blob(sandbox: &Sandbox, event: &Json) -> String {
    event_blob_with_size(sandbox, event).0
}

pub(super) fn segment_tree(sandbox: &Sandbox, blob: &str) -> String {
    sandbox.origin_tree(&format!("100644 blob {blob}\t000001.jsonl\n"))
}

pub(super) fn dependent_blob(sandbox: &Sandbox, dependency: &str) -> String {
    let dependent = Event::new(&id(2), "comment")
        .replica("0000cc03")
        .deps(&[dependency])
        .data(json!({"text": "waits on legacy"}))
        .json();
    event_blob(sandbox, &dependent)
}

fn plant_legacy_commit(sandbox: &Sandbox, dependent: Option<&str>) -> (String, String) {
    let tip = sandbox.journal_tip();
    let legacy_ev = Event::new(&id(1), "comment")
        .replica("legacy-box")
        .data(json!({"text": "legacy"}))
        .json();
    let legacy_blob = event_blob(sandbox, &legacy_ev);
    let legacy_folder = segment_tree(sandbox, &legacy_blob);
    let mut rows = vec![sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None)];
    if let Some(dep_blob) = dependent {
        let dep_folder = segment_tree(sandbox, dep_blob);
        rows.push(format!("040000 tree {dep_folder}\t0000cc03"));
    }
    rows.push(format!("040000 tree {legacy_folder}\tlegacy-box"));
    let events_rows = rows.join("\n") + "\n";
    let events_tree = sandbox.origin_tree(&events_rows);
    let legacy_tip = publish_events_tree(sandbox, &tip, &events_tree, "legacy");
    (legacy_tip, legacy_blob)
}

pub(super) fn publish_events_tree(
    sandbox: &Sandbox,
    tip: &str,
    events_tree: &str,
    message: &str,
) -> String {
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_tree = sandbox.origin_tree(&format!(
        "040000 tree {events_tree}\tevents\n100644 blob {manifest}\tmanifest.json\n"
    ));
    let commit =
        sandbox.origin_plumbing(&["commit-tree", &root_tree, "-p", tip, "-m", message], None);
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, tip], None);
    commit
}

fn failed_fence(sandbox: &Sandbox, ws: &Workspace) -> (Error, usize) {
    let mut link = origin_link(sandbox, ws);
    let mut deferred_journals = 0usize;
    let err = with_lock_deferred(ws, |_, deferred| -> Result<PushOutcome, Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_ref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        let outcome = link.publish_with_projection(
            fetched.as_ref(),
            "fence",
            None,
            PublishMode::Fence,
            projection,
            Some(deferred),
        );
        deferred_journals = deferred.deferred_journals();
        outcome.map_err(Error::from)
    })
    .unwrap_err();
    (err, deferred_journals)
}

fn unpack_and_corrupt_blob(sync_git: &Path, target_oid: &str) {
    unpack_objects(sync_git);
    let decoy = plumbing_in(sync_git, &["hash-object", "-w", "--stdin"], Some(b"{}\n"));
    replace_loose_object(sync_git, target_oid, &decoy);
}

#[test]
fn pending_deps_fast_path_accepts_resolved_attempts_and_rejects_missing_or_duplicate_ids() {
    let mut journal = Journal::new();
    let init = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    journal.add_segment(&encode_events([&init]).unwrap(), "0000aa01", "seg");
    let projection = project(journal).unwrap();
    assert!(projection.state().has_no_unresolved_deps());

    let clean = [
        Event::new(&id(2), "claim")
            .replica("0000aa01")
            .deps(&[&id(1)])
            .json(),
        Event::new(&id(3), "comment")
            .replica("0000aa01")
            .deps(&[&id(2)])
            .json(),
    ];
    assert!(clean_replay_ids(&projection, Some(AttemptPayload::parse(&clean).unwrap())).is_some());

    let missing = [Event::new(&id(4), "claim")
        .replica("0000aa01")
        .deps(&[&id(99)])
        .json()];
    assert!(
        clean_replay_ids(&projection, Some(AttemptPayload::parse(&missing).unwrap())).is_none()
    );

    let collides = [Event::new(&id(1), "claim").replica("0000aa01").json()];
    assert!(
        clean_replay_ids(&projection, Some(AttemptPayload::parse(&collides).unwrap())).is_none()
    );

    let dup = [
        Event::new(&id(5), "claim").replica("0000aa01").json(),
        Event::new(&id(5), "claim").replica("0000aa01").json(),
    ];
    assert!(clean_replay_ids(&projection, Some(AttemptPayload::parse(&dup).unwrap())).is_none());
}

#[test]
fn publish_with_clean_state_skips_load_journal_when_remote_has_independent_legacy_folder() {
    let sandbox = Sandbox::new(built_bead());
    let a = canonical_machine(&sandbox);
    plant_legacy_commit(&sandbox, None);

    let ws = machine_workspace(&sandbox, &a, "journal.after-enumerate=count");
    let mut link = origin_link(&sandbox, &ws);
    with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_ref(), deferred)?;
        let before = ws.settings.failpoints.hits("journal.after-enumerate");
        let projection = merged.state.as_ref().map(Sourced::projection);
        let outcome = link.publish_with_projection(
            fetched.as_ref(),
            "fence",
            None,
            PublishMode::Fence,
            projection,
            Some(deferred),
        )?;
        assert_eq!(outcome, PushOutcome::Ok);
        assert_eq!(
            ws.settings.failpoints.hits("journal.after-enumerate"),
            before,
            "clean state fast-path must not re-read the whole journal inside the lock"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn publish_tree_budget_matches_reader_entry_and_path_byte_accounting() {
    let sha = Oid::parse(&"a".repeat(40)).unwrap();
    let seg_a = "events/0000aa01/000001.jsonl".to_owned();
    let att_a = format!("events/0000aa01/claims/{}.json", id(1));
    let seg_b = "events/0000bb02/000001.jsonl".to_owned();
    let blobs = BTreeMap::from([
        (seg_a.clone(), sha.clone()),
        (att_a.clone(), sha.clone()),
        (seg_b.clone(), sha.clone()),
    ]);
    let mut folders: Folders<'_> = BTreeMap::new();
    folders
        .entry(ReplicaId::parse("0000aa01").unwrap())
        .or_default()
        .entry(JournalOrder::Sequenced)
        .or_default()
        .push(("000001.jsonl", &sha));
    folders
        .entry(ReplicaId::parse("0000aa01").unwrap())
        .or_default()
        .entry(JournalOrder::Attempt)
        .or_default()
        .push(("0190-ab.json", &sha));
    folders
        .entry(ReplicaId::parse("0000bb02").unwrap())
        .or_default()
        .entry(JournalOrder::Sequenced)
        .or_default()
        .push(("000001.jsonl", &sha));

    let expected_bytes = "events/".len()
        + "manifest.json".len()
        + "events/0000aa01/".len()
        + "events/0000aa01/claims/".len()
        + "events/0000bb02/".len()
        + seg_a.len()
        + att_a.len()
        + seg_b.len();
    assert_eq!(
        published_tree_size(&blobs, &folders),
        Some((8, expected_bytes))
    );
    assert!(check_publish_tree_budget(&blobs, &folders, 8, expected_bytes).is_ok());
    assert!(matches!(
        check_publish_tree_budget(&blobs, &folders, 7, expected_bytes),
        Err(Error::Validation(_))
    ));
    assert!(matches!(
        check_publish_tree_budget(&blobs, &folders, 8, expected_bytes - 1),
        Err(Error::Validation(_))
    ));
}

#[test]
fn unreadable_accepted_attempt_fails_closed_before_dropping_legacy_folder() {
    let sandbox = Sandbox::new(built_bead());
    let a = claimed_machine(&sandbox);
    let (legacy_tip, _) = plant_legacy_commit(&sandbox, None);

    let ws = machine_workspace(&sandbox, &a, "journal.read-attempt@always=errno(EIO)");
    let (err, deferred_journals) = failed_fence(&sandbox, &ws);
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert_eq!(
        deferred_journals, 1,
        "partially loaded canonical journal must be deferred out of the lock on attempt read error"
    );
    assert_eq!(
        sandbox.journal_tip(),
        legacy_tip,
        "unreadable attempt must not authorize dropping legacy history"
    );
}

#[test]
fn misplaced_canonical_record_keeps_its_legacy_conflict() {
    check_legacy_variant("0000dd04", "different", ExpectedPublish::Refused);
}

#[test]
fn resolved_canonical_record_keeps_its_legacy_conflict() {
    check_legacy_variant("0000bb02", "different", ExpectedPublish::Refused);
}

#[test]
fn identical_foreign_legacy_copy_can_be_removed() {
    check_legacy_variant("0000bb02", "canonical", ExpectedPublish::Accepted);
}

enum ExpectedPublish {
    Accepted,
    Refused,
}

fn check_legacy_variant(writer: &str, legacy_text: &str, expected: ExpectedPublish) {
    let sandbox = Sandbox::new(built_bead());
    let _a = canonical_machine(&sandbox);

    let tip = sandbox.journal_tip();
    let canonical_record = Event::new(&id(1), "comment")
        .replica(writer)
        .data(json!({"text": "canonical"}))
        .json();
    let legacy_record = Event::new(&id(1), "comment")
        .replica(writer)
        .data(json!({"text": (legacy_text)}))
        .json();
    let dependent = Event::new(&id(2), "comment")
        .replica("0000cc03")
        .deps(&[&id(1)])
        .data(json!({"text": "depends on shared uuid"}))
        .json();

    let folder_for = |event| segment_tree(&sandbox, &event_blob(&sandbox, event));
    let foreign_folder = folder_for(&canonical_record);
    let legacy_folder = folder_for(&legacy_record);
    let dep_folder = folder_for(&dependent);
    let existing = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let events_rows = format!(
        "{existing}\n\
         040000 tree {foreign_folder}\t0000bb02\n\
         040000 tree {dep_folder}\t0000cc03\n\
         040000 tree {legacy_folder}\tlegacy-box\n"
    );
    let events_tree = sandbox.origin_tree(&events_rows);
    let planted_tip = publish_events_tree(&sandbox, &tip, &events_tree, "legacy");
    let ws = synced_peer(&sandbox);
    let mut link = origin_link(&sandbox, &ws);
    let outcome = with_lock_deferred(&ws, |_, deferred| -> Result<PushOutcome, Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_ref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        link.publish_with_projection(
            fetched.as_ref(),
            "fence",
            None,
            PublishMode::Fence,
            projection,
            Some(deferred),
        )
        .map_err(Error::from)
    });
    if matches!(expected, ExpectedPublish::Accepted) {
        assert_eq!(outcome.unwrap(), PushOutcome::Ok);
        assert_ne!(sandbox.journal_tip(), planted_tip);
        return;
    }
    let err = outcome.unwrap_err();
    assert_eq!(err.code().as_str(), "REMOTE_DAMAGED", "{err}");
    let message = err.to_string();
    assert!(
        message.contains("events/legacy-box/000001.jsonl"),
        "{message}"
    );
    assert!(message.contains(&id(1)), "{message}");
    assert_eq!(sandbox.journal_tip(), planted_tip);
}

#[test]
fn corrupted_local_legacy_blob_reports_sync_repo_damaged_instead_of_dropping_remote_history() {
    let sandbox = Sandbox::new(built_bead());
    let _a = canonical_machine(&sandbox);

    let dependent_blob = dependent_blob(&sandbox, &id(1));
    let (legacy_tip, legacy_blob) = plant_legacy_commit(&sandbox, Some(&dependent_blob));

    let ws = synced_peer(&sandbox);
    unpack_and_corrupt_blob(&ws.dir.join("sync.git"), &legacy_blob);

    let (err, deferred_journals) = failed_fence(&sandbox, &ws);
    assert_eq!(err.code().as_str(), "SYNC_REPO_DAMAGED", "{err}");
    assert_eq!(
        deferred_journals, 1,
        "canonical journal must be deferred out of the lock while legacy scanning holds no journal"
    );
    assert!(
        err.to_string().contains("does not hash to its name"),
        "{err}"
    );
    assert_eq!(sandbox.journal_tip(), legacy_tip);
}

#[test]
fn what_is_said_of_a_damaged_sync_repository_leaves_open_what_to_do_about_it() {
    let sandbox = Sandbox::new(built_bead());
    let ws = crate::testing::store(&sandbox, "damaged-repository");
    let said = origin_link(&sandbox, &ws).damage("bad object").to_string();
    assert!(said.contains("bad object"), "{said}");
    assert!(
        !said.contains("run the command") && !said.contains("retry"),
        "{said}"
    );
}
