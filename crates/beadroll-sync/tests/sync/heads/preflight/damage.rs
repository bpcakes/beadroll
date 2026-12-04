//! What the preflight reads is checked: a blob that does not hash to its name, on either side, is
//! `SYNC_REPO_DAMAGED` and nothing is pushed, and a blob made for the tree to publish that
//! `sync.git` lacks, or holds as another type, is damage the command recovers from.

use std::fs;
use std::path::Path;

use beadroll_core::code::Code;
use beadroll_store::{Endpoint, Workspace, claim_files, replica_id};
use beadroll_sync::{Error, Link, PublishMode, PublishOutcome, locked, synchronise};
use beadroll_test_support::Sandbox;

use super::super::published;
use crate::support::{Gate, actor, alongside, claim_command, pending_ids, sandbox, workspace};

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
            plant(&sandbox, link.git_dir(), name.trim(), "blob", content);
            link.publish(lock, &merged, "sync", &[], PublishMode::Fence)
        })
        .unwrap_err();
        assert_eq!(error.code(), Code::SyncRepoDamaged, "{error}");
        assert_eq!(sandbox.remote_journal(), Some(head));
    }
}

/// Plants in the repository at `git_dir` the loose object of type `kind` that `content` makes,
/// under the name `oid`, replacing a loose one there: made in a scratch repository of the same
/// object format.
fn plant(sandbox: &Sandbox, git_dir: &Path, oid: &str, kind: &str, content: &[u8]) {
    let format = sync_git(["rev-parse", "--show-object-format"], git_dir);
    let scratch = sandbox.root().join("scratch.git");
    let format = format!("--object-format={}", format.trim());
    let init = ["init", "-q", "--bare", &format, scratch.to_str().unwrap()];
    beadroll_test_support::git(init, None);
    let at = |git_dir: &Path, oid: &str| git_dir.join("objects").join(&oid[..2]).join(&oid[2..]);
    let file = sandbox.root().join("planted");
    fs::write(&file, content).unwrap();
    let made = sync_git(
        [
            "hash-object",
            "-t",
            kind,
            "-w",
            "--no-filters",
            file.to_str().unwrap(),
        ],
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

/// A blob made for the tree to publish that `sync.git` lacks by the time the preflight reads it,
/// as a prune racing the publish would leave, or holds as an object of another type, is
/// `SYNC_REPO_DAMAGED`, not a `GIT_ERROR`: a sync (once for each) and a claim each make `sync.git`
/// again and publish, and the claim leaves no pending attempt.
#[test]
fn a_blob_of_the_tree_to_publish_gone_before_its_check_is_damage_the_command_recovers_from() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let me = replica_id(&ws.settings).unwrap().unwrap();
    let segment = ws.events_dir.join(&me).join("000001.jsonl");
    // the outgoing segment holds a record the published one lacks: its blob, loose in `sync.git`,
    // removed, or replaced by a tree
    let damage_ours = |kind: Option<&str>| {
        let git_dir = ws.dir.join("sync.git");
        let oid = blob_name(&segment, &git_dir);
        let oid = oid.trim();
        match kind {
            Some(kind) => plant(&sandbox, &git_dir, oid, kind, b""),
            None => {
                fs::remove_file(git_dir.join("objects").join(&oid[..2]).join(&oid[2..])).unwrap()
            }
        }
    };
    let paused = |gate: &Gate| {
        let faults = gate.at("publish.preflight");
        workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)])
    };

    for (n, kind) in [None, Some("tree")].into_iter().enumerate() {
        let head = sandbox.remote_journal();
        a.bead(["comments", "add", &key, "to publish", "--offline"]);
        let syncing = Gate::new(&sandbox, &format!("sync-preflight-{n}"));
        let paused_sync = paused(&syncing);
        let (synced, met) = alongside(
            || synchronise(&paused_sync, &origin),
            |done| syncing.meet(done, || damage_ours(kind)),
        );
        let synced = synced.unwrap();
        assert_eq!(met, Some(()), "{kind:?}");
        assert_eq!(damaged(&ws), n + 1, "{kind:?}: sync.git was made again");
        assert_ne!(synced.tip, head);
        assert_eq!(synced.tip, sandbox.remote_journal());
    }

    a.bead(["comments", "add", &key, "with the claim", "--offline"]);
    let claiming = Gate::new(&sandbox, "claim-preflight");
    let paused_claim = paused(&claiming);
    let (claimed, met) = alongside(
        || claim_command(&paused_claim, &actor(&a), &key),
        |done| claiming.meet(done, || damage_ours(None)),
    );
    claimed.unwrap();
    assert_eq!(met, Some(()));
    assert_eq!(damaged(&ws), 3, "sync.git was made again");
    assert!(pending_ids(&ws).is_empty(), "no attempt left pending");
    assert_eq!(claim_files(&ws).unwrap().len(), 1, "the claim, confirmed");
}

/// What git says to `args` in the repository at `git_dir`.
fn sync_git<const N: usize>(args: [&str; N], git_dir: &Path) -> String {
    let git_dir = git_dir.to_str().unwrap();
    beadroll_test_support::git([&["--git-dir", git_dir][..], &args].concat(), None)
}

/// The name the blob of the file at `path` has in the repository at `git_dir`, which a publish
/// hashes it in: its object format, and the file's bytes as they are.
fn blob_name(path: &Path, git_dir: &Path) -> String {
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
