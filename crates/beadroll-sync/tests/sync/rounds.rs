mod publication;
mod recovery;
mod reports;
mod retry_counts;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use beadroll_core::id::EventId;
use beadroll_core::op::OpName;
use beadroll_store::{PublicationState, Workspace};
use beadroll_sync::{Emitter, Error, Mode, ROUNDS};
use beadroll_test_support::events::{claim_data, titled};
use beadroll_test_support::{Machine, Sandbox, loose_object, unpack_objects};

use crate::support::{
    Gate, actor, alongside, assert_no_pending_ownership, claim_command, sandbox, settings,
    shared_issue, sync_at, tracker, workspace,
};

fn set_title_and_claim(emitter: &mut Emitter<'_>, uid: EventId, mode: Mode) -> Result<Mode, Error> {
    emitter.emit(OpName::Set, Some(uid), titled("after"), None)?;
    let claim = claim_data(mode.as_str(), 1);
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

fn damage_gates<const N: usize>(sandbox: &Sandbox, points: [&str; N]) -> ([Gate; N], String) {
    let mut faults = String::new();
    let gates = points.map(|point| {
        let gate = Gate::new(sandbox, point);
        faults.push_str(&gate.at(point));
        faults.push(';');
        gate
    });
    faults.push_str("backoff@always=skip");
    (gates, faults)
}

#[track_caller]
fn damage_during<T, const N: usize>(
    ws: &Workspace,
    tip: &str,
    gates: [Gate; N],
    run: impl FnOnce() -> T,
) -> T {
    let sync_git = ws.dir.join("sync.git");
    let (result, met) = alongside(run, |done| {
        gates.map(|gate| gate.meet(done, || damage_tip(&sync_git, tip)))
    });
    for (round, hit) in met.into_iter().enumerate() {
        assert!(hit.is_some(), "missed damage point {}", round + 1);
    }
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
    let (a, b) = sandbox.initialized_pair("ex");
    b.bead(["sync"]);
    b.bead(["create", "from b"]);
    a.bead(["create", "from a", "--offline"]);
    let tip = sandbox.journal_tip();
    let (gates, faults) = damage_gates(&sandbox, ["publish.before"]);
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    ws.set_wrote(PublicationState::Unpublished);
    let result = damage_during(&ws, &tip, gates, || sync_at(&ws, sandbox.origin()));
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
    let (sandbox, a) = tracker();
    a.bead(["create", "local edit", "--offline"]);
    let tip = sandbox.journal_tip();
    let (gates, mut faults) = damage_gates(&sandbox, ["fetch.fetched", "publish.before"]);
    faults.push_str(";sync.keys-before@nth(1000000)=sleep(0)");
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    ws.set_wrote(PublicationState::Unpublished);
    let result = damage_during(&ws, &tip, gates, || sync_at(&ws, sandbox.origin()));
    assert!(
        matches!(result, Err(Error::SyncRepoDamaged(_))),
        "{result:?}"
    );
    assert_eq!(ws.settings.failpoints.hits("sync.keys-before"), 0);
    assert_eq!(damaged_copies(&ws.dir), 1);
    assert_eq!(ws.settings.failpoints.hits("backoff"), 0);
    assert!(ws.wrote());
    a.bead(["sync"]);
    sandbox.peer_with_same_export("b", &a);
}

#[test]
fn a_round_spent_rebuilding_leaves_adoption_to_the_next_round() {
    let (sandbox, a) = tracker();
    a.bead(["create", "published issue"]);
    let tip = sandbox.journal_tip();
    let (gates, faults) = damage_gates(&sandbox, ["fetch.fetched"]);
    let mut ws = Workspace::new(
        settings(&a, &[("BEAD_FAILPOINTS", &faults)]),
        "url-derived-id",
        None,
        Some(sandbox.origin().as_os_str().to_owned()),
        beadroll_store::Configuration::default(),
    )
    .unwrap();
    ws.derived = Some(ws.id.clone());
    let result = damage_during(&ws, &tip, gates, || sync_at(&ws, sandbox.origin()));
    let synced = result.expect("the round after the rebuild adopts");
    assert_eq!(damaged_copies(&ws.dir), 1, "the first round rebuilt");
    assert_eq!((synced.attempts, synced.issues), (1, 1));
    assert!(ws.settings.home().unwrap().join("moved.json").exists());
    assert_eq!(ws.settings.failpoints.hits("backoff"), 0);
}

#[test]
fn the_last_round_is_not_followed_by_a_wait() {
    let (sandbox, a) = tracker();
    let key = a.create("contended");
    a.bead(["create", "something to push", "--offline"]);
    let counter = sandbox.root().join("competing-pushes.log");
    let path = sandbox.advance_before_push(&counter);
    let attempts = || std::fs::read_to_string(&counter).unwrap().lines().count();
    let rounds = usize::try_from(ROUNDS).unwrap();
    let vars = [
        ("PATH", path.to_str().expect("a UTF-8 test PATH")),
        ("BEAD_FAILPOINTS", "backoff@always=skip"),
    ];
    let between = u64::from(ROUNDS) - 1;

    let ws = workspace(&a, sandbox.origin(), &vars);
    ws.set_wrote(PublicationState::Unpublished);
    let lost = sync_at(&ws, sandbox.origin()).unwrap_err();
    assert!(matches!(lost, Error::SyncConflict(_)), "{lost}");
    assert_eq!(ws.settings.failpoints.hits("backoff"), between);
    assert_eq!(attempts(), rounds);

    let ws = workspace(&a, sandbox.origin(), &vars);
    let lost = claim_command(&ws, &actor(&a), &key).unwrap_err();
    assert!(matches!(lost, Error::SyncConflict(_)), "{lost}");
    assert_eq!(ws.settings.failpoints.hits("backoff"), between);
    assert_eq!(attempts(), 2 * rounds);
}

#[track_caller]
fn claim_with_damage<const N: usize>(
    sandbox: &Sandbox,
    machine: &Machine,
    key: &str,
    tip: &str,
    points: [&str; N],
) -> Result<Mode, Error> {
    let (gates, faults) = damage_gates(sandbox, points);
    let ws = workspace(machine, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let result = damage_during(&ws, tip, gates, || claim_command(&ws, &actor(machine), key));
    assert_no_pending_ownership(&ws);
    result
}

#[test]
fn a_damaged_claim_publish_rebuilds_without_a_spurious_fence_commit() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "claimable");
    let before_tip = sandbox.journal_tip();
    let result = claim_with_damage(&sandbox, &a, &key, &before_tip, ["publish.before"]);
    assert_eq!(result.expect("rebuilt claim succeeds"), Mode::Online);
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
    let (sandbox, a) = tracker();
    let key = a.create("claimable");
    let before_tip = sandbox.journal_tip();
    let result = claim_with_damage(
        &sandbox,
        &a,
        &key,
        &before_tip,
        ["fetch.fetched", "publish.before"],
    );
    assert!(
        matches!(result, Err(Error::SyncRepoDamaged(_))),
        "{result:?}"
    );
    let after_tip = sandbox.journal_tip();
    assert_eq!(after_tip, before_tip);
}
