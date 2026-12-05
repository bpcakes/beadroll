//! A link with no persistent git to ask, each question a standalone git: a hash reads a name
//! holding a newline as one file and must name a blob for every file, and a tag pruned between the
//! two reads that peel it is the damage it is.

use std::fs;

use beadroll_core::code::Code;
use beadroll_store::{Endpoint, Workspace, layout};
use beadroll_sync::synchronise;
use beadroll_test_support::{Machine, Sandbox, executable, git_on_path, shell_quoted};

use super::{published, remote_commit_with, remote_events, remote_tag};
use crate::rounds::loosen;
use crate::support::{sandbox, workspace};

/// With no persistent git to ask (a wrapper ends every git whose standard input is a pipe), each
/// file a sync must hash goes to one standalone `hash-object --stdin-paths`, which reads the same
/// quoted lines: a segment under a machine name holding a newline, hashed afresh there with
/// nothing remembered, is read as one file and keeps its published entry.
#[test]
fn a_standalone_hash_reads_a_name_holding_a_newline_as_one_file() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let record = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{\"v\":2}\n"));
    let machine = format!("100644 blob {record}\t000001.jsonl\0");
    let machine = sandbox.origin_plumbing(&["mktree", "-z"], Some(machine.as_bytes()));
    remote_commit_with(
        &sandbox,
        format!("040000 tree {machine}\tnew\nline\0").as_bytes(),
    );
    synchronise(&ws, &origin).unwrap();
    let entry = || {
        let events = remote_events(&sandbox);
        events.into_iter().find(|(name, _)| name == b"new\nline")
    };
    let before = entry();
    assert_eq!(before.as_ref().map(|(_, oid)| oid), Some(&machine));
    fs::remove_file(ws.dir.join(layout::SYNC_GIT).join(layout::JOURNAL_MEMO)).unwrap();

    let (refusing, gits) = without_kept_gits(&sandbox, &a, "");
    a.bead(["comments", "add", &key, "hashed standalone", "--offline"]);
    let synced = synchronise(&refusing, &origin).unwrap();
    assert_eq!(synced.pushed, 1);
    assert_eq!(entry(), before);
    let gits = gits();
    for asked in ["refused hash-object", "hash-object"] {
        assert!(gits.lines().any(|line| line == asked), "{asked}: {gits}");
    }
}

/// A standalone `hash-object --stdin-paths` that succeeds but names fewer blobs than it was given
/// files fails the sync with `GIT_ERROR`, rather than leaving the last file out of the tree to
/// publish, and nothing is pushed.
#[test]
fn a_standalone_hash_that_names_a_blob_short_fails_the_sync() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, _ws, key) = published(&sandbox);
    let head = sandbox.remote_journal();
    // the hash answers in full, less its last line
    let short =
        "case \" $* \" in *' --stdin-paths '*) \"$real\" \"$@\" | sed '$d'; exit 0 ;; esac\n";
    let (refusing, gits) = without_kept_gits(&sandbox, &a, short);
    a.bead(["comments", "add", &key, "hashed short", "--offline"]);

    let error = synchronise(&refusing, &origin).unwrap_err();
    assert_eq!(error.code(), Code::GitError, "{error}");
    assert!(error.to_string().contains("blobs for"), "{error}");
    assert_eq!(sandbox.remote_journal(), head);
    assert!(gits().lines().any(|line| line == "hash-object"));
}

/// A fetched tag that goes from `sync.git` between the standalone reads that peel it (its type
/// read, then the commit it comes to), as a prune racing the fetch leaves it, is local damage: the
/// sync rebuilds `sync.git` once and publishes, rather than failing with `GIT_ERROR`.
#[test]
fn a_tag_pruned_while_a_standalone_read_peels_it_is_local_damage() {
    let sandbox = sandbox();
    let origin = Endpoint::at(sandbox.origin());
    let (a, ws, key) = published(&sandbox);
    let commit = sandbox.remote_journal().unwrap();
    let tag = remote_tag(&sandbox, &commit, "commit");
    sandbox.origin_git(["update-ref", "refs/beads/journal", &tag, &commit]);
    synchronise(&ws, &origin).unwrap();
    let sync_git = ws.dir.join(layout::SYNC_GIT);
    loosen(&sync_git);
    let object = sync_git.join("objects").join(&tag[..2]).join(&tag[2..]);
    assert!(object.is_file(), "the fetched tag is a loose object");

    // the first time the commit a tag comes to is asked for, the tag is gone
    let raced = sandbox.root().join("peel-raced");
    let prune = format!(
        "case \"$1 $2 $3\" in 'rev-parse --verify '*'^{{commit}}')\n\
         if [ ! -e {raced} ]; then : > {raced}; rm -f {object}; fi ;; esac\n",
        raced = shell_quoted(&raced),
        object = shell_quoted(&object),
    );
    let (refusing, gits) = without_kept_gits(&sandbox, &a, &prune);
    a.bead(["comments", "add", &key, "past the pruned tag", "--offline"]);

    let synced = synchronise(&refusing, &origin).unwrap();
    assert!(raced.exists(), "the standalone peel ran: {}", gits());
    assert!(synced.sync_repo_rebuilt.is_some(), "rebuilt once");
    assert_eq!(synced.pushed, 1);
    let tip = synced.tip.expect("a published commit");
    assert_eq!(sandbox.remote_journal().as_deref(), Some(tip.as_str()));
    let parent = sandbox.origin_git(["rev-parse", &format!("{tip}^")]);
    assert_eq!(parent.trim(), commit);
}

/// Machine `a`'s store opened with a git wrapper first on its `PATH` that ends every git whose
/// standard input is a pipe, so no persistent git answers and each question is a standalone git;
/// with what the wrapper logged so far (each git's first argument, `refused` before those ended).
/// `ahead`, shell run before each standalone git, can answer for it, with the real git in `$real`.
pub(super) fn without_kept_gits(
    sandbox: &Sandbox,
    a: &Machine,
    ahead: &str,
) -> (Workspace, impl Fn() -> String) {
    let (path, gits) = refusing_path(sandbox, ahead);
    (workspace(a, sandbox.origin(), &[("PATH", &path)]), gits)
}

/// The `PATH` of [`without_kept_gits`], for a store opened with other settings beside it, with
/// what its wrapper logged so far.
pub(super) fn refusing_path(sandbox: &Sandbox, ahead: &str) -> (String, impl Fn() -> String) {
    let shims = sandbox.root().join("refusing-shims");
    fs::create_dir_all(&shims).unwrap();
    let log = sandbox.root().join("gits.log");
    let script = format!(
        "#!/bin/sh\nif [ -p /dev/stdin ]; then echo \"refused $1\" >> {log}; exit 1; fi\n\
         echo \"$1\" >> {log}\nreal={git}\n{ahead}exec \"$real\" \"$@\"\n",
        log = shell_quoted(&log),
        git = shell_quoted(git_on_path()),
    );
    executable(shims.join("git"), script);
    let path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{path}", shims.display());
    (path, move || fs::read_to_string(&log).unwrap_or_default())
}
