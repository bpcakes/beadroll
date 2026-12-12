mod publication;
mod recovery;
mod reports;
mod retry_counts;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, PublicationState, Workspace, glob_ending, pending_files};
use beadroll_sync::{Emitter, Error, Mode, ROUNDS, Synced, synchronise};
use beadroll_test_support::events::titled;
use beadroll_test_support::{
    Machine, executable, git_on_path, loose_object, shell_quoted, unpack_objects,
};

use crate::support::{
    Gate, actor, alongside, claim_command, sandbox, settings, shared_issue, workspace,
};

fn set_title_and_claim(emitter: &mut Emitter<'_>, uid: EventId, mode: Mode) -> Result<Mode, Error> {
    emitter.emit(OpName::Set, Some(uid), titled("after"), None)?;
    let claim = Fields::new()
        .with("mode", mode.as_str())
        .with("generation", 1)
        .into_object();
    emitter.emit(OpName::Claim, Some(uid), claim, None)?;
    Ok(mode)
}

#[test]
fn fixture_git_writes_ignore_inherited_repository_and_object_routing() {
    beadroll_test_support::assert_git_isolation(&[
        "rounds::a_rebuild_after_merging_keeps_the_pulled_count",
    ]);
}

#[test]
fn fixture_git_isolation_keeps_the_selected_binary_without_a_default() {
    let sandbox = sandbox();
    let machine = Machine::new(&sandbox, "selector");
    let profile = sandbox.root().join("test-profile");
    let deps = profile.join("deps");
    std::fs::create_dir_all(&deps).unwrap();
    let relocated = deps.join("sync-test");
    std::fs::copy(std::env::current_exe().unwrap(), &relocated).unwrap();
    assert!(!profile.join("bead").exists());
    let output = Command::new(&relocated)
        .args([
            "--exact",
            "rounds::fixture_git_writes_ignore_inherited_repository_and_object_routing",
            "--nocapture",
        ])
        .current_dir(sandbox.root())
        .env_clear()
        .envs(machine.env(None, "codex"))
        .env("BEAD_UNDER_TEST", sandbox.bead())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn damage_tip(sync_git: &Path, tip: &str) {
    unpack_objects(sync_git);
    let object = loose_object(sync_git, tip);
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(object, b"").unwrap();
}

fn sync_with_damaged_tip(
    ws: &Workspace,
    origin: &Path,
    gate: &Gate,
    tip: &str,
) -> Result<Synced, Error> {
    let sync_git = ws.dir.join("sync.git");
    let (result, met) = alongside(
        || synchronise(ws, &Endpoint::at(origin).unwrap()),
        |done| gate.meet(done, || damage_tip(&sync_git, tip)),
    );
    assert!(met.is_some(), "sync reached the gate");
    result
}

fn damage_twice<T>(ws: &Workspace, tip: &str, gates: [&Gate; 2], run: impl FnOnce() -> T) -> T {
    let sync_git = ws.dir.join("sync.git");
    let (result, met) = alongside(run, |done| {
        gates.map(|gate| gate.meet(done, || damage_tip(&sync_git, tip)))
    });
    assert!(met.iter().all(Option::is_some), "both damage gates reached");
    result
}

fn damaged_copies(store: &Path) -> usize {
    std::fs::read_dir(store)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("sync.git.damaged-")
        })
        .count()
}

#[test]
fn a_rebuild_after_merging_keeps_the_pulled_count() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    b.bead(["sync"]);
    b.bead(["create", "from b"]);
    a.bead(["create", "from a", "--offline"]);
    let tip = sandbox.journal_tip();
    let gate = Gate::new(&sandbox, "after-merge");
    let faults = format!("publish.before={};backoff@always=skip", gate.action());
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    ws.set_wrote(PublicationState::Unpublished);
    let result = sync_with_damaged_tip(&ws, sandbox.origin(), &gate, &tip);
    let synced = result.expect("the rebuilt round publishes");
    assert_eq!((synced.pulled, synced.pushed, synced.attempts), (1, 1, 2));
    assert_eq!(synced.issues, 2);
    assert!(synced.sync_repo_rebuilt.is_some());
    assert_eq!(ws.settings.failpoints.hits("backoff"), 0);
    assert!(!ws.wrote());
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export());
}

#[test]
fn a_second_damaged_round_stops_without_another_rebuild() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    a.bead(["create", "local edit", "--offline"]);
    let tip = sandbox.journal_tip();
    let fetched = Gate::new(&sandbox, "fetched");
    let publishing = Gate::new(&sandbox, "publishing");
    let faults = format!(
        "fetch.fetched={};publish.before={};backoff@always=skip;sync.keys-before@nth(1000000)=sleep(0)",
        fetched.action(),
        publishing.action()
    );
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    ws.set_wrote(PublicationState::Unpublished);
    let result = damage_twice(&ws, &tip, [&fetched, &publishing], || {
        synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap())
    });
    assert!(
        matches!(result, Err(Error::SyncRepoDamaged(_))),
        "{result:?}"
    );
    assert_eq!(ws.settings.failpoints.hits("sync.keys-before"), 0);
    assert_eq!(damaged_copies(&ws.dir), 1);
    assert_eq!(ws.settings.failpoints.hits("backoff"), 0);
    assert!(ws.wrote());
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b").synced();
    assert_eq!(a.export(), b.export());
}

#[test]
fn a_round_spent_rebuilding_leaves_adoption_to_the_next_round() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    a.bead(["create", "published issue"]);
    let tip = sandbox.journal_tip();
    let gate = Gate::new(&sandbox, "before-mismatch");
    let faults = format!("fetch.fetched={};backoff@always=skip", gate.action());
    let mut ws = Workspace::new(
        settings(&a, &[("BEAD_FAILPOINTS", &faults)]),
        "url-derived-id",
        None,
        Some(sandbox.origin().as_os_str().to_owned()),
        beadroll_store::Configuration::default(),
    )
    .unwrap();
    ws.derived = Some(ws.id.clone());
    let result = sync_with_damaged_tip(&ws, sandbox.origin(), &gate, &tip);
    let synced = result.expect("the round after the rebuild adopts");
    assert_eq!(damaged_copies(&ws.dir), 1, "the first round rebuilt");
    assert_eq!((synced.attempts, synced.issues), (1, 1));
    assert!(ws.settings.home().unwrap().join("moved.json").exists());
    assert_eq!(ws.settings.failpoints.hits("backoff"), 0);
}

fn git_that_always_loses(sandbox: &beadroll_test_support::Sandbox) -> String {
    let real = git_on_path();
    let script = r#"#!/bin/sh
if [ "$1" = push ]; then
  ahead() {
    GIT_AUTHOR_NAME=other GIT_AUTHOR_EMAIL=other@example.invalid \
    GIT_COMMITTER_NAME=other GIT_COMMITTER_EMAIL=other@example.invalid \
    @git@ --git-dir @origin@ "$@"
  }
  tip=$(ahead rev-parse refs/beads/journal) || exit 1
  tree=$(ahead rev-parse "$tip^{tree}") || exit 1
  moved=$(ahead commit-tree "$tree" -p "$tip" -m 'someone else first') || exit 1
  ahead update-ref refs/beads/journal "$moved" || exit 1
fi
exec @git@ "$@"
"#
    .replace("@git@", &shell_quoted(&real))
    .replace("@origin@", &shell_quoted(sandbox.origin()));
    let folder = sandbox.root().join("git-that-always-loses");
    std::fs::create_dir(&folder).unwrap();
    executable(folder.join("git"), script);
    format!(
        "{}:{}",
        folder.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn the_last_round_is_not_followed_by_a_wait() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let key = a.create("contended");
    a.bead(["create", "something to push", "--offline"]);
    let path = git_that_always_loses(&sandbox);
    let vars = [
        ("PATH", path.as_str()),
        ("BEAD_FAILPOINTS", "backoff@always=skip"),
    ];
    let between = u64::from(ROUNDS) - 1;

    let ws = workspace(&a, sandbox.origin(), &vars);
    ws.set_wrote(PublicationState::Unpublished);
    let lost = synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap_err();
    assert!(matches!(lost, Error::SyncConflict(_)), "{lost}");
    assert_eq!(ws.settings.failpoints.hits("backoff"), between);

    let ws = workspace(&a, sandbox.origin(), &vars);
    let lost = claim_command(&ws, &actor(&a), &key).unwrap_err();
    assert!(matches!(lost, Error::SyncConflict(_)), "{lost}");
    assert_eq!(ws.settings.failpoints.hits("backoff"), between);
}

#[test]
fn a_damaged_claim_publish_rebuilds_without_a_spurious_fence_commit() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "claimable");
    let before_tip = sandbox.journal_tip();
    let gate = Gate::new(&sandbox, "claim-publish");
    let faults = format!("publish.before={};backoff@always=skip", gate.action());
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let (result, met) = alongside(
        || claim_command(&ws, &actor(&a), &key),
        |done| gate.meet(done, || damage_tip(&ws.dir.join("sync.git"), &before_tip)),
    );
    assert!(met.is_some(), "claim reached publish.before");
    assert_eq!(result.expect("rebuilt claim succeeds"), Mode::Online);
    assert!(pending_files(&ws).unwrap().is_empty());
    assert!(glob_ending(&ws.dir.join("pending"), ".command").is_empty());
    let added = sandbox.origin_git([
        "rev-list",
        "--count",
        &format!("{before_tip}..refs/beads/journal"),
    ]);
    assert_eq!(
        added.trim(),
        "1",
        "only the claim commit should be pushed, with no spurious fence commit"
    );
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export());
}

#[test]
fn a_second_damaged_claim_leaves_no_orphan_pending_attempt() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let key = a.create("claimable");
    let before_tip = sandbox.journal_tip();
    let fetched = Gate::new(&sandbox, "claim-fetched");
    let publishing = Gate::new(&sandbox, "claim-publishing");
    let faults = format!(
        "fetch.fetched={};publish.before={};backoff@always=skip",
        fetched.action(),
        publishing.action()
    );
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let result = damage_twice(&ws, &before_tip, [&fetched, &publishing], || {
        claim_command(&ws, &actor(&a), &key)
    });
    assert!(
        matches!(result, Err(Error::SyncRepoDamaged(_))),
        "{result:?}"
    );
    assert!(
        pending_files(&ws).unwrap().is_empty(),
        "no orphan pending attempt"
    );
    assert!(
        glob_ending(&ws.dir.join("pending"), ".command").is_empty(),
        "no orphan receipt"
    );
    let after_tip = sandbox.journal_tip();
    assert_eq!(after_tip, before_tip);
}
