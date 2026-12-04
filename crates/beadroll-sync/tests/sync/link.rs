//! What a link keeps of git: the long-lived gits it asks end with
//! it, killed and reaped, on every path out, an error's included.

use beadroll_store::{Endpoint, REMOTE_REF, Workspace, WorkspaceLock};
use beadroll_sync::{Error, Link, PublishMode, PushOutcome, locked, synchronise};
use beadroll_test_support::{Machine, executable, git, git_on_path, shell_quoted};
use rustix::io::Errno;
use rustix::process::{WaitOptions, wait};

use crate::support::{actor, claim_command, sandbox, text, workspace};

/// How many descriptors this process has open; a `/dev/fd` that cannot be listed fails the test,
/// rather than comparing nothing with nothing.
fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd")
        .expect("/dev/fd lists this process's descriptors")
        .count()
}

/// A live child gives Ok(None), a waitable exit Ok(Some(_)). Only ECHILD proves
/// every helper was reaped; its pipes and capture files must be closed as well.
fn assert_helpers_gone(before: usize) {
    let children = wait(WaitOptions::NOHANG);
    assert!(matches!(children, Err(Errno::CHILD)), "{children:?}");
    assert_eq!(open_descriptors(), before);
}

/// Syncs through links that went through, and through one an unreachable remote ended, leave this
/// process no child, live or zombie, and no descriptor more than before.
#[test]
fn the_gits_a_link_keeps_end_with_it() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    a.bead(["sync"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let origin = Endpoint::at(sandbox.origin());
    synchronise(&ws, &origin).expect("a first sync");
    let before = open_descriptors();
    for _ in 0..3 {
        synchronise(&ws, &origin).expect("a sync");
    }
    let nowhere = sandbox.root().join("nowhere.git");
    let error = synchronise(&ws, &Endpoint::at(&nowhere)).expect_err("no remote there");
    assert_eq!(error.code().as_str(), "REMOTE_UNREACHABLE", "{error}");
    assert_helpers_gone(before);
}

/// A link keeps each fetched head reachable, removes its temporary ref, and can use the same
/// ref writer for the next fetch. A failed bookkeeping transaction still has the established
/// best-effort fallback: a locked remote ref does not turn a successful fetch into a failure.
#[test]
fn fetched_heads_are_kept_temporary_refs_removed_and_failed_bookkeeping_fails_no_fetch() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin())).expect("a link");
    for n in 0..2 {
        a.bead(["create", &format!("issue {n}")]);
        let fetched = link.fetch().expect("a fetch");
        let tip = fetched.ref_oid().expect("a head");
        let kept = link
            .env()
            .git(["rev-parse", REMOTE_REF])
            .string()
            .expect("kept");
        assert_eq!(kept, tip);
        let temporary = link
            .env()
            .git(["for-each-ref", "refs/beads/fetch/"])
            .string()
            .expect("temporary refs");
        assert!(temporary.is_empty(), "{temporary}");
    }
    let lock = link.git_dir().join("refs/beads/remote.lock");
    std::fs::write(&lock, b"").expect("block bookkeeping");
    assert!(link.fetch().expect("bookkeeping is best effort").is_some());
    assert!(
        link.env()
            .git(["for-each-ref", "refs/beads/fetch/"])
            .string()
            .expect("temporary refs")
            .is_empty()
    );
    std::fs::remove_file(lock).expect("unblock bookkeeping");
    assert!(link.fetch().expect("a fresh ref writer").is_some());
}

/// Replacing the repository must end every old helper even while the Link remains alive. The
/// same Link can then fetch and publish through new helpers without retaining children or FDs.
#[test]
fn rebuilding_a_live_link_ends_its_helpers_and_it_can_publish_again() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    check_helper_lifetimes(&ws, &Endpoint::at(sandbox.origin()), |link, lock| {
        link.rebuild(lock)
    });
}

/// Repacking `sync.git` through `Link::maintain` must stop every persistent helper before
/// rewriting packs so none keeps open handles to removed packs or stale pack lists, while leaving
/// the live `Link` able to fetch and publish again through fresh helpers (AW12).
#[test]
fn maintaining_a_live_link_ends_its_helpers_and_it_can_publish_again() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    // Observe the kernel's child list inside the repack invocation, before execing Git.
    // The observer itself must appear, so a missing wrapper or failed ps cannot pass.
    let log = sandbox.root().join("repack-children");
    let script = r#"#!/bin/sh
if [ "$1" = repack ]; then
    ps -A -o ppid= -o pid= | awk -v parent="$PPID" -v me="$$" \
        '$1 == parent {print ($2 == me ? "repack" : $2)}' > @log@
fi
exec @git@ "$@"
"#
    .replace("@log@", &shell_quoted(&log))
    .replace("@git@", &shell_quoted(git_on_path()));
    let bin = sandbox.root().join("bin");
    std::fs::create_dir(&bin).unwrap();
    executable(bin.join("git"), script);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("PATH", &path), ("BEAD_REPACK_LOOSE", "1")],
    );
    check_helper_lifetimes(&ws, &Endpoint::at(sandbox.origin()), |link, lock| {
        assert!(link.maintain(lock)?, "maintenance reached repack");
        let children = std::fs::read_to_string(&log).expect("observed repack entry");
        assert_eq!(
            children.lines().collect::<Vec<_>>(),
            ["repack"],
            "children at repack entry"
        );
        Ok(())
    });
}

/// Checks a repository change with live helpers, then fetches, merges and publishes on the same
/// link.
fn check_helper_lifetimes(
    ws: &Workspace,
    origin: &Endpoint,
    change: impl FnOnce(&mut Link<'_>, &WorkspaceLock<'_>) -> Result<(), Error>,
) {
    let mut link = Link::new(ws, origin).unwrap();
    let before = open_descriptors();
    let tip = link.fetch().unwrap();
    locked(ws, |lock| -> Result<(), Error> {
        let merged = link.merge(lock, &tip)?;
        let outcome = link.publish(lock, &merged, "sync", &[], PublishMode::Fence)?;
        assert_eq!(outcome.kind(), PushOutcome::Ok, "{outcome:?}");
        Ok(())
    })
    .unwrap();
    // Warm the next tree batch as well as the reader, hasher and reused ref writer.
    let published = link.fetch().unwrap();
    assert!(matches!(wait(WaitOptions::NOHANG), Ok(None)));
    locked(ws, |lock| change(&mut link, lock)).unwrap();
    assert_helpers_gone(before);
    let tip = link.fetch().unwrap();
    assert_eq!(tip.tip(), published.tip());
    let outcome = locked(ws, |lock| {
        let merged = link.merge(lock, &tip)?;
        link.publish(lock, &merged, "sync", &[], PublishMode::Fence)
    })
    .unwrap();
    assert_eq!(outcome.kind(), PushOutcome::Ok, "{outcome:?}");
    assert_ne!(outcome.tip(), published.ref_oid());
    drop(link);
    assert_helpers_gone(before);
}

/// Failing to update `refs/beads/remote` in `sync.git` (as when a concurrent unlocked fetch holds
/// the ref lock, under either the `files` or `reftable` backend) must never turn an
/// already-accepted claim push into an error: `keep_published` is best-effort cache bookkeeping,
/// so local confirmation and metadata still complete.
#[test]
fn a_failed_remote_ref_update_does_not_fail_an_accepted_publish() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "claimable"]).unwrap()["id"]);
    b.bead(["sync"]);

    let log = sandbox.root().join("update-ref-failures.log");
    let script = r#"#!/bin/sh
if [ "$1" = update-ref ]; then
    printf '%s\n' "$*" >> @log@
    printf 'fatal: cannot lock ref '\''refs/beads/remote'\''\n' >&2
    exit 1
fi
exec @git@ "$@"
"#
    .replace("@log@", &shell_quoted(&log))
    .replace("@git@", &shell_quoted(git_on_path()));
    let bin = sandbox.root().join("refuse-update-ref");
    std::fs::create_dir(&bin).unwrap();
    executable(bin.join("git"), script);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let ws = workspace(&a, sandbox.origin(), &[("PATH", &path)]);

    let mode = claim_command(&ws, &actor(&a), &key)
        .expect("accepted claim succeeds despite update-ref failure");
    assert_eq!(mode, beadroll_sync::Mode::Online);
    assert!(ws.committed(), "accepted claim recorded locally");
    assert!(!ws.wrote(), "accepted claim is already published");
    assert!(beadroll_store::pending_files(&ws).is_empty());
    assert!(a.show(&key).get("claim").is_some());
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export());

    let published_tip = git(
        [
            "--git-dir",
            sandbox.origin().to_str().unwrap(),
            "rev-parse",
            "refs/beads/journal",
        ],
        None,
    );
    let published_tip = published_tip.trim();
    let logged = std::fs::read_to_string(&log).expect("update-ref failure log");
    let expected_fallback = format!("update-ref {REMOTE_REF} {published_tip}");
    assert!(
        logged.lines().any(|line| line == "update-ref --stdin")
            && logged.lines().any(|line| line == expected_fallback),
        "expected both persistent transaction and standalone fallback to fail:\n{logged}"
    );

    let healthy = workspace(&a, sandbox.origin(), &[]);
    let synced = synchronise(&healthy, &Endpoint::at(sandbox.origin())).expect("sync recovers");
    assert_eq!(synced.tip.as_deref(), Some(published_tip));
    let kept = git(
        [
            "--git-dir",
            healthy.dir.join("sync.git").to_str().unwrap(),
            "rev-parse",
            REMOTE_REF,
        ],
        None,
    );
    assert_eq!(kept.trim(), published_tip);
}
