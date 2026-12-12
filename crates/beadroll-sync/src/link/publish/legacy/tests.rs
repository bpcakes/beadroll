use std::collections::BTreeSet;

use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, LegacyRecordKind};
use beadroll_store::{Endpoint, Sourced};
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{Machine, Sandbox, built_bead, json, json_line};

use crate::Error;
use crate::link::Link;
use crate::testing::machine_workspace;
use crate::tx::with_lock_deferred;

fn plant_many_legacy_folders(
    sandbox: &Sandbox,
    dependent_id: &str,
    legacy_entries: &[(&str, &str)],
) -> String {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let dependent = Event::new(&id(2), "comment")
        .replica("0000cc03")
        .deps(&[dependent_id])
        .data(json!({"text": "waits on legacy"}))
        .json();
    let dependent_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(format!("{}\n", json_line(&dependent)).as_bytes()),
    );
    let dependent_folder = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {dependent_blob}\t000001.jsonl\n").as_bytes()),
    );
    let existing = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let mut rows: Vec<String> = existing
        .lines()
        .filter(|line| {
            let name = line.split_once('\t').map(|(_, name)| name);
            name != Some("0000cc03") && !name.is_some_and(|n| n.starts_with("legacy-"))
        })
        .map(str::to_owned)
        .collect();
    rows.push(format!("040000 tree {dependent_folder}\t0000cc03"));
    for (folder, blob_oid) in legacy_entries {
        let folder_tree = sandbox.origin_plumbing(
            &["mktree"],
            Some(format!("100644 blob {blob_oid}\t000001.jsonl\n").as_bytes()),
        );
        rows.push(format!("040000 tree {folder_tree}\t{folder}"));
    }
    let events_tree =
        sandbox.origin_plumbing(&["mktree"], Some((rows.join("\n") + "\n").as_bytes()));
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!("040000 tree {events_tree}\tevents\n100644 blob {manifest}\tmanifest.json\n")
                .as_bytes(),
        ),
    );
    let new_tip = sandbox.origin_plumbing(
        &["commit-tree", &root_tree, "-p", &tip, "-m", "legacy fanout"],
        None,
    );
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &new_tip, &tip], None);
    new_tip
}

#[test]
fn dag_aliased_legacy_blobs_are_scanned_once_and_resolve_matching_writer() {
    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "canonical"]);
    a.bead(["sync"]);

    let padding = "p".repeat(4096);
    let matching_ev = Event::new(&id(1), "comment")
        .replica("legacy-0199")
        .data(json!({"text": (padding.as_str())}))
        .json();
    let matching_bytes = format!("{}\n", json_line(&matching_ev));
    let matching_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(matching_bytes.as_bytes()),
    );
    let names: Vec<String> = (0..200).map(|i| format!("legacy-{i:04}")).collect();
    let matching_entries: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), matching_blob.as_str()))
        .collect();
    let matching_tip = plant_many_legacy_folders(&sandbox, &id(1), &matching_entries);

    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let ws = machine_workspace(&sandbox, &b, "");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let tight_limit = matching_bytes.len() + 64;
    let err = with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        link.check_legacy_predecessors_with_limit(
            fetched.as_deref().unwrap(),
            &[],
            None,
            projection,
            Some(deferred),
            tight_limit,
        )
    })
    .unwrap_err();
    assert_eq!(err.code().as_str(), "REMOTE_DAMAGED", "{err}");
    let message = err.to_string();
    assert!(
        message.contains("events/legacy-0199/000001.jsonl"),
        "{message}"
    );
    assert!(message.contains(&id(1)), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        matching_tip
    );

    // 200 paths aliasing one unrelated blob must also stay under the single-blob budget and pass.
    let unrelated_ev = Event::new(&id(99), "comment")
        .replica("legacy-0000")
        .data(json!({"text": (padding.as_str())}))
        .json();
    let unrelated_bytes = format!("{}\n", json_line(&unrelated_ev));
    let unrelated_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(unrelated_bytes.as_bytes()),
    );
    let unrelated_entries: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), unrelated_blob.as_str()))
        .collect();
    plant_many_legacy_folders(&sandbox, &id(1), &unrelated_entries);
    with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        link.check_legacy_predecessors_with_limit(
            fetched.as_deref().unwrap(),
            &[],
            None,
            projection,
            Some(deferred),
            unrelated_bytes.len() + 64,
        )
    })
    .unwrap();
}

#[test]
fn distinct_legacy_blobs_exceeding_scan_limit_fail_closed_as_git_error() {
    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "canonical"]);
    a.bead(["sync"]);

    let make_blob = |n: u64, fill: char| {
        let ev = Event::new(&id(100 + n), "comment")
            .replica(&format!("legacy-{n:02}"))
            .data(json!({"text": (fill.to_string().repeat(2048))}))
            .json();
        let bytes = format!("{}\n", json_line(&ev));
        let oid =
            sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(bytes.as_bytes()));
        (oid, bytes.len())
    };
    let (blob_a, len_a) = make_blob(1, 'a');
    let (blob_b, len_b) = make_blob(2, 'b');
    let (blob_c, _len_c) = make_blob(3, 'c');
    let planted_tip = plant_many_legacy_folders(
        &sandbox,
        &id(1),
        &[
            ("legacy-01", blob_a.as_str()),
            ("legacy-02", blob_b.as_str()),
            ("legacy-03", blob_c.as_str()),
        ],
    );

    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let ws = machine_workspace(&sandbox, &b, "");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let limit = len_a + len_b;
    let err = with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        link.check_legacy_predecessors_with_limit(
            fetched.as_deref().unwrap(),
            &[],
            None,
            projection,
            Some(deferred),
            limit,
        )
    })
    .unwrap_err();
    assert_eq!(err.code().as_str(), "GIT_ERROR", "{err}");
    assert!(
        err.to_string().contains("exceeds the legacy scan limit"),
        "{err}"
    );
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        planted_tip
    );
}

#[test]
fn legacy_digester_caps_distinct_variants_per_id_and_handles_invalid_and_unadmitted() {
    let journal = Journal::new();
    let digester = journal.legacy_digester();
    let target = EventId::parse(&id(1)).unwrap();
    let wanted = BTreeSet::from([target]);

    let mut crowded = String::new();
    for n in 0..50 {
        let ev = Event::new(&id(1), "comment")
            .replica("legacy-box")
            .data(json!({"text": (format!("variant-{n}"))}))
            .json();
        crowded.push_str(&json_line(&ev));
        crowded.push('\n');
    }
    crowded.push_str(r#"{"v":1,"torn"#);
    let matches = digester.scan_segment(crowded.as_bytes(), &wanted);
    assert_eq!(
        matches.len(),
        2,
        "at most two distinct digests are retained"
    );
    assert!(
        matches
            .iter()
            .all(|m| m.id == target && matches!(m.kind, LegacyRecordKind::Valid { .. }))
    );

    let target_id = id(1);
    let invalid = json!({
        "v": 1,
        "id": (target_id.as_str()),
        "replica": "legacy-box",
        "deps": "not-an-array",
        "op": "comment",
        "data": {},
    });
    let invalid_bytes = format!("{}\n", json_line(&invalid));
    let invalid_matches = digester.scan_segment(invalid_bytes.as_bytes(), &wanted);
    assert_eq!(invalid_matches.len(), 1);
    assert!(matches!(
        invalid_matches[0].kind,
        LegacyRecordKind::Invalid { .. }
    ));

    let future_attempt = json!({
        "v": 1,
        "id": (target_id.as_str()),
        "replica": "legacy-box",
        "deps": [],
        "actor": {"agent": "future"},
        "op": "future_lease",
        "issue": (target_id.as_str()),
        "data": {"ttl": 60},
    });
    let attempt_bytes = format!("{}\n", json_line(&future_attempt));
    let attempt_matches = digester.scan_attempt(attempt_bytes.as_bytes(), &wanted);
    assert_eq!(attempt_matches.len(), 1);
    assert_eq!(attempt_matches[0].kind, LegacyRecordKind::Unadmitted);
}

#[test]
fn matching_records_share_the_listed_legacy_path() {
    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let mut records = String::new();
    let mut wanted = BTreeSet::new();
    for number in 1..=128 {
        let event_id = id(number);
        wanted.insert(EventId::parse(&event_id).unwrap());
        records.push_str(&json_line(
            &Event::new(&event_id, "comment")
                .replica("legacy-box")
                .json(),
        ));
        records.push('\n');
    }
    let oid = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(records.as_bytes()));
    plant_many_legacy_folders(&sandbox, &id(1), &[("legacy-box", &oid)]);
    let ws = machine_workspace(&sandbox, &a, "");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let tip = link.fetch().unwrap().unwrap();
    let files = link.legacy_entries_at(&tip).unwrap();
    let digester = Journal::new().legacy_digester();
    let evidence = link
        .scan_legacy(&tip, &files, &wanted, &digester, records.len())
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(evidence.len(), wanted.len());
    for record in evidence.values() {
        assert!(std::ptr::eq(
            record.own_segment_path.unwrap(),
            files[0].path.as_str()
        ));
    }
}

fn plant_extra_claim(
    sandbox: &Sandbox,
    base_tip: &str,
    own: &str,
    claims_listing: &str,
    extra_name: &str,
    extra_blob: &str,
) -> String {
    let raw_rows = format!("{claims_listing}\n100644 blob {extra_blob}\t{extra_name}\n");
    let mut lines: Vec<&str> = raw_rows.lines().collect();
    lines.sort_by_key(|line| line.split_once('\t').map(|(_, name)| name).unwrap_or(""));
    let claim_rows = lines.join("\n") + "\n";
    let claims_tree = sandbox.origin_plumbing(&["mktree"], Some(claim_rows.as_bytes()));
    let seg_blob = sandbox.origin_plumbing(
        &[
            "rev-parse",
            &format!("{base_tip}:events/{own}/000001.jsonl"),
        ],
        None,
    );
    let machine_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!("100644 blob {seg_blob}\t000001.jsonl\n040000 tree {claims_tree}\tclaims\n")
                .as_bytes(),
        ),
    );
    let events_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("040000 tree {machine_tree}\t{own}\n").as_bytes()),
    );
    let manifest =
        sandbox.origin_plumbing(&["rev-parse", &format!("{base_tip}:manifest.json")], None);
    let root_tree = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!("040000 tree {events_tree}\tevents\n100644 blob {manifest}\tmanifest.json\n")
                .as_bytes(),
        ),
    );
    let next_tip = sandbox.origin_plumbing(
        &["commit-tree", &root_tree, "-p", base_tip, "-m", extra_name],
        None,
    );
    sandbox.origin_plumbing(
        &["update-ref", "refs/beads/journal", &next_tip, base_tip],
        None,
    );
    next_tip
}

#[test]
fn identical_legacy_attempt_duplicate_in_canonical_claims_allows_publish_while_conflict_blocks() {
    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = a.bead(["create", "canonical"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.bead(["claim", &key]);
    a.bead(["sync"]);

    let own = a.replica_id();
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let claims_listing =
        sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events/{own}/claims")], None);
    let (claim_meta, claim_file) = claims_listing
        .lines()
        .next()
        .and_then(|line| line.split_once('\t'))
        .expect("a canonical claim entry");
    let claim_blob = claim_meta
        .split_whitespace()
        .nth(2)
        .expect("a claim blob oid");
    let claim_id = claim_file.strip_suffix(".json").expect("a .json stem");

    // 1. A byte-identical duplicate under a legacy filename in the same canonical claims/ dir
    //    changes neither placement nor replay, so publishing a new edit succeeds.
    let dup_tip = plant_extra_claim(
        &sandbox,
        &tip,
        &own,
        &claims_listing,
        "LEGACY_COPY.json",
        claim_blob,
    );
    let created = a.bead(["create", "after-identical-legacy-copy"]).unwrap();
    assert!(
        created.get("unpublished").is_none(),
        "identical legacy attempt copy must not block publication: {created:?}"
    );
    let published_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(published_tip, dup_tip);

    // 2. A conflicting payload for the same claim ID under a legacy filename still blocks publish.
    let conflicting = Event::new(claim_id, "claim")
        .replica(&own)
        .data(json!({"mode": "offline", "conflict": true}))
        .json();
    let conflict_blob = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(format!("{}\n", json_line(&conflicting)).as_bytes()),
    );
    let conflict_tip = plant_extra_claim(
        &sandbox,
        &published_tip,
        &own,
        &claims_listing,
        "LEGACY_CONFLICT.json",
        &conflict_blob,
    );
    let ws = machine_workspace(&sandbox, &a, "");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let err = with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let fetched = link.fetch()?;
        let merged = link.merge_from(fetched.as_deref(), deferred)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        link.check_legacy_predecessors(
            fetched.as_deref().unwrap(),
            &[],
            None,
            projection,
            Some(deferred),
        )
    })
    .unwrap_err();
    assert_eq!(err.code().as_str(), "REMOTE_DAMAGED", "{err}");
    let message = err.to_string();
    assert!(
        message.contains(&format!("events/{own}/claims/LEGACY_CONFLICT.json")),
        "{message}"
    );
    assert!(message.contains(claim_id), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        conflict_tip
    );
}
