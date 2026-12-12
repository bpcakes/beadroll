use std::path::Path;
use std::process::Stdio;

use beadroll_store::{Endpoint, REMOTE_REF, Workspace, replica_id};
use beadroll_sync::{Error, Link, PublishMode, PushOutcome, locked, synchronise};
use beadroll_test_support::{Machine, executable, git, git_command, git_on_path, shell_quoted};
use rustix::io::Errno;
use rustix::process::{WaitOptions, wait};

use crate::support::{actor, claim_command, sandbox, text, workspace};

fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd")
        .expect("/dev/fd lists this process's descriptors")
        .count()
}

fn assert_helpers_gone(before: usize) {
    let children = wait(WaitOptions::NOHANG);
    assert!(matches!(children, Err(Errno::CHILD)), "{children:?}");
    assert_eq!(open_descriptors(), before);
}

#[test]
fn a_home_with_a_newline_publishes_paths_the_batch_writer_rejects() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let home = sandbox.root().join("two\nlines");
    let run = |args: &[&str]| a.cmd(args).env("BEAD_HOME", &home).json();
    run(&["init", "--prefix", "ex"]);
    let issue = run(&["create", "x"]).unwrap();
    b.bead(["sync"]);
    assert!(b.ready().contains(&text(&issue["id"])));
}

#[test]
fn the_gits_a_link_keeps_end_with_it() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    a.bead(["sync"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let origin = Endpoint::at(sandbox.origin()).unwrap();
    synchronise(&ws, &origin).expect("a first sync");
    let before = open_descriptors();
    for _ in 0..3 {
        synchronise(&ws, &origin).expect("a sync");
    }
    let nowhere = sandbox.root().join("nowhere.git");
    let error = synchronise(&ws, &Endpoint::at(&nowhere).unwrap()).expect_err("no remote there");
    assert_eq!(error.code().as_str(), "REMOTE_UNREACHABLE", "{error}");
    assert_helpers_gone(before);
}

#[test]
fn fetched_heads_are_kept_temporary_refs_removed_and_failed_bookkeeping_fails_no_fetch() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("a link");
    for n in 0..2 {
        a.bead(["create", &format!("issue {n}")]);
        let tip = link.fetch().expect("a fetch").expect("a head");
        let kept = link
            .env
            .git(["rev-parse", REMOTE_REF])
            .string()
            .expect("kept");
        assert_eq!(kept, tip);
        let temporary = link
            .env
            .git(["for-each-ref", "refs/beads/fetch/"])
            .string()
            .expect("temporary refs");
        assert!(temporary.is_empty(), "{temporary}");
    }
    let lock = link.git_dir.join("refs/beads/remote.lock");
    std::fs::write(&lock, b"").expect("block bookkeeping");
    assert!(link.fetch().expect("bookkeeping is best effort").is_some());
    assert!(
        link.env
            .git(["for-each-ref", "refs/beads/fetch/"])
            .string()
            .expect("temporary refs")
            .is_empty()
    );
    std::fs::remove_file(lock).expect("unblock bookkeeping");
    assert!(link.fetch().expect("a fresh ref writer").is_some());
}

#[test]
fn rebuilding_a_live_link_ends_its_helpers_and_it_can_publish_again() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    check_helper_lifetimes(&ws, &Endpoint::at(sandbox.origin()).unwrap(), |link| {
        link.rebuild()
    });
}

#[test]
fn maintaining_a_live_link_ends_its_helpers_and_it_can_publish_again() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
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
    check_helper_lifetimes(&ws, &Endpoint::at(sandbox.origin()).unwrap(), |link| {
        assert!(link.maintain()?, "maintenance reached repack");
        let children = std::fs::read_to_string(&log).expect("observed repack entry");
        assert_eq!(
            children.lines().collect::<Vec<_>>(),
            ["repack"],
            "children at repack entry"
        );
        Ok(())
    });
}

fn check_helper_lifetimes(
    ws: &Workspace,
    origin: &Endpoint,
    change: impl FnOnce(&mut Link<'_>) -> Result<(), Error>,
) {
    let mut link = Link::new(ws, origin).unwrap();
    let before = open_descriptors();
    let tip = link.fetch().unwrap();
    locked(ws, || -> Result<(), Error> {
        link.merge(tip.as_deref())?;
        assert_eq!(
            link.publish(tip.as_deref(), "sync", None, PublishMode::Fence)?,
            PushOutcome::Ok
        );
        Ok(())
    })
    .unwrap();
    let published = link.fetch().unwrap();
    assert!(matches!(wait(WaitOptions::NOHANG), Ok(None)));
    locked(ws, || change(&mut link)).unwrap();
    assert_helpers_gone(before);
    let tip = link.fetch().unwrap();
    assert_eq!(tip, published);
    let outcome = locked(ws, || {
        link.publish(tip.as_deref(), "sync", None, PublishMode::Fence)
    })
    .unwrap();
    assert_eq!(outcome, PushOutcome::Ok);
    assert_ne!(link.last_commit, published);
    drop(link);
    assert_helpers_gone(before);
}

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
    assert!(beadroll_store::pending_files(&ws).unwrap().is_empty());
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
    let synced =
        synchronise(&healthy, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync recovers");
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

#[test]
fn publish_rejects_pending_attempts_with_non_canonical_or_escaping_replica_paths() {
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::json;

    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "existing"]).unwrap()["id"]);
    a.bead(["claim", &key]);
    let tip_before = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let own = replica_id(&ws.settings).unwrap().unwrap();
    let own_dir = ws.events_dir.join(own.as_str());
    let existing_claim = beadroll_store::claim_files(&ws).unwrap()[0].clone();
    let existing_bytes = std::fs::read(&existing_claim).unwrap();
    let existing_id = existing_claim
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let mut publish = |events: &[beadroll_core::json::Value]| {
        locked(&ws, || {
            let tip = link.fetch()?;
            link.merge(tip.as_deref())?;
            let payload = beadroll_store::AttemptPayload::parse(events)?;
            link.publish(
                tip.as_deref(),
                "claim",
                Some(payload),
                PublishMode::IfChanged,
            )
        })
    };
    let escaped = sandbox.root().join("escaped");
    for bad_replica in [
        "legacy-box",
        "0000AA01",
        "../escape",
        escaped.to_str().unwrap(),
        own_dir.to_str().unwrap(),
    ] {
        let forged = [Event::new(&existing_id, "claim")
            .replica(bad_replica)
            .data(json!({"mode": "online", "generation": 99}))
            .json()];
        let err = publish(&forged).unwrap_err();
        assert_eq!(err.code().as_str(), "IDENTITY", "{bad_replica}: {err}");
    }
    let abs_id = own_dir.join("claims").join(&existing_id);
    for forged in [
        vec![
            Event::new(abs_id.to_str().unwrap(), "claim")
                .replica(own.as_str())
                .data(json!({"mode": "online", "generation": 99}))
                .json(),
        ],
        vec![
            Event::new("../escape", "claim")
                .replica(own.as_str())
                .data(json!({"mode": "online", "generation": 99}))
                .json(),
        ],
        vec![
            Event::new(&id(1), "claim")
                .replica(own.as_str())
                .data(json!({"mode": "online", "generation": 1}))
                .json(),
            Event::new(&id(2), "update")
                .replica("0000ff01")
                .data(json!({"fields": {"title": "forged"}}))
                .json(),
        ],
        vec![
            Event::new(&existing_id, "claim")
                .replica(own.as_str())
                .data(json!({"mode": "online", "generation": 99}))
                .json(),
        ],
    ] {
        let err = publish(&forged).unwrap_err();
        assert_eq!(err.code().as_str(), "VALIDATION", "{err}");
    }
    let tip_after = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_eq!(tip_after, tip_before);
    assert_eq!(std::fs::read(&existing_claim).unwrap(), existing_bytes);
}

fn plumbing_in(git_dir: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut command = git_command();
    command
        .args(args)
        .env("GIT_DIR", git_dir)
        .env("GIT_AUTHOR_NAME", "bead")
        .env("GIT_AUTHOR_EMAIL", "bead@localhost")
        .env("GIT_COMMITTER_NAME", "bead")
        .env("GIT_COMMITTER_EMAIL", "bead@localhost")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("git starts");
    let pipe = child.stdin.take();
    let output = std::thread::scope(|scope| {
        if let (Some(mut pipe), Some(input)) = (pipe, input) {
            scope.spawn(move || std::io::Write::write_all(&mut pipe, input));
        }
        child.wait_with_output().expect("git output")
    });
    assert!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 git output")
        .trim()
        .to_owned()
}

#[test]
fn corrupted_local_commit_pointing_to_unsafe_tree_reports_sync_repo_damaged() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let tip = locked(&ws, || link.fetch()).unwrap().expect("fetched tip");

    let sync_git = ws.dir.join("sync.git");
    let blob = plumbing_in(&sync_git, &["hash-object", "-w", "--stdin"], Some(b"x\n"));
    let raw_oid: Vec<u8> = (0..blob.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&blob[at..at + 2], 16).unwrap())
        .collect();
    let unsafe_raw = [b"100644 ../escape.jsonl\0".as_slice(), &raw_oid].concat();
    let unsafe_tree = plumbing_in(
        &sync_git,
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&unsafe_raw),
    );
    let forged_commit = plumbing_in(
        &sync_git,
        &["commit-tree", &unsafe_tree, "-m", "forged"],
        None,
    );
    let loose = |sha: &str| sync_git.join("objects").join(&sha[..2]).join(&sha[2..]);
    std::fs::remove_file(loose(&tip)).unwrap();
    std::fs::copy(loose(&forged_commit), loose(&tip)).unwrap();

    // Kept reader rejects mismatched commit and falls back; fallback must verify the commit
    // bytes and report SYNC_REPO_DAMAGED instead of blaming the healthy remote.
    let err = locked(&ws, || link.merge(Some(&tip))).unwrap_err();
    assert_eq!(err.code().as_str(), "SYNC_REPO_DAMAGED", "{err}");
    assert!(
        err.to_string().contains("does not hash to its name"),
        "{err}"
    );
}

#[test]
fn annotated_tag_remote_tip_merges_and_distinguishes_local_tag_damage_from_non_commit_tip() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let c = Machine::new(&sandbox, "c");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    c.bead(["sync"]);
    let key = text(&a.bead(["create", "tagged issue"]).unwrap()["id"]);
    a.bead(["sync"]);

    let origin = sandbox.origin();
    let commit = plumbing_in(origin, &["rev-parse", "refs/beads/journal"], None);
    let tag_body = format!(
        "object {commit}\ntype commit\ntag journal-snap\ntagger bead <bead@localhost> 1700000000 +0000\n\nsnapshot\n"
    );
    let tag = plumbing_in(origin, &["mktag"], Some(tag_body.as_bytes()));
    plumbing_in(
        origin,
        &["update-ref", "refs/beads/journal", &tag, &commit],
        None,
    );

    let ws = workspace(&b, origin, &[]);
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).unwrap();
    let tip = locked(&ws, || link.fetch()).unwrap().expect("fetched tag");
    assert_eq!(tip, tag);
    locked(&ws, || link.merge(Some(&tip))).unwrap();
    assert_eq!(
        text(&b.bead(["show", &key]).unwrap()[0]["title"]),
        "tagged issue"
    );

    // Unpack sync.git so the tag is loose, then overwrite it with another tag's bytes.
    let sync_git = ws.dir.join("sync.git");
    let pack_dir = sync_git.join("objects").join("pack");
    if pack_dir.is_dir() {
        let mut packs = Vec::new();
        for entry in std::fs::read_dir(&pack_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("pack") {
                packs.push(std::fs::read(&path).unwrap());
            }
            std::fs::remove_file(&path).unwrap();
        }
        for pack in packs {
            plumbing_in(&sync_git, &["unpack-objects"], Some(&pack));
        }
    }
    let alt_tag_body = format!(
        "object {commit}\ntype commit\ntag other-snap\ntagger bead <bead@localhost> 1700000001 +0000\n\nother\n"
    );
    let alt_tag = plumbing_in(&sync_git, &["mktag"], Some(alt_tag_body.as_bytes()));
    let loose = |sha: &str| sync_git.join("objects").join(&sha[..2]).join(&sha[2..]);
    std::fs::remove_file(loose(&tag)).unwrap();
    std::fs::copy(loose(&alt_tag), loose(&tag)).unwrap();
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).unwrap();
    let err = locked(&ws, || link.merge(Some(&tip))).unwrap_err();
    assert_eq!(err.code().as_str(), "SYNC_REPO_DAMAGED", "{err}");
    assert!(
        err.to_string().contains("does not hash to its name"),
        "{err}"
    );

    // Pointing the remote ref directly at a tree object must report REMOTE_DAMAGED, not
    // SYNC_REPO_DAMAGED.
    let tree = plumbing_in(origin, &["rev-parse", &format!("{commit}^{{tree}}")], None);
    plumbing_in(
        origin,
        &["update-ref", "refs/beads/journal", &tree, &tag],
        None,
    );
    let ws_c = workspace(&c, origin, &[]);
    let mut link_c = Link::new(&ws_c, &Endpoint::at(origin).unwrap()).unwrap();
    let tree_tip = locked(&ws_c, || link_c.fetch())
        .unwrap()
        .expect("fetched tree");
    let err = locked(&ws_c, || link_c.merge(Some(&tree_tip))).unwrap_err();
    assert_eq!(err.code().as_str(), "REMOTE_DAMAGED", "{err}");
    assert!(
        err.to_string()
            .contains("points to a tree object instead of a commit"),
        "{err}"
    );
}
