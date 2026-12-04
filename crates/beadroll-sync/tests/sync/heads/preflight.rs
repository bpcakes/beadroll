//! What a publish refuses to push onto the head it merged: a tree that would drop records that
//! head holds, held back before any push, with the command that made it ending there and naming
//! the file, every entry of a name listed twice included. A file under a name no merge brings in
//! holds up nothing. What the check reads is checked for [`damage`]. A claim whose publish fails
//! before its push leaves nothing pending.

mod damage;

use std::fs;
use std::os::unix::ffi::OsStrExt;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_store::{Endpoint, claim_files, pending_dir, read_attempt, replica_id};
use beadroll_sync::{Error, Link, PublishMode, PublishOutcome, PushOutcome, locked, synchronise};
use beadroll_test_support::{Machine, Sandbox};

use super::{published, remote_commit_with};
use crate::support::{
    Gate, actor, alongside, claim_command, sandbox, workspace, workspace_with_tmp,
};

/// A store that lost published records after its merge would publish a tree without them. Each
/// such publish is held back as `Unmerged`, naming the file, and nothing is pushed: an attempt
/// replaced under its published id, an attempt file gone, a segment's complete record rewritten
/// at the same length, a segment cut short, and one gone. The next sync's merge puts back what a
/// file lost, and stops with `JOURNAL_FORK` at this machine's own record rewritten, as the
/// refusal says.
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
    // a complete record rewritten in place, its length kept; then the segment cut short, and gone
    let mut rewritten = whole.clone();
    rewritten[first_line - 2] ^= 1;
    for kept in [&rewritten[..], &whole[..0], &whole[..first_line]] {
        fs::write(&segment, kept).unwrap();
        rejected(&[], &segment_path);
    }
    fs::remove_file(&segment).unwrap();
    rejected(&[], &segment_path);
    drop(link);

    fs::write(&segment, &rewritten).unwrap();
    let forked = synchronise(&ws, &origin).unwrap_err();
    assert_eq!(forked.code(), Code::JournalFork, "{forked}");
    fs::remove_file(&segment).unwrap();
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

/// A published segment's last record that lacks only its newline is a record, as every store reads
/// it: a publish that would drop it, the store's copy cut back to the record before, is held back
/// as `Unmerged`, and nothing is pushed.
#[test]
fn a_published_record_lacking_only_its_newline_is_held_like_any_other() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, ws, _key) = published(&sandbox);
    let unended = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":1}\n{\"v\":2}"),
    );
    let machine = format!("100644 blob {unended}\t000001.jsonl\0");
    let machine = sandbox.origin_plumbing(&["mktree", "-z"], Some(machine.as_bytes()));
    let row = format!("040000 tree {machine}\t0000ab99\0");
    let head = remote_commit_with(&sandbox, row.as_bytes());
    let segment = ws.events_dir.join("0000ab99").join("000001.jsonl");

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let outcome = locked(&ws, |lock| -> Result<PublishOutcome, Error> {
        let merged = link.merge(lock, &fetched)?;
        let kept = fs::read(&segment).unwrap();
        assert!(kept.starts_with(b"{\"v\":1}\n{\"v\":2}"), "merged whole");
        fs::write(&segment, b"{\"v\":1}\n").unwrap();
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    let unmerged = PublishOutcome::Unmerged {
        path: "events/0000ab99/000001.jsonl".to_owned(),
        commit: head.clone(),
    };
    assert_eq!(outcome, unmerged);
    assert_eq!(sandbox.remote_journal(), Some(head));
}

/// An empty store's first download lists what it brings in for the publish after it, as a merge
/// into a store that holds journals does: a downloaded segment lost before that publish holds it
/// back as `Unmerged`, checked against the download's listing with no second walk, and nothing is
/// pushed.
#[test]
fn a_segment_lost_after_an_empty_stores_first_download_holds_back_its_publish() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, theirs, _key) = published(&sandbox);
    let theirs = replica_id(&theirs.settings).unwrap().unwrap();
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let ws = workspace(&b, sandbox.origin(), &[]);
    // the store holds no journal again, so its next merge is a first download
    for entry in fs::read_dir(&ws.events_dir).unwrap() {
        fs::remove_dir_all(entry.unwrap().path()).unwrap();
    }
    let head = sandbox.remote_journal().unwrap();
    let segment_path = format!("events/{theirs}/000001.jsonl");

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let outcome = locked(&ws, |lock| -> Result<PublishOutcome, Error> {
        let merged = link.merge(lock, &fetched)?;
        assert!(merged.pulled() > 0, "downloaded");
        fs::remove_file(ws.dir.join(&segment_path)).unwrap();
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    let unmerged = PublishOutcome::Unmerged {
        path: segment_path,
        commit: head.clone(),
    };
    assert_eq!(outcome, unmerged);
    assert_eq!(link.walks, 1, "checked against the download's listing");
    assert_eq!(sandbox.remote_journal(), Some(head));
}

/// A sync or a claim whose publish is held back for records the store lacks ends there, with `IO`
/// naming the file, rather than merging and failing again round after round: the merge just made
/// under the same lock would only say the same. The claim's attempt, never pushed, is dropped
/// with its receipt.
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
        // another round can be held back for a writer outside bead, so that comes first
        let outside = said.find("nothing outside bead writes").expect(&said);
        let permanent = said.find("lists the name twice").expect(&said);
        assert!(outside < permanent, "{said}");
        assert!(!said.contains("no sync will change that"), "{said}");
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
    let left: Vec<_> = fs::read_dir(pending_dir(&ws)).unwrap().collect();
    assert!(
        left.is_empty(),
        "the attempt and its receipt were dropped: {left:?}"
    );
    assert!(claim_files(&ws).unwrap().is_empty(), "and never confirmed");
}

/// A commit written on the remote that no ref reaches, so no fetch brings it: what a gitlink in
/// a published tree names.
fn unfetched(sandbox: &Sandbox) -> String {
    let empty = sandbox.origin_plumbing(&["mktree", "-z"], Some(b""));
    sandbox.origin_plumbing(&["commit-tree", &empty, "-m", "not fetched"], None)
}

/// A file under a name no merge brings in (one that is not UTF-8, a segment not named by its number,
/// an attempt not named by its id) is read by no machine but the one that wrote it, and that one
/// publishes it again: a tree without it drops nothing the others hold. The sync goes through
/// without it, as it always did, rather than stopping every other machine's publishes until it is
/// taken off the remote by hand; a gitlink there is not read either.
#[test]
fn files_under_names_no_merge_brings_in_hold_up_no_publish() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, ws, _key) = published(&sandbox);
    let base = sandbox.remote_journal().unwrap();
    let record = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{\"v\":2}\n"));
    let tree = |rows: String| sandbox.origin_plumbing(&["mktree", "-z"], Some(rows.as_bytes()));
    let id = "01999999-9999-7999-8999-999999999999";
    let elsewhere = unfetched(&sandbox);
    let claims = |name: &str, entry: &str| {
        let claims = tree(format!("{entry}\t{name}\0"));
        tree(format!("040000 tree {claims}\tclaims\0"))
    };
    let (blob, gitlink) = (
        format!("100644 blob {record}"),
        format!("160000 commit {elsewhere}"),
    );
    let unnamed: &[u8] = b"\xff";
    for (machine, folder) in [
        (tree(format!("{blob}\t000001.jsonl\0")), unnamed),
        (claims(&format!("{id}.json"), &blob), unnamed),
        (tree(format!("{gitlink}\t000001.jsonl\0")), unnamed),
        (tree(format!("{blob}\told.jsonl\0")), b"0000ab99"),
        (claims("NOT-AN-ID.json", &blob), b"0000ab99"),
    ] {
        sandbox.origin_git(["update-ref", "refs/beads/journal", &base]);
        let row = [format!("040000 tree {machine}\t").as_bytes(), folder, b"\0"].concat();
        let head = remote_commit_with(&sandbox, &row);
        let synced = synchronise(&ws, &origin).unwrap();
        let tip = synced.tip.unwrap();
        assert_eq!(sandbox.remote_journal().as_deref(), Some(tip.as_str()));
        let parent = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}^")], None);
        assert_eq!(parent, head, "a publish onto the head");
        let events = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
        assert!(!events.contains(&machine), "left out: {events}");
        let folder = std::ffi::OsStr::from_bytes(folder);
        assert!(!ws.events_dir.join(folder).exists(), "and never merged");
    }
}

/// A publish onto the head its link merged last checks it against what that merge listed, walking
/// the head's trees no second time. A head merged before another is walked again (and checked
/// against what that walk lists, as the next test shows).
#[test]
fn a_publish_onto_the_head_just_merged_walks_its_trees_no_second_time() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    a.bead(["comments", "add", &key, "to publish", "--offline"]);
    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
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
    assert_eq!(link.walks, 1);

    let fetched = link.fetch().unwrap();
    let outcome = locked(&ws, |lock| -> Result<_, Error> {
        let merged = link.merge(lock, &fetched)?;
        let stale = link.publish(lock, &earlier, "sync", &[], PublishMode::IfChanged)?;
        assert_eq!(stale.kind(), PushOutcome::Rejected, "{stale:?}");
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    assert_eq!(outcome.kind(), PushOutcome::Ok, "{outcome:?}");
    assert_eq!(link.walks, 3, "the merges, and the earlier head again");
}

/// A publish onto a head merged before the link's last merge is checked against that head's own
/// trees, walked again: a complete segment only that head holds, lost here since, holds the publish
/// back, though git would take the push as a child of the head the remote still names.
#[test]
fn a_publish_onto_a_head_merged_before_another_is_checked_against_its_own_trees() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, ws, _key) = published(&sandbox);
    let mut link = Link::new(&ws, &origin).unwrap();
    let older = link.fetch().unwrap();
    let record = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{}\n"));
    let machine = format!("100644 blob {record}\t000001.jsonl\0");
    let machine = sandbox.origin_plumbing(&["mktree", "-z"], Some(machine.as_bytes()));
    let row = format!("040000 tree {machine}\t0000ab99\0");
    let newer_commit = remote_commit_with(&sandbox, row.as_bytes());
    let newer = link.fetch().unwrap();
    let segment = ws.events_dir.join("0000ab99").join("000001.jsonl");

    let outcome = locked(&ws, |lock| -> Result<_, Error> {
        let merged_newer = link.merge(lock, &newer)?;
        assert!(segment.exists(), "the newer head's segment, merged");
        link.merge(lock, &older)?;
        fs::remove_file(&segment).unwrap();
        link.publish(lock, &merged_newer, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    let unmerged = PublishOutcome::Unmerged {
        path: "events/0000ab99/000001.jsonl".to_owned(),
        commit: newer_commit.clone(),
    };
    assert_eq!(outcome, unmerged);
    assert_eq!(sandbox.remote_journal(), Some(newer_commit));
}

/// A tree can list a name twice. The merge leaves the last entry's attempt in the store, so a tree
/// from the store would drop the first: the check takes every entry of the head the merge listed,
/// not one per name, and the publish is held back naming it. The machine folder here has a name a
/// shell would split and run: the command the refusal suggests lists the whole of `events/`, and
/// names no folder of the remote's.
#[test]
fn every_entry_of_a_name_the_head_lists_twice_is_checked() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, ws, _key) = published(&sandbox);
    let blob = |data: &[u8]| sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(data));
    let tree = |rows: String| sandbox.origin_plumbing(&["mktree", "-z"], Some(rows.as_bytes()));
    let (first, last) = (blob(b"{\"v\":2}\n"), blob(b"{\"v\":3}\n"));
    let id = "01999999-9999-7999-8999-999999999999";
    let claims = tree(format!(
        "100644 blob {first}\t{id}.json\0100644 blob {last}\t{id}.json\0"
    ));
    let listed = sandbox.origin_plumbing(&["ls-tree", &claims], None);
    assert_eq!(listed.lines().count(), 2, "{listed}");
    let machine = tree(format!("040000 tree {claims}\tclaims\0"));
    let name = "0000ab99 ;$(touch x)";
    let head = remote_commit_with(
        &sandbox,
        format!("040000 tree {machine}\t{name}\0").as_bytes(),
    );

    let error = synchronise(&ws, &origin).unwrap_err();
    assert_eq!(error.code(), Code::Io, "{error}");
    let shown = error.to_string();
    let opening = format!("nothing was published: events/{name}/claims/{id}.json on the remote");
    assert!(shown.starts_with(&opening), "{error}");
    assert!(shown.contains("lists the name twice"), "{error}");
    let listing = format!("`git ls-tree -r {head} -- events/` lists in ");
    assert!(shown.contains(&listing), "{error}");
    assert_eq!(
        shown.matches(name).count(),
        1,
        "named once, as the file: {error}"
    );
    assert_eq!(sandbox.remote_journal(), Some(head));
}

/// A claim whose publish fails before git starts its push, while it makes the commit or sets the
/// push up (here git's output files cannot be made: their directory is gone), leaves neither its
/// attempt nor its receipt: nothing was sent, so nothing is left for a later command to fence.
#[test]
fn a_claim_whose_publish_fails_before_git_starts_its_push_leaves_nothing_pending() {
    let sandbox = sandbox();
    let (a, ws, key) = published(&sandbox);
    let head = sandbox.remote_journal();
    let tmp = sandbox.root().join("git-output");
    let aside = sandbox.root().join("git-output-aside");
    fs::create_dir(&tmp).unwrap();
    for (n, failpoint) in ["publish.before", "push.before"].into_iter().enumerate() {
        let publishing = Gate::new(&sandbox, &format!("claim-publishing-{n}"));
        let faults = publishing.at(failpoint);
        let paused =
            workspace_with_tmp(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)], &tmp);
        let (claimed, met) = alongside(
            || claim_command(&paused, &actor(&a), &key),
            |done| publishing.meet(done, || fs::rename(&tmp, &aside).unwrap()),
        );
        assert_eq!(met, Some(()), "{failpoint}");
        fs::rename(&aside, &tmp).unwrap();
        let error = claimed.unwrap_err();
        assert_eq!(error.code(), Code::Io, "{failpoint}: {error}");
        let named = error.to_string().contains(tmp.to_str().unwrap());
        assert!(named, "{failpoint}: {error}");
        assert_eq!(sandbox.remote_journal(), head, "{failpoint}");
        let left: Vec<_> = fs::read_dir(pending_dir(&ws)).unwrap().collect();
        assert!(left.is_empty(), "{failpoint}: {left:?}");
        assert!(
            claim_files(&ws).unwrap().is_empty(),
            "{failpoint}: never confirmed"
        );
    }
}
