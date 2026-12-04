//! The heads a link hands out: a merge takes only a head its own link fetched, and a publish only
//! one it merged, each under the store lock of the link's own workspace handle. The coordination
//! ref is read through an annotated tag to its commit, and a ref that names no commit fails the
//! fetch. A publish that would drop records the merged head holds is held back before any push,
//! checking the blobs it reads against their names, and the command that made it ends saying
//! which file. Published names reach the tree byte for byte.

use std::fs;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_store::{Endpoint, Workspace, claim_files, read_attempt, replica_id};
use beadroll_sync::{
    Error, Link, PublishMode, PublishOutcome, PushOutcome, locked, settle_pending, synchronise,
};
use beadroll_test_support::{Machine, Sandbox};

use crate::support::{
    Gate, actor, alongside, claim_command, pending_ids, sandbox, text, workspace,
};

/// Machine a's tracker with issue x, published: a, its store opened here, and x's key.
fn published(sandbox: &Sandbox) -> (Machine, Workspace, String) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("a create")["id"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    assert!(sandbox.remote_journal().is_some(), "the create published");
    (a, ws, key)
}

/// A commit on the remote's head with `rows` (`ls-tree -z` entries, each ending in NUL) added to
/// its `events/`, written there by hand; the ref is moved to it.
fn remote_commit_with(sandbox: &Sandbox, rows: &str) -> String {
    let base = sandbox.remote_journal().expect("a head");
    let events = sandbox.origin_plumbing(&["ls-tree", "-z", &format!("{base}:events")], None);
    let events = format!("{events}{rows}");
    let events = sandbox.origin_plumbing(&["mktree", "-z"], Some(events.as_bytes()));
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{base}:manifest.json")], None);
    let top = format!("040000 tree {events}\tevents\0100644 blob {manifest}\tmanifest.json\0");
    let top = sandbox.origin_plumbing(&["mktree", "-z"], Some(top.as_bytes()));
    let commit =
        sandbox.origin_plumbing(&["commit-tree", &top, "-p", &base, "-m", "by hand"], None);
    sandbox.origin_git(["update-ref", "refs/beads/journal", &commit, &base]);
    commit
}

/// A tag object of `kind` for `oid`, written on the remote; its name.
fn remote_tag(sandbox: &Sandbox, oid: &str, kind: &str) -> String {
    let tag = format!(
        "object {oid}\ntype {kind}\ntag by-hand\ntagger t <t@example.invalid> 0 +0000\n\nx\n"
    );
    sandbox.origin_plumbing(
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        Some(tag.as_bytes()),
    )
}

/// A head belongs to the link that made it, as that link's `sync.git` is now, and is taken under
/// the lock of the link's own workspace handle. Anything else is `IO`, and nothing is pushed.
#[test]
fn a_head_is_taken_only_from_its_own_link_under_its_own_lock_and_not_after_a_rebuild() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, _key) = published(&sandbox);
    let head = sandbox.remote_journal();
    let mut link = Link::new(&ws, &origin).unwrap();
    let mut other = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let merged = locked(&ws, |lock| link.merge(lock, &fetched)).unwrap();
    let io = |error: Error| assert_eq!(error.code(), Code::Io, "{error}");
    let fence = PublishMode::Fence;

    // another link of the same store
    locked(&ws, |lock| -> Result<(), Error> {
        io(other.merge(lock, &fetched).unwrap_err());
        io(other
            .publish(lock, &merged, "sync", &[], fence)
            .unwrap_err());
        io(settle_pending(lock, &mut other, &merged).unwrap_err());
        Ok(())
    })
    .unwrap();

    // the lock of another handle on the same store
    let handle = workspace(&a, sandbox.origin(), &[]);
    locked(&handle, |lock| -> Result<(), Error> {
        io(link.merge(lock, &fetched).unwrap_err());
        io(link.publish(lock, &merged, "sync", &[], fence).unwrap_err());
        io(link.maintain(lock).unwrap_err());
        io(link.rebuild(lock).unwrap_err());
        Ok(())
    })
    .unwrap();

    // its own link, once `sync.git` was made again: what it fetches and merges then is taken
    locked(&ws, |lock| -> Result<(), Error> {
        link.rebuild(lock)?;
        io(link.merge(lock, &fetched).unwrap_err());
        io(link.publish(lock, &merged, "sync", &[], fence).unwrap_err());
        assert_eq!(sandbox.remote_journal(), head, "nothing was pushed");
        let fetched = link.fetch()?;
        let merged = link.merge(lock, &fetched)?;
        let outcome = link.publish(lock, &merged, "sync", &[], fence)?;
        assert_eq!(outcome.kind(), PushOutcome::Ok, "{outcome:?}");
        assert_eq!(outcome.tip(), sandbox.remote_journal().as_deref());
        Ok(())
    })
    .unwrap();
    assert_ne!(sandbox.remote_journal(), head, "the fence was pushed");
}

/// An annotated tag at the coordination ref is read through to its commit: the fetch gives both,
/// a publish with nothing to say leaves the tag, and one with something is a child of the commit.
#[test]
fn an_annotated_tag_at_the_coordination_ref_is_read_through_to_its_commit() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let commit = sandbox.remote_journal().unwrap();
    let tag = remote_tag(&sandbox, &commit, "commit");
    let tag_of_tag = remote_tag(&sandbox, &tag, "tag");
    sandbox.origin_git(["update-ref", "refs/beads/journal", &tag_of_tag, &commit]);

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    assert_eq!(fetched.ref_oid(), Some(tag_of_tag.as_str()));
    assert_eq!(fetched.commit_oid(), Some(commit.as_str()));
    let outcome = locked(&ws, |lock| -> Result<PublishOutcome, Error> {
        let merged = link.merge(lock, &fetched)?;
        assert_eq!(merged.pulled(), 0);
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    let unchanged = PublishOutcome::Unchanged {
        tip: tag_of_tag.clone(),
        commit: commit.clone(),
    };
    assert_eq!(outcome, unchanged);
    drop(link);

    let quiet = synchronise(&ws, &origin).unwrap();
    assert_eq!((quiet.pulled, quiet.pushed), (0, 0));
    assert_eq!(quiet.tip.as_deref(), Some(tag_of_tag.as_str()));

    a.bead(["comments", "add", &key, "past the tag", "--offline"]);
    let advanced = synchronise(&ws, &origin).unwrap();
    let tip = advanced.tip.expect("a published commit");
    assert_eq!(sandbox.remote_journal().as_deref(), Some(tip.as_str()));
    let parent = sandbox.origin_git(["rev-parse", &format!("{tip}^")]);
    assert_eq!(parent.trim(), commit);
}

/// A coordination ref that names a tree, or a tag of a tree or of a blob, is no journal: the fetch
/// fails `GIT_ERROR`, saying what it found, before anything is merged or pushed onto it.
#[test]
fn a_coordination_ref_that_names_no_commit_fails_the_fetch() {
    let sandbox = sandbox();
    let (_a, ws, _key) = published(&sandbox);
    let commit = sandbox.remote_journal().unwrap();
    let tree = sandbox.origin_plumbing(&["rev-parse", &format!("{commit}^{{tree}}")], None);
    let blob = sandbox.origin_plumbing(&["rev-parse", &format!("{commit}:manifest.json")], None);
    let tree_tag = remote_tag(&sandbox, &tree, "tree");
    let blob_tag = remote_tag(&sandbox, &blob, "blob");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin())).unwrap();
    for (named, kind) in [(&tree, "tree"), (&tree_tag, "tree"), (&blob_tag, "blob")] {
        sandbox.origin_git(["update-ref", "refs/beads/journal", named]);
        let error = link.fetch().unwrap_err();
        assert_eq!(error.code(), Code::GitError, "{error}");
        let said = error.to_string();
        assert!(
            said.contains(&format!("names a {kind} ({named}), not a commit")),
            "{said}"
        );
    }
    // and the journal again, once the ref names it
    sandbox.origin_git(["update-ref", "refs/beads/journal", &commit]);
    assert_eq!(link.fetch().unwrap().commit_oid(), Some(commit.as_str()));
}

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
        assert_eq!(outcome.kind(), PushOutcome::Rejected);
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
    let head = remote_commit_with(&sandbox, &format!("040000 tree {machine}\t0000ab99\0"));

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

/// What the remote's `events/` holds: each entry's name, as its bytes, with its object.
fn remote_events(sandbox: &Sandbox) -> Vec<(Vec<u8>, String)> {
    let head = sandbox.remote_journal().expect("a head");
    let listed = sandbox.origin_plumbing(&["ls-tree", "-z", &format!("{head}:events")], None);
    listed
        .split('\0')
        .filter(|row| !row.is_empty())
        .map(|row| {
            let (meta, name) = row.split_once('\t').expect("a tab");
            let oid = meta.rsplit(' ').next().expect("an object");
            (name.as_bytes().to_vec(), oid.to_owned())
        })
        .collect()
}

/// A published machine directory keeps its name through a merge and the publishes after it, byte
/// for byte: one that begins with a double quote (which a line of git's tree input would unquote)
/// and one holding a newline (which would end that line).
#[test]
fn published_machine_names_reach_the_next_tree_byte_for_byte() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let record = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{\"v\":2}\n"));
    let machine = format!("100644 blob {record}\t000001.jsonl\0");
    let machine = sandbox.origin_plumbing(&["mktree", "-z"], Some(machine.as_bytes()));
    let odd = ["\"quoted\"", "new\nline"];
    let rows: String = odd
        .iter()
        .map(|name| format!("040000 tree {machine}\t{name}\0"))
        .collect();
    remote_commit_with(&sandbox, &rows);
    let before = remote_events(&sandbox);

    a.bead(["comments", "add", &key, "after the odd names", "--offline"]);
    let synced = synchronise(&ws, &origin).unwrap();
    assert_eq!((synced.pulled > 0, synced.pushed), (true, 1));
    for name in odd {
        let local = ws.events_dir.join(name).join("000001.jsonl");
        assert_eq!(fs::read(local).unwrap(), b"{\"v\":2}\n", "{name:?}");
    }
    let after = remote_events(&sandbox);
    for name in odd {
        let entry = |events: &[(Vec<u8>, String)]| {
            events
                .iter()
                .find(|(listed, _)| listed == name.as_bytes())
                .cloned()
        };
        assert_eq!(entry(&after), entry(&before), "{name:?}");
        assert_eq!(entry(&after).map(|(_, oid)| oid), Some(machine.clone()));
    }
    assert_eq!(after.len(), before.len(), "{after:?}");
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
