//! What the preflight reads is checked: a blob that does not hash to its name, on either side, is
//! `SYNC_REPO_DAMAGED` and nothing is pushed, and a blob made for the tree to publish that
//! `sync.git` lacks, or holds as another type, is damage the command recovers from, whether the
//! check reads it or only finds it there before the push sends it: at a new path or a changed one,
//! the manifest's included.

use std::fs;
use std::path::Path;

use beadroll_core::code::Code;
use beadroll_store::{Endpoint, Workspace, claim_files, pending_dir, replica_id};
use beadroll_sync::{Error, Link, PublishMode, PublishOutcome, locked, synchronise};
use beadroll_test_support::{Machine, Sandbox, shell_quoted};

use super::super::published;
use super::super::standalone::refusing_path;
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

/// A blob a first publication would send that no check reads (its segment, its manifest, or a
/// journal whose name holds words git's diagnostics use) is `SYNC_REPO_DAMAGED` found before any
/// push starts, whether it is gone from `sync.git` after the tree was made, or a tree is there
/// under its name before the tree is made, which hashing the file keeps and `mktree` refuses: the
/// sync makes `sync.git` again once and publishes the store's bytes.
#[test]
fn a_first_publications_blob_gone_or_of_another_type_is_damage_the_sync_recovers_from() {
    for lost in ["segment", "manifest", "upload-pack:old.jsonl"] {
        for (stage, kind) in [
            ("publish.preflight", None),
            ("publish.before", Some("tree")),
        ] {
            let sandbox = sandbox();
            let origin = Endpoint::at(sandbox.origin());
            let a = Machine::new(&sandbox, "a");
            a.bead(["init", "--prefix", "ex", "--offline"]);
            a.bead(["create", "x", "--offline"]).expect("a create");
            assert_eq!(sandbox.remote_journal(), None, "nothing published yet");
            let ws = workspace(&a, sandbox.origin(), &[]);
            let me = replica_id(&ws.settings).unwrap().unwrap();
            let (file, path) = if lost == "manifest" {
                let manifest = format!("{{\"format\": 1, \"workspace\": \"{}\"}}\n", ws.id);
                let file = sandbox.root().join("manifest.json");
                fs::write(&file, manifest).unwrap();
                (file, "manifest.json".to_owned())
            } else if lost == "segment" {
                let file = ws.events_dir.join(&me).join("000001.jsonl");
                (file, format!("events/{me}/000001.jsonl"))
            } else {
                // a line of git's that quotes this name reads as relayed from the remote
                let file = ws.events_dir.join("0000ab99").join(lost);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(&file, b"{\"v\":2}\n").unwrap();
                (file, format!("events/0000ab99/{lost}"))
            };
            let git_dir = ws.dir.join("sync.git");
            let first = Gate::new(&sandbox, "first-publication");
            let faults = first.at(stage);
            let paused = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
            let spoiled = || spoil(&sandbox, &git_dir, blob_name(&file, &git_dir).trim(), kind);

            let (synced, met) = alongside(
                || synchronise(&paused, &origin),
                |done| first.meet(done, spoiled),
            );
            let case = format!("{lost} at {stage}");
            let synced = synced.unwrap();
            assert_eq!(met, Some(()), "{case}");
            assert_eq!(damaged(&ws), 1, "{case}: sync.git was made again");
            let tip = synced.tip.clone().unwrap();
            assert_eq!(synced.tip, sandbox.remote_journal(), "{case}");
            let ours = blob_name(&file, &git_dir);
            assert_eq!(remote_object(&sandbox, &tip, &path), ours.trim(), "{case}");
        }
    }
}

/// A claim's own attempt blob, at a path the merged head does not hold and read by no check, gone
/// from `sync.git` before the push or replaced there by a tree, is `SYNC_REPO_DAMAGED` found before
/// any push starts, whether the persistent reader is asked or, with no persistent git, one
/// standalone `cat-file --batch-check`: the claim makes `sync.git` again and is confirmed, leaving
/// nothing pending.
#[test]
fn a_claims_attempt_blob_gone_or_of_another_type_is_damage_the_claim_recovers_from() {
    for asked in ["persistent", "standalone"] {
        for kind in [None, Some("tree")] {
            let sandbox = sandbox();
            let (a, ws, key) = published(&sandbox);
            let git_dir = ws.dir.join("sync.git");
            let pending = pending_dir(&ws);
            let checked = sandbox.root().join("batch-checks");
            let count = format!(
                "case \" $* \" in *' --batch-check '*) echo checked >> {} ;; esac\n",
                shell_quoted(&checked)
            );
            let (path, gits) = refusing_path(&sandbox, &count);
            let claiming = Gate::new(&sandbox, "claim-new-blob");
            let faults = claiming.at("publish.preflight");
            let mut vars = vec![("BEAD_FAILPOINTS", faults.as_str())];
            if asked == "standalone" {
                vars.push(("PATH", path.as_str()));
            }
            let paused = workspace(&a, sandbox.origin(), &vars);
            let head = sandbox.remote_journal();

            let (claimed, met) = alongside(
                || claim_command(&paused, &actor(&a), &key),
                |done| {
                    claiming.meet(done, || {
                        let oid = attempt_blob(&git_dir, &pending);
                        spoil(&sandbox, &git_dir, &oid, kind);
                    })
                },
            );
            let case = format!("{asked}, {kind:?}");
            claimed.unwrap();
            assert_eq!(met, Some(()), "{case}");
            assert_eq!(damaged(&ws), 1, "{case}: sync.git was made again");
            assert!(
                pending_ids(&ws).is_empty(),
                "{case}: no attempt left pending"
            );
            assert_eq!(claim_files(&ws).unwrap().len(), 1, "{case}: the claim");
            assert_ne!(sandbox.remote_journal(), head, "{case}");
            if asked == "standalone" {
                assert!(gits().lines().any(|line| line == "refused cat-file"));
                let checks = fs::read_to_string(&checked).unwrap_or_default();
                assert!(
                    checks.lines().count() >= 2,
                    "{case}: checked standalone, before and after: {checks:?}"
                );
            }
        }
    }
}

/// A push may send any blob that the merged head does not hold as that blob at that path: one
/// written again at a path the head holds; one the head holds there only as a gitlink, or under a
/// mode git reads as one, which every walk of the head passes over; and a copy, in a new
/// directory, of a blob the head holds in a directory left as it was, which git's sparse walk of
/// the head passes over too. Such a blob that no record comparison reads, gone from `sync.git`
/// before the push, is `SYNC_REPO_DAMAGED` found before any push starts: a segment not named by
/// its number (in-process, and with a standalone `ls-tree` for a gitlink), and the manifest where
/// the head's is spelled otherwise. The sync makes `sync.git` again and publishes it.
#[test]
fn a_blob_the_head_does_not_hold_at_its_path_gone_before_the_push_is_damage_the_sync_recovers_from()
{
    for case in [
        "unnumbered segment",
        "unnumbered segment, a gitlink at its path",
        "unnumbered segment, a gitlink at its path, standalone",
        "unnumbered segment, mode 10000 at its path",
        "published segment copied to a new directory",
        "manifest",
    ] {
        let sandbox = sandbox();
        let origin = Endpoint::at(sandbox.origin());
        let (a, ws, _key) = published(&sandbox);
        let git_dir = ws.dir.join("sync.git");
        let base = sandbox.remote_journal().unwrap();
        let odd = ws.events_dir.join("0000ab99").join("old.jsonl");
        fs::create_dir_all(odd.parent().unwrap()).unwrap();
        let (path, ours) = if case == "manifest" {
            let ours = remote_object(&sandbox, &base, "manifest.json");
            let spelled = format!("{{\"format\":1,\"workspace\":\"{}\"}}\n", ws.id);
            respell_manifest(&sandbox, &base, &spelled);
            ("manifest.json", ours)
        } else if case.starts_with("published segment") {
            let me = replica_id(&ws.settings).unwrap().unwrap();
            let held = format!("events/{me}/000001.jsonl");
            fs::copy(ws.dir.join(&held), &odd).unwrap();
            let ours = blob_name(&odd, &git_dir).trim().to_owned();
            assert_eq!(remote_object(&sandbox, &base, &held), ours, "held there");
            ("events/0000ab99/old.jsonl", ours)
        } else {
            fs::write(&odd, b"{\"v\":2}\n").unwrap();
            a.bead(["sync"]).expect("a sync");
            let held = sandbox.remote_journal().unwrap();
            let published = remote_object(&sandbox, &held, "events/0000ab99/old.jsonl");
            let first = blob_name(&odd, &git_dir);
            assert_eq!(published, first.trim(), "held as it was");
            let again = b"{\"v\":2}\n{\"v\":2,\"n\":1}\n";
            fs::write(&odd, again).unwrap();
            let ours = blob_name(&odd, &git_dir).trim().to_owned();
            let entry = if case.contains("gitlink") {
                Some(format!("160000 commit {ours}"))
            } else if case.contains("mode 10000") {
                // written as given, and read by git as a gitlink; mktree wants the blob there
                sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(again));
                Some(format!("10000 blob {ours}"))
            } else {
                None
            };
            if let Some(entry) = entry {
                remote_folder(&sandbox, "0000ab99", &format!("{entry}\told.jsonl\0"));
            }
            ("events/0000ab99/old.jsonl", ours)
        };
        let syncing = Gate::new(&sandbox, "held-path-preflight");
        let faults = syncing.at("publish.preflight");
        let (refusing, gits) = refusing_path(&sandbox, "");
        let mut vars = vec![("BEAD_FAILPOINTS", faults.as_str())];
        if case.ends_with("standalone") {
            vars.push(("PATH", refusing.as_str()));
        }
        let paused = workspace(&a, sandbox.origin(), &vars);

        let (synced, met) = alongside(
            || synchronise(&paused, &origin),
            |done| syncing.meet(done, || lose_oid(&git_dir, &ours)),
        );
        let synced = synced.unwrap();
        assert_eq!(met, Some(()), "{case}");
        assert_eq!(damaged(&ws), 1, "{case}: sync.git was made again");
        let tip = synced.tip.expect("a published commit");
        assert_eq!(sandbox.remote_journal().as_deref(), Some(tip.as_str()));
        assert_eq!(remote_object(&sandbox, &tip, path), ours, "{case}");
        if case.ends_with("standalone") {
            let gits = gits();
            assert!(gits.lines().any(|line| line == "ls-tree"), "{case}: {gits}");
        }
    }
}

/// A remote rewound past the merged head at publish.preflight, with a blob that head holds at its
/// path lost here, still ends in a publish: the push onto the merged head is rejected, and the next
/// round merges the head the remote names now, against which that blob is checked and made again,
/// and publishes onto it.
#[test]
fn a_remote_rewound_before_the_push_is_published_onto_though_a_blob_its_merged_head_held_is_lost() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, _key) = published(&sandbox);
    let git_dir = ws.dir.join("sync.git");
    let rewound = sandbox.remote_journal().unwrap();
    let odd = ws.events_dir.join("0000ab99").join("old.jsonl");
    fs::create_dir_all(odd.parent().unwrap()).unwrap();
    fs::write(&odd, b"{\"v\":2}\n").unwrap();
    a.bead(["sync"]).expect("a sync");
    let head = sandbox.remote_journal().unwrap();
    let held = blob_name(&odd, &git_dir).trim().to_owned();
    let path = "events/0000ab99/old.jsonl";
    assert_eq!(
        remote_object(&sandbox, &head, path),
        held,
        "the head holds it"
    );
    // something to publish onto the head
    fs::write(odd.with_file_name("new.jsonl"), b"{\"v\":2,\"n\":2}\n").unwrap();
    let syncing = Gate::new(&sandbox, "rewound-preflight");
    let faults = syncing.at("publish.preflight");
    let paused = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", faults.as_str())],
    );

    let (synced, met) = alongside(
        || synchronise(&paused, &origin),
        |done| {
            syncing.meet(done, || {
                sandbox.origin_git(["update-ref", "refs/beads/journal", &rewound, &head]);
                lose_oid(&git_dir, &held);
            })
        },
    );
    assert_eq!(met, Some(()));
    let tip = synced.unwrap().tip.expect("a published commit");
    assert_eq!(sandbox.remote_journal().as_deref(), Some(tip.as_str()));
    let parent = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}^")], None);
    assert_eq!(parent, rewound, "onto the head the remote names now");
    assert_eq!(remote_object(&sandbox, &tip, path), held);
}

/// Commits on the remote, onto its head `base`, the same tree with the manifest `spelled` so.
fn respell_manifest(sandbox: &Sandbox, base: &str, spelled: &str) {
    let manifest =
        sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(spelled.as_bytes()));
    let events = remote_object(sandbox, base, "events");
    commit_on_remote(sandbox, base, &events, &manifest);
}

/// Commits on the remote, onto its head, the same tree with its folder `events/{folder}` made of
/// `rows` (`mktree -z` input) instead.
fn remote_folder(sandbox: &Sandbox, folder: &str, rows: &str) {
    let base = sandbox.remote_journal().unwrap();
    let inner = sandbox.origin_plumbing(&["mktree", "-z"], Some(rows.as_bytes()));
    let listed = sandbox.origin_plumbing(&["ls-tree", "-z", &format!("{base}:events")], None);
    let own = format!("\t{folder}");
    let mut events: String = listed
        .split('\0')
        .filter(|row| !row.is_empty() && !row.ends_with(&own))
        .map(|row| format!("{row}\0"))
        .collect();
    events.push_str(&format!("040000 tree {inner}\t{folder}\0"));
    let events = sandbox.origin_plumbing(&["mktree", "-z"], Some(events.as_bytes()));
    let manifest = remote_object(sandbox, &base, "manifest.json");
    commit_on_remote(sandbox, &base, &events, &manifest);
}

/// Commits on the remote, onto its head `base`, the tree of `events` and `manifest`.
fn commit_on_remote(sandbox: &Sandbox, base: &str, events: &str, manifest: &str) {
    let top = format!("040000 tree {events}\tevents\0100644 blob {manifest}\tmanifest.json\0");
    let top = sandbox.origin_plumbing(&["mktree", "-z"], Some(top.as_bytes()));
    let commit = sandbox.origin_plumbing(&["commit-tree", &top, "-p", base, "-m", "by hand"], None);
    sandbox.origin_git(["update-ref", "refs/beads/journal", &commit, base]);
}

/// The object at `path` in the remote's commit `commit`.
fn remote_object(sandbox: &Sandbox, commit: &str, path: &str) -> String {
    sandbox.origin_plumbing(&["rev-parse", &format!("{commit}:{path}")], None)
}

/// Removes the loose object `oid` from the repository at `git_dir`.
fn lose_oid(git_dir: &Path, oid: &str) {
    fs::remove_file(git_dir.join("objects").join(&oid[..2]).join(&oid[2..])).unwrap();
}

/// The blob of the one pending attempt in `pending`, the one a claim's tree holds for it, in the
/// repository at `git_dir`.
fn attempt_blob(git_dir: &Path, pending: &Path) -> String {
    let attempts: Vec<_> = fs::read_dir(pending)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    blob_name(&attempts[0], git_dir).trim().to_owned()
}

/// The loose object `oid` in the repository at `git_dir` removed (`kind` `None`), or replaced by
/// an empty object of `kind`.
fn spoil(sandbox: &Sandbox, git_dir: &Path, oid: &str, kind: Option<&str>) {
    match kind {
        Some(kind) => plant(sandbox, git_dir, oid, kind, b""),
        None => lose_oid(git_dir, oid),
    }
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
