//! What a publish refuses to push onto the head it merged: a tree that would drop records that
//! head holds, held back before any push, with the command that made it ending there and naming
//! the file, every entry of a name listed twice included. A file under a name no merge brings in
//! holds up nothing. The blobs this check reads are checked against their names, and one missing
//! is damage the command recovers from. A claim whose publish fails before its push leaves nothing
//! pending.

use std::fs;
use std::os::unix::ffi::OsStrExt;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_store::{Endpoint, Workspace, claim_files, pending_dir, read_attempt, replica_id};
use beadroll_sync::{Error, Link, PublishMode, PublishOutcome, PushOutcome, locked, synchronise};
use beadroll_test_support::Sandbox;

use super::{published, remote_commit_with};
use crate::support::{
    Gate, actor, alongside, claim_command, pending_ids, sandbox, workspace, workspace_with_tmp,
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

/// The preflight reads blobs from `sync.git`, where a loose object can hold another blob's content
/// that git reads back without a word. One there that would make a cut-short segment look whole
/// is `SYNC_REPO_DAMAGED`, and nothing is pushed: on the outgoing side, the cut-short segment's blob
/// holding the whole segment, and on the published side, the head's blob holding the cut-short one.
#[test]
fn a_blob_whose_content_is_not_its_own_holds_up_the_publish_as_damage() {
    for published_side in [false, true] {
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
            let copy = sandbox.root().join("whole.jsonl");
            fs::write(&copy, &whole).unwrap();
            let long = blob_name(&copy, link.git_dir());
            fs::write(&segment, &whole[..last_line]).unwrap();
            let short = blob_name(&segment, link.git_dir());
            let (name, content) = if published_side {
                (long, &whole[..last_line])
            } else {
                (short, &whole[..])
            };
            plant(&sandbox, link.git_dir(), name.trim(), content);
            link.publish(lock, &merged, "sync", &[], PublishMode::Fence)
        })
        .unwrap_err();
        assert_eq!(error.code(), Code::SyncRepoDamaged, "{error}");
        assert_eq!(sandbox.remote_journal(), Some(head));
    }
}

/// Plants in the repository at `git_dir` the loose object `content` makes, under the name `oid`,
/// replacing a loose one there: made in a scratch repository of the same object format.
fn plant(sandbox: &Sandbox, git_dir: &std::path::Path, oid: &str, content: &[u8]) {
    let format = sync_git(["rev-parse", "--show-object-format"], git_dir);
    let scratch = sandbox.root().join("scratch.git");
    let format = format!("--object-format={}", format.trim());
    let init = ["init", "-q", "--bare", &format, scratch.to_str().unwrap()];
    beadroll_test_support::git(init, None);
    let at = |git_dir: &std::path::Path, oid: &str| {
        git_dir.join("objects").join(&oid[..2]).join(&oid[2..])
    };
    let file = sandbox.root().join("planted");
    fs::write(&file, content).unwrap();
    let made = sync_git(
        ["hash-object", "-w", "--no-filters", file.to_str().unwrap()],
        &scratch,
    );
    let planted = at(git_dir, oid);
    match fs::remove_file(&planted) {
        Ok(()) => {}
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}"),
    }
    fs::create_dir_all(planted.parent().unwrap()).unwrap();
    fs::copy(at(&scratch, made.trim()), &planted).unwrap();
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

/// A commit written on the remote that no ref reaches, so no fetch brings it: what a gitlink in
/// a published tree names.
fn unfetched(sandbox: &Sandbox) -> String {
    let empty = sandbox.origin_plumbing(&["mktree", "-z"], Some(b""));
    sandbox.origin_plumbing(&["commit-tree", &empty, "-m", "not fetched"], None)
}

/// What git says to `args` in the repository at `git_dir`.
fn sync_git<const N: usize>(args: [&str; N], git_dir: &std::path::Path) -> String {
    let git_dir = git_dir.to_str().unwrap();
    beadroll_test_support::git([&["--git-dir", git_dir][..], &args].concat(), None)
}

/// The name the blob of the file at `path` has in the repository at `git_dir`, which a publish
/// hashes it in: its object format, and the file's bytes as they are.
fn blob_name(path: &std::path::Path, git_dir: &std::path::Path) -> String {
    sync_git(
        ["hash-object", "--no-filters", path.to_str().unwrap()],
        git_dir,
    )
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
        let oid = blob_name(&segment, &ws.dir.join("sync.git"));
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
