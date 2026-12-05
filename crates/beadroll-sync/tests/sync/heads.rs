//! The heads a link hands out: a merge takes only a head its own link fetched, and a publish only
//! one it merged, each under the store lock of the link's own workspace handle, whether the head
//! has a tip or says nobody has published. The coordination
//! ref is read through an annotated tag to its commit, and a ref that names no commit fails the
//! fetch. Published names reach the tree byte for byte, and a pending attempt's name with a NUL is
//! refused. A settling fence held back keeps the attempt it would settle, as a claim whose push
//! failed once started keeps its own. What a publish refuses to push onto the head it merged is
//! [`preflight`]'s, and what a link with no persistent git reads is [`standalone`]'s.

mod preflight;
mod standalone;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_store::{Endpoint, Workspace, claim_files, pending_dir, read_attempt, replica_id};
use beadroll_sync::{
    Error, Link, PublishMode, PublishOutcome, PushOutcome, locked, settle_pending, synchronise,
};
use beadroll_test_support::{Machine, Sandbox};

use self::standalone::without_kept_gits;
use crate::support::{actor, claim_command, sandbox, text, workspace};

/// Machine a's tracker with issue x, published: a, its store opened here, and x's key.
fn published(sandbox: &Sandbox) -> (Machine, Workspace, String) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("a create")["id"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    assert!(sandbox.remote_journal().is_some(), "the create published");
    (a, ws, key)
}

/// A commit on the remote's head with `rows` (`ls-tree -z` entries, each ending in NUL, their
/// names any bytes) added to its `events/`, written there by hand; the ref is moved to it.
fn remote_commit_with(sandbox: &Sandbox, rows: &[u8]) -> String {
    let base = sandbox.remote_journal().expect("a head");
    let events = sandbox.origin_plumbing(&["ls-tree", "-z", &format!("{base}:events")], None);
    let events = [events.as_bytes(), rows].concat();
    let events = sandbox.origin_plumbing(&["mktree", "-z"], Some(&events));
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

    // the lock of another handle on the same store, which settles nothing: a pending pair that
    // reads as no attempt, which a sweep would remove, stays
    let junk = [
        pending_dir(&ws).join("junk.json"),
        pending_dir(&ws).join("junk.command"),
    ];
    fs::create_dir_all(pending_dir(&ws)).unwrap();
    for file in &junk {
        fs::write(file, b"not an attempt").unwrap();
    }
    let handle = workspace(&a, sandbox.origin(), &[]);
    locked(&handle, |lock| -> Result<(), Error> {
        io(settle_pending(lock, &mut link, &merged).unwrap_err());
        assert!(junk.iter().all(|file| file.exists()), "nothing was swept");
        io(link.merge(lock, &fetched).unwrap_err());
        io(link.publish(lock, &merged, "sync", &[], fence).unwrap_err());
        io(link.maintain(lock).unwrap_err());
        io(link.rebuild(lock).unwrap_err());
        Ok(())
    })
    .unwrap();
    junk.iter().for_each(|file| fs::remove_file(file).unwrap());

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

/// A head that says nobody has published belongs to its link as one with a tip does: another link
/// of the store takes neither the fetched nor the merged one, nor does its own link once `sync.git`
/// was made again (`IO`). Nothing is pushed, and the coordination ref stays absent.
#[test]
fn an_absent_head_is_taken_only_from_its_own_link_and_not_after_a_rebuild() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex", "--offline"]);
    a.bead(["create", "x", "--offline"]).expect("a create");
    let ws = workspace(&a, sandbox.origin(), &[]);
    let mut link = Link::new(&ws, &origin).unwrap();
    let mut other = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    assert!(fetched.tip().is_none(), "nobody has published");
    let merged = locked(&ws, |lock| link.merge(lock, &fetched)).unwrap();
    let io = |error: Error| assert_eq!(error.code(), Code::Io, "{error}");
    let fence = PublishMode::Fence;

    locked(&ws, |lock| -> Result<(), Error> {
        io(other.merge(lock, &fetched).unwrap_err());
        io(other
            .publish(lock, &merged, "sync", &[], fence)
            .unwrap_err());
        link.rebuild(lock)?;
        io(link.merge(lock, &fetched).unwrap_err());
        io(link.publish(lock, &merged, "sync", &[], fence).unwrap_err());
        Ok(())
    })
    .unwrap();
    assert_eq!(sandbox.remote_journal(), None, "nothing was pushed");
}

/// An annotated tag at the coordination ref is read through to its commit: the fetch gives both,
/// read through a persistent git or standalone, a publish with nothing to say leaves the tag, and
/// one with something is a child of the commit.
#[test]
fn an_annotated_tag_at_the_coordination_ref_is_read_through_to_its_commit() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let commit = sandbox.remote_journal().unwrap();
    let tag = remote_tag(&sandbox, &commit, "commit");
    let tag_of_tag = remote_tag(&sandbox, &tag, "tag");
    sandbox.origin_git(["update-ref", "refs/beads/journal", &tag_of_tag, &commit]);

    // read standalone too, with no persistent git to answer
    let (refusing, gits) = without_kept_gits(&sandbox, &a, "");
    let standalone = Link::new(&refusing, &origin).unwrap().fetch().unwrap();
    assert_eq!(standalone.ref_oid(), Some(tag_of_tag.as_str()));
    assert_eq!(standalone.commit_oid(), Some(commit.as_str()));
    assert!(gits().lines().any(|line| line == "refused cat-file"));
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
    remote_commit_with(&sandbox, rows.as_bytes());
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

/// A journal file in the store whose path is not UTF-8, which bead never writes and a merge never
/// brings in, fails the merge with `VALIDATION` naming it, before anything is hashed or pushed:
/// read as text, it would be published under a name that is not its own. A filesystem that refuses
/// such a name (`EILSEQ`, as APFS does) holds no such file, and leaves nothing to check.
#[test]
fn a_store_journal_whose_name_is_not_utf8_fails_the_merge_before_any_push() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (_a, ws, _key) = published(&sandbox);
    let odd = ws.events_dir.join(OsStr::from_bytes(b"n\xff\nx"));
    match fs::create_dir(&odd) {
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error()) => {
            return;
        }
        made => made.unwrap(),
    }
    fs::write(odd.join("000001.jsonl"), b"{}\n").unwrap();
    let head = sandbox.remote_journal();

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let Err(error) = locked(&ws, |lock| link.merge(lock, &fetched)) else {
        panic!("the merge took a name that is not UTF-8");
    };
    assert_eq!(error.code(), Code::Validation, "{error}");
    assert!(error.to_string().contains(r"n\xFF\nx"), "{error}");
    assert_eq!(sandbox.remote_journal(), head);
}

/// A pending attempt's place in the tree is made from its first event's replica and id, which
/// never touch the filesystem. One whose id holds a NUL, which would end its tree entry there and
/// start another of the event's making, is refused (`VALIDATION`) and nothing is pushed.
#[test]
fn a_pending_attempt_whose_name_holds_a_nul_is_refused_before_any_push() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    claim_command(&ws, &actor(&a), &key).unwrap();
    let head = sandbox.remote_journal().unwrap();
    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment = format!("{head}:events/{me}/000001.jsonl");
    let segment = sandbox.origin_plumbing(&["rev-parse", &segment], None);
    let mut forged = read_attempt(&claim_files(&ws).unwrap()[0], None);
    let Value::Object(event) = &mut forged[0] else {
        panic!("a claim event")
    };
    let id = format!("x\0100644 blob {}\tforged", segment.trim());
    event.insert("id".into(), Value::from(id.as_str()));

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let error = locked(&ws, |lock| {
        let merged = link.merge(lock, &fetched)?;
        link.publish(lock, &merged, "claim", &forged, PublishMode::IfChanged)
    })
    .unwrap_err();
    assert_eq!(error.code(), Code::Validation, "{error}");
    assert!(error.to_string().contains("a name holds a NUL"), "{error}");
    assert_eq!(sandbox.remote_journal(), Some(head));
}

/// A fence that would settle an earlier attempt, held back for records the store lost after its
/// merge, keeps that attempt and its receipt: the attempt may still land, and only a fence that
/// lands settles it. The error names the file, and nothing is pushed.
#[test]
fn a_held_back_fence_keeps_the_attempt_it_would_settle() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    a.bead(["comments", "add", &key, "a second record"]);
    // every publish fails as if the remote never answered, so the claim's attempt stays pending
    let faults = "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip";
    let unanswered = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", faults)]);
    let _ = claim_command(&unanswered, &actor(&a), &key);
    let names = || {
        let mut names: Vec<_> = fs::read_dir(pending_dir(&ws))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let pending = names();
    assert_eq!(pending.len(), 2, "the attempt and its receipt: {pending:?}");
    let head = sandbox.remote_journal();
    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment_path = format!("events/{me}/000001.jsonl");
    let segment = ws.dir.join(&segment_path);
    let whole = fs::read(&segment).unwrap();
    let first_line = whole.iter().position(|b| *b == b'\n').unwrap() + 1;
    assert!(first_line < whole.len(), "more than one record");

    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let error = locked(&ws, |lock| {
        let merged = link.merge(lock, &fetched)?;
        fs::write(&segment, &whole[..first_line]).unwrap();
        settle_pending(lock, &mut link, &merged)
    })
    .unwrap_err();
    assert_eq!(error.code(), Code::Io, "{error}");
    let said = error.to_string();
    assert!(said.starts_with("nothing was published: "), "{said}");
    assert!(said.contains(&segment_path), "{said}");
    assert!(said.contains("JOURNAL_FORK"), "{said}");
    assert_eq!(sandbox.remote_journal(), head);
    assert_eq!(names(), pending);
}

/// A claim whose push fails once git started it, other than by the remote's silence, may still
/// have landed: it keeps its attempt and receipt for a later fence to settle, and fails with the
/// failure's code. `publish.result` stands in for the push here; the unit tests of `publish` show
/// which push failures come to this.
#[test]
fn a_claim_whose_push_fails_once_started_keeps_its_attempt_and_receipt() {
    let sandbox = sandbox();
    let (a, ws, key) = published(&sandbox);
    let failing = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "publish.result@always=error(IO)")],
    );
    let error = claim_command(&failing, &actor(&a), &key).unwrap_err();
    assert_eq!(error.code(), Code::Io, "{error}");
    let mut kept: Vec<_> = fs::read_dir(pending_dir(&ws))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    kept.sort();
    let extensions: Vec<_> = kept.iter().filter_map(|path| path.extension()).collect();
    assert_eq!(extensions, ["command", "json"], "{kept:?}");
    assert_eq!(kept[0].file_stem(), kept[1].file_stem());
}

/// A publish lands only while the remote's ref names the head its merge read. A remote rewound
/// since, to an ancestor of that head, would take the commit as a fast-forward of what it names
/// now; the publish is rejected instead, as one onto a head moved on is, and the remote keeps what
/// it names.
#[test]
fn a_publish_onto_a_head_the_remote_has_since_rewound_past_is_rejected() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let rewound = sandbox.remote_journal().unwrap();
    a.bead(["comments", "add", &key, "published"]);
    let head = sandbox.remote_journal().unwrap();
    assert_ne!(head, rewound, "the comment published");
    a.bead(["comments", "add", &key, "to publish", "--offline"]);
    let mut link = Link::new(&ws, &origin).unwrap();
    let fetched = link.fetch().unwrap();
    let outcome = locked(&ws, |lock| -> Result<PublishOutcome, Error> {
        let merged = link.merge(lock, &fetched)?;
        sandbox.origin_git(["update-ref", "refs/beads/journal", &rewound, &head]);
        link.publish(lock, &merged, "sync", &[], PublishMode::IfChanged)
    })
    .unwrap();
    assert_eq!(outcome.kind(), PushOutcome::Rejected, "{outcome:?}");
    assert_eq!(sandbox.remote_journal(), Some(rewound));
}
