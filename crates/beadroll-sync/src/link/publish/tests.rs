use std::collections::BTreeMap;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::projection::project;
use beadroll_git::PushOutcome;
use beadroll_store::{AttemptPayload, Endpoint, Sourced, encode_events};
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{Machine, Sandbox, built_bead, json, json_line};

use super::{
    Folders, PublishMode, check_publish_tree_budget, clean_replay_ids, published_tree_size,
};
use crate::Error;
use crate::link::Link;
use crate::testing::machine_workspace;
use crate::tx::with_lock_deferred;

fn plant_legacy_commit(sandbox: &Sandbox, dependent: Option<&str>) -> (String, String) {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let legacy_ev = Event::new(&id(1), "comment")
        .replica("legacy-box")
        .data(json!({"text": "legacy"}))
        .json();
    let legacy_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(format!("{}\n", json_line(&legacy_ev)).as_bytes()),
    );
    let legacy_folder = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {legacy_blob}\t000001.jsonl\n").as_bytes()),
    );
    let mut rows = vec![sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None)];
    if let Some(dep_blob) = dependent {
        let dep_folder = sandbox.origin_plumbing(
            &["mktree"],
            Some(format!("100644 blob {dep_blob}\t000001.jsonl\n").as_bytes()),
        );
        rows.push(format!("040000 tree {dep_folder}\t0000cc03"));
    }
    rows.push(format!("040000 tree {legacy_folder}\tlegacy-box"));
    let events_rows = rows.join("\n") + "\n";
    let events_tree = sandbox.origin_plumbing(&["mktree"], Some(events_rows.as_bytes()));
    let legacy_tip = publish_events_tree(sandbox, &tip, &events_tree);
    (legacy_tip, legacy_blob)
}

fn publish_events_tree(sandbox: &Sandbox, tip: &str, events_tree: &str) -> String {
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!("040000 tree {events_tree}\tevents\n100644 blob {manifest}\tmanifest.json\n")
                .as_bytes(),
        ),
    );
    let commit = sandbox.origin_plumbing(
        &["commit-tree", &root_tree, "-p", tip, "-m", "legacy"],
        None,
    );
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, tip], None);
    commit
}

fn unpack_and_corrupt_blob(sync_git: &Path, target_oid: &str) {
    let pack_dir = sync_git.join("objects").join("pack");
    if pack_dir.is_dir() {
        let mut packs = Vec::new();
        for entry in std::fs::read_dir(&pack_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("pack") {
                packs.push(std::fs::read(&path).unwrap());
            }
            std::fs::remove_file(&path).unwrap();
        }
        for pack in packs {
            let mut child = beadroll_test_support::git_command()
                .arg("--git-dir")
                .arg(sync_git)
                .arg("unpack-objects")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(child.stdin.as_mut().unwrap(), &pack).unwrap();
            assert!(child.wait().unwrap().success());
        }
    }
    let decoy = {
        let mut child = beadroll_test_support::git_command()
            .arg("--git-dir")
            .arg(sync_git)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"{}\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let loose = |sha: &str| sync_git.join("objects").join(&sha[..2]).join(&sha[2..]);
    std::fs::remove_file(loose(target_oid)).unwrap();
    std::fs::copy(loose(&decoy), loose(target_oid)).unwrap();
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
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "canonical"]);
    a.bead(["sync"]);
    plant_legacy_commit(&sandbox, None);

    let ws = machine_workspace(&sandbox, &a, "journal.after-enumerate@always=sleep(0)");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let before = ws.settings.failpoints.hits("journal.after-enumerate");
        let projection = merged.state.as_ref().map(Sourced::projection);
        let outcome = link.publish_with_projection(
            fetched.as_deref(),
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
    let sha = "a".repeat(40);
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
        .push(("000001.jsonl", sha.as_str()));
    folders
        .entry(ReplicaId::parse("0000aa01").unwrap())
        .or_default()
        .entry(JournalOrder::Attempt)
        .or_default()
        .push(("0190-ab.json", sha.as_str()));
    folders
        .entry(ReplicaId::parse("0000bb02").unwrap())
        .or_default()
        .entry(JournalOrder::Sequenced)
        .or_default()
        .push(("000001.jsonl", sha.as_str()));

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
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = a.bead(["create", "canonical"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.bead(["claim", &key]);
    a.bead(["sync"]);
    let (legacy_tip, _) = plant_legacy_commit(&sandbox, None);

    let ws = machine_workspace(&sandbox, &a, "journal.read-attempt@always=errno(EIO)");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let mut deferred_journals = 0usize;
    let err = with_lock_deferred(&ws, |_, deferred| -> Result<PushOutcome, Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        let outcome = link.publish_with_projection(
            fetched.as_deref(),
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
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert_eq!(
        deferred_journals, 1,
        "partially loaded canonical journal must be deferred out of the lock on attempt read error"
    );
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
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
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "canonical"]);
    a.bead(["sync"]);

    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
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

    let hash_line = |ev: &beadroll_core::json::Value| {
        sandbox.origin_plumbing(
            &["hash-object", "-w", "--stdin"],
            Some(format!("{}\n", json_line(ev)).as_bytes()),
        )
    };
    let folder_for = |blob: &str| {
        sandbox.origin_plumbing(
            &["mktree"],
            Some(format!("100644 blob {blob}\t000001.jsonl\n").as_bytes()),
        )
    };
    let foreign_folder = folder_for(&hash_line(&canonical_record));
    let legacy_folder = folder_for(&hash_line(&legacy_record));
    let dep_folder = folder_for(&hash_line(&dependent));
    let existing = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let events_rows = format!(
        "{existing}\n\
         040000 tree {foreign_folder}\t0000bb02\n\
         040000 tree {dep_folder}\t0000cc03\n\
         040000 tree {legacy_folder}\tlegacy-box\n"
    );
    let events_tree = sandbox.origin_plumbing(&["mktree"], Some(events_rows.as_bytes()));
    let planted_tip = publish_events_tree(&sandbox, &tip, &events_tree);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let ws = machine_workspace(&sandbox, &b, "");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let outcome = with_lock_deferred(&ws, |_, deferred| -> Result<PushOutcome, Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        link.publish_with_projection(
            fetched.as_deref(),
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
        assert_ne!(
            sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
            planted_tip
        );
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
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
}

#[test]
fn corrupted_local_legacy_blob_reports_sync_repo_damaged_instead_of_dropping_remote_history() {
    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "canonical"]);
    a.bead(["sync"]);

    let dependent = Event::new(&id(2), "comment")
        .replica("0000cc03")
        .deps(&[&id(1)])
        .data(json!({"text": "waits on legacy"}))
        .json();
    let dependent_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(format!("{}\n", json_line(&dependent)).as_bytes()),
    );
    let (legacy_tip, legacy_blob) = plant_legacy_commit(&sandbox, Some(&dependent_blob));

    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let ws = machine_workspace(&sandbox, &b, "");
    unpack_and_corrupt_blob(&ws.dir.join("sync.git"), &legacy_blob);

    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let mut deferred_journals = 0usize;
    let err = with_lock_deferred(&ws, |_, deferred| -> Result<PushOutcome, Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        let outcome = link.publish_with_projection(
            fetched.as_deref(),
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
    assert_eq!(err.code().as_str(), "SYNC_REPO_DAMAGED", "{err}");
    assert_eq!(
        deferred_journals, 1,
        "canonical journal must be deferred out of the lock while legacy scanning holds no journal"
    );
    assert!(
        err.to_string().contains("does not hash to its name"),
        "{err}"
    );
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        legacy_tip
    );
}
