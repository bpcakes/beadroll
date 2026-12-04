//! What a publish refuses to push onto the head it merged: a tree that would drop records that
//! head holds, held back before any push, with the command that made it ending there and naming
//! the file, a name that is not UTF-8 included. The blobs this check reads are checked against
//! their names, and one missing is damage the command recovers from.

use std::fs;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_store::{Endpoint, Workspace, claim_files, read_attempt, replica_id};
use beadroll_sync::{Error, Link, PublishMode, PublishOutcome, PushOutcome, locked, synchronise};

use super::{published, remote_commit_with};
use crate::support::{Gate, actor, alongside, claim_command, pending_ids, sandbox, workspace};

/// A store that lost published records after its merge would publish a tree without them. Each
/// such publish is held back as `Unmerged`, naming the file, and nothing is pushed: an attempt
/// replaced under its published id, an attempt file gone, and a segment cut short. The next
/// sync's merge puts the records back.
#[test]
fn a_publish_that_would_drop_published_records_is_held_back_before_any_push() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    claim_command(&ws, &actor(&a), &key).unwrap();
    a.bead(["comments", "add", &key, "a second line"]);
    let head = sandbox.remote_journal().unwrap();
    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let merged = locked(&ws, |lock| link.merge(lock, &fetched)).unwrap();
    let mut rejected = |pending: &[Value], path: &str| {
        let outcome = locked(&ws, |lock| {
            link.publish(lock, &merged, "sync", pending, PublishMode::Fence)
        })
        .unwrap();
        let unmerged = PublishOutcome::Unmerged {
            path: path.to_owned(),
            commit: head.clone(),
        };
        assert_eq!(outcome, unmerged);
        assert_eq!(outcome.kind(), PushOutcome::Refused);
        assert_eq!(sandbox.remote_journal().as_deref(), Some(head.as_str()));
    };

    let claim = claim_files(&ws).unwrap()[0].clone();
    let claim_path = claim.strip_prefix(&ws.dir).unwrap().to_str().unwrap();
    let mut colliding = read_attempt(&claim, None);
    let Value::Object(event) = &mut colliding[0] else {
        panic!("a claim event")
    };
    event.insert("actor".into(), Value::from("someone else"));
    rejected(&colliding, claim_path);

    let accepted = fs::read(&claim).unwrap();
    fs::remove_file(&claim).unwrap();
    rejected(&[], claim_path);
    fs::write(&claim, &accepted).unwrap();

    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment_path = format!("events/{me}/000001.jsonl");
    let segment = ws.dir.join(&segment_path);
    let whole = fs::read(&segment).unwrap();
    let first_line = whole.iter().position(|b| *b == b'\n').unwrap() + 1;
    assert!(first_line < whole.len(), "more than one record");
    for kept in [0, first_line] {
        fs::write(&segment, &whole[..kept]).unwrap();
        rejected(&[], &segment_path);
    }
    drop(link);

    let synced = synchronise(&ws, &origin).unwrap();
    assert_eq!(fs::read(&segment).unwrap(), whole, "the merge put it back");
    assert_eq!(synced.tip.as_deref(), Some(head.as_str()));
    assert_eq!(synced.pushed, 0);
}

/// A published segment with no complete record is never written to a store, so a tree without it
/// drops nothing: the publish after its merge goes through.
#[test]
fn a_published_segment_with_no_complete_record_holds_up_no_publish() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let torn = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":1,\"incomplete\""),
    );
    let machine = format!("100644 blob {torn}\t000001.jsonl\n");
    let machine = sandbox.origin_plumbing(&["mktree"], Some(machine.as_bytes()));
    let row = format!("040000 tree {machine}\t0000ab99\0");
    let head = remote_commit_with(&sandbox, row.as_bytes());

    a.bead(["comments", "add", &key, "to publish", "--offline"]);
    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    assert_eq!(fetched.commit_oid(), Some(head.as_str()));
    let outcome = locked(&ws, |lock| -> Result<PublishOutcome, Error> {
        let merged = link.merge(lock, &fetched)?;
        assert!(!ws.events_dir.join("0000ab99/000001.jsonl").exists());
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    assert_eq!(outcome.kind(), PushOutcome::Ok, "{outcome:?}");
    assert_eq!(outcome.tip(), sandbox.remote_journal().as_deref());
    assert_ne!(outcome.tip(), Some(head.as_str()));
}

/// The preflight reads blobs from `sync.git`, where a loose object can hold another blob's content
/// that git reads back without a word. One there that would make a cut-short segment look whole
/// is `SYNC_REPO_DAMAGED`, and nothing is pushed.
#[test]
fn a_blob_whose_content_is_not_its_own_holds_up_the_publish_as_damage() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    // two records written together, so the segment holding only the first was never published
    a.bead(["comments", "add", &key, "one", "--offline"]);
    a.bead(["comments", "add", &key, "two", "--offline"]);
    a.bead(["sync"]);
    let head = sandbox.remote_journal().unwrap();
    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment = ws.events_dir.join(&me).join("000001.jsonl");
    let whole = fs::read(&segment).unwrap();
    let last_line = whole[..whole.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let error = locked(&ws, |lock| -> Result<PublishOutcome, Error> {
        let merged = link.merge(lock, &fetched)?;
        fs::write(&segment, &whole[..last_line]).unwrap();
        // the cut-short segment's blob, planted with the whole segment's content
        let scratch = sandbox.root().join("scratch.git");
        beadroll_test_support::git(["init", "-q", "--bare", scratch.to_str().unwrap()], None);
        let at = |git_dir: &std::path::Path, oid: &str| {
            git_dir.join("objects").join(&oid[..2]).join(&oid[2..])
        };
        let short = beadroll_test_support::git(["hash-object", segment.to_str().unwrap()], None);
        let copy = sandbox.root().join("whole.jsonl");
        fs::write(&copy, &whole).unwrap();
        let long = beadroll_test_support::git(
            [
                "--git-dir",
                scratch.to_str().unwrap(),
                "hash-object",
                "-w",
                copy.to_str().unwrap(),
            ],
            None,
        );
        let planted = at(link.git_dir(), short.trim());
        assert!(!planted.exists(), "never written to sync.git");
        fs::create_dir_all(planted.parent().unwrap()).unwrap();
        fs::copy(at(&scratch, long.trim()), &planted).unwrap();
        link.publish(lock, &merged, "sync", &[], PublishMode::Fence)
    })
    .unwrap_err();
    assert_eq!(error.code(), Code::SyncRepoDamaged, "{error}");
    assert_eq!(sandbox.remote_journal(), Some(head));
}

/// A sync or a claim whose publish is held back for records the store lacks ends there, with `IO`
/// naming the file, rather than merging and failing again round after round: the merge just made
/// under the same lock would only say the same. The claim's attempt, never pushed, is dropped.
#[test]
fn a_round_whose_publish_would_drop_records_ends_naming_the_file() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    a.bead(["comments", "add", &key, "a second record"]);
    let head = sandbox.remote_journal();
    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment_path = format!("events/{me}/000001.jsonl");
    let segment = ws.dir.join(&segment_path);
    let whole = fs::read(&segment).unwrap();
    let first_line = whole.iter().position(|b| *b == b'\n').unwrap() + 1;
    let cut = || fs::write(&segment, &whole[..first_line]).unwrap();
    let said_of = |error: &Error| {
        assert_eq!(error.code(), Code::Io, "{error}");
        let said = error.to_string();
        assert!(said.starts_with("nothing was published: "), "{said}");
        assert!(said.contains(&segment_path), "{said}");
    };

    let publishing = Gate::new(&sandbox, "sync-publishing");
    let backoff = Gate::new(&sandbox, "sync-backoff");
    let faults = format!(
        "publish.before={};backoff={}",
        publishing.action(),
        backoff.action()
    );
    let paused = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (synced, met) = alongside(
        || synchronise(&paused, &origin),
        |done| (publishing.meet(done, cut), backoff.meet(done, || ())),
    );
    said_of(&synced.unwrap_err());
    assert_eq!(met, (Some(()), None), "one round, and no other");
    assert_eq!(sandbox.remote_journal(), head);

    synchronise(&ws, &origin).unwrap();
    assert_eq!(fs::read(&segment).unwrap(), whole, "the merge put it back");
    let claiming = Gate::new(&sandbox, "claim-publishing");
    let faults = format!("publish.before={}", claiming.action());
    let paused = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (claimed, met) = alongside(
        || claim_command(&paused, &actor(&a), &key),
        |done| claiming.meet(done, cut),
    );
    said_of(&claimed.unwrap_err());
    assert_eq!(met, Some(()));
    assert_eq!(sandbox.remote_journal(), head);
    assert!(pending_ids(&ws).is_empty(), "the attempt was dropped");
    assert!(claim_files(&ws).unwrap().is_empty(), "and never confirmed");
}

/// How many sync repositories set aside as damaged are kept beside `ws`'s.
fn damaged(ws: &Workspace) -> usize {
    let names = fs::read_dir(&ws.dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name());
    names
        .filter(|name| name.to_string_lossy().starts_with("sync.git.damaged-"))
        .count()
}

/// A journal file the merged head holds under a name that is not UTF-8 is never brought into a
/// store, so a tree from the store would drop it: a segment with records, or an attempt. The sync
/// ends naming it as git quotes it, and nothing is pushed. A gitlink where such a segment goes
/// names a commit no fetch brings: its read fails `GIT_ERROR`, as the merge's does where the name
/// is UTF-8, and `sync.git` is kept.
#[test]
fn records_under_a_name_that_is_not_utf8_are_never_published_over() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, ws, _key) = published(&sandbox);
    let base = sandbox.remote_journal().unwrap();
    let record = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{\"v\":2}\n"));
    let tree = |rows: String| sandbox.origin_plumbing(&["mktree", "-z"], Some(rows.as_bytes()));
    let id = "01999999-9999-7999-8999-999999999999";
    let segment = tree(format!("100644 blob {record}\t000001.jsonl\0"));
    let claims = tree(format!("100644 blob {record}\t{id}.json\0"));
    let attempt = tree(format!("040000 tree {claims}\tclaims\0"));
    let empty = tree(String::new());
    let elsewhere = sandbox.origin_plumbing(&["commit-tree", &empty, "-m", "not fetched"], None);
    let gitlink = tree(format!("160000 commit {elsewhere}\t000001.jsonl\0"));
    let segment_path = "\"events/\\377/000001.jsonl\"";
    for (machine, code, path) in [
        (segment, Code::Io, segment_path.to_owned()),
        (
            attempt,
            Code::Io,
            format!("\"events/\\377/claims/{id}.json\""),
        ),
        (gitlink, Code::GitError, elsewhere),
    ] {
        sandbox.origin_git(["update-ref", "refs/beads/journal", &base]);
        let row = [format!("040000 tree {machine}\t").as_bytes(), b"\xff\0"].concat();
        let head = remote_commit_with(&sandbox, &row);
        let error = synchronise(&ws, &origin).unwrap_err();
        assert_eq!(error.code(), code, "{error}");
        let said = error.to_string();
        assert!(said.contains(&path), "{said}");
        if code == Code::Io {
            let opening = format!("nothing was published: {path} on the remote");
            assert!(said.starts_with(&opening), "{said}");
        }
        assert_eq!(sandbox.remote_journal(), Some(head));
        assert_eq!(damaged(&ws), 0, "sync.git kept");
    }
}

/// A publish onto the head its link merged last checks it against what that merge listed, walking
/// the head's trees no second time. A head merged before another is walked again, never checked
/// against the other's listing.
#[test]
fn a_publish_onto_the_head_just_merged_walks_its_trees_no_second_time() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    a.bead(["comments", "add", &key, "to publish", "--offline"]);
    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let first = fetched.commit_oid().unwrap().to_owned();
    let earlier = locked(&ws, |lock| -> Result<_, Error> {
        let merged = link.merge(lock, &fetched)?;
        let record = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{}\n"));
        let machine = format!("100644 blob {record}\t000001.jsonl\0");
        let machine = sandbox.origin_plumbing(&["mktree", "-z"], Some(machine.as_bytes()));
        remote_commit_with(
            &sandbox,
            format!("040000 tree {machine}\t0000ab99\0").as_bytes(),
        );
        Ok(merged)
    })
    .unwrap();
    assert_eq!(link.walked, std::slice::from_ref(&first));

    let fetched = link.fetch().unwrap();
    let second = fetched.commit_oid().unwrap().to_owned();
    let outcome = locked(&ws, |lock| -> Result<_, Error> {
        let merged = link.merge(lock, &fetched)?;
        let stale = link.publish(lock, &earlier, "sync", &[], PublishMode::IfChanged)?;
        assert_eq!(stale.kind(), PushOutcome::Rejected, "{stale:?}");
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    assert_eq!(outcome.kind(), PushOutcome::Ok, "{outcome:?}");
    assert_eq!(link.walked, [first.clone(), second, first]);
}

/// A blob made for the tree to publish that `sync.git` lacks by the time the preflight reads it,
/// as a prune racing the publish would leave, is `SYNC_REPO_DAMAGED`, not a `GIT_ERROR`: a sync and
/// a claim each make `sync.git` again and publish, and the claim leaves no pending attempt.
#[test]
fn a_blob_of_the_tree_to_publish_gone_before_its_check_is_damage_the_command_recovers_from() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment = ws.events_dir.join(&me).join("000001.jsonl");
    // the outgoing segment holds a record the published one lacks: its blob, loose in `sync.git`
    let remove_ours = || {
        let oid = beadroll_test_support::git(["hash-object", segment.to_str().unwrap()], None);
        let oid = oid.trim();
        let objects = ws.dir.join("sync.git").join("objects");
        fs::remove_file(objects.join(&oid[..2]).join(&oid[2..])).unwrap();
    };
    let paused = |gate: &Gate| {
        let faults = gate.at("publish.preflight");
        workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)])
    };

    let head = sandbox.remote_journal();
    a.bead(["comments", "add", &key, "to publish", "--offline"]);
    let syncing = Gate::new(&sandbox, "sync-preflight");
    let paused_sync = paused(&syncing);
    let (synced, met) = alongside(
        || synchronise(&paused_sync, &origin),
        |done| syncing.meet(done, remove_ours),
    );
    let synced = synced.unwrap();
    assert_eq!(met, Some(()));
    assert_eq!(damaged(&ws), 1, "sync.git was made again");
    assert_ne!(synced.tip, head);
    assert_eq!(synced.tip, sandbox.remote_journal());

    a.bead(["comments", "add", &key, "with the claim", "--offline"]);
    let claiming = Gate::new(&sandbox, "claim-preflight");
    let paused_claim = paused(&claiming);
    let (claimed, met) = alongside(
        || claim_command(&paused_claim, &actor(&a), &key),
        |done| claiming.meet(done, remove_ours),
    );
    claimed.unwrap();
    assert_eq!(met, Some(()));
    assert_eq!(damaged(&ws), 2, "sync.git was made again");
    assert!(pending_ids(&ws).is_empty(), "no attempt left pending");
    assert_eq!(claim_files(&ws).unwrap().len(), 1, "the claim, confirmed");
}
