use std::path::Path;

use beadroll_core::published::JournalPath;
use beadroll_git::Oid;
use beadroll_store::{Endpoint, LockState, Workspace};
use beadroll_test_support::{Machine, Sandbox, built_bead};

use super::{Link, stem};
use crate::synchronise::RenameBaseline;
use crate::testing::machine_workspace;
use crate::tx::{with_lock_deferred, with_lock_keeping};
use crate::{Error, locked};

pub(super) fn fixture(faults: &str) -> (Sandbox, Workspace) {
    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "first"]);
    let ws = machine_workspace(&sandbox, &a, faults);
    (sandbox, ws)
}

#[test]
fn completed_merges_keep_their_state_and_counts_across_failed_rounds() {
    let (sandbox, ws) = fixture("");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let mut baseline = RenameBaseline::Pending;
    let (first, first_state) = with_lock_keeping(&ws, |_, deferred, out| -> Result<_, Error> {
        let tip = link.fetch()?;
        let mut merged = link
            .merge_for_sync(tip.as_ref(), &mut baseline, deferred)
            .map_err(|failed| failed.error)?;
        out.keep(merged.state);
        Ok((merged.pulled, std::mem::take(&mut *merged.facts)))
    });
    let (first_pulled, first_facts) = first.unwrap();
    let first_state = first_state.unwrap();
    assert_eq!(first_state.state().issues().count(), 1);
    assert_eq!(first_pulled, 0);
    let original_counts = first_facts.remote_counts.clone();

    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    b.bead(["create", "second"]);
    with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        assert!(
            link.merge_for_sync(
                Some(&Oid::parse(&"1".repeat(40)).unwrap()),
                &mut baseline,
                deferred
            )
            .is_err()
        );
        let tip = link.fetch()?;
        let second = link
            .merge_for_sync(tip.as_ref(), &mut baseline, deferred)
            .map_err(|failed| failed.error)?;
        assert_eq!(
            (
                second.pulled,
                second.state.as_ref().unwrap().state().issues().count()
            ),
            (1, 2)
        );
        assert_eq!(link.unpublished_after(&second)?, 0);
        assert_ne!(second.facts.remote_counts, original_counts);
        assert_eq!(first_state.state().issues().count(), 1);
        assert_eq!(first_facts.remote_counts, original_counts);
        assert_eq!(link.merge(tip.as_ref())?, 0);
        assert_eq!(link.remote_counts, second.facts.remote_counts);
        assert_eq!(link.unpublished()?, 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn public_merge_keeps_its_view_until_the_link_is_dropped() {
    let (sandbox, ws) = fixture("");
    for expected in [LockState::Locked, LockState::Unlocked] {
        let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
        let observed = locked(&ws, || -> Result<_, Error> {
            let tip = link.fetch()?;
            link.merge(tip.as_ref())?;
            let observed = link.retained.observe_drop(ws.dir.join("lock"));
            assert!(observed.lock().unwrap().is_empty());
            if expected == LockState::Locked {
                drop(std::mem::take(&mut link.retained));
            }
            Ok(observed)
        })
        .unwrap();
        drop(link);
        assert_eq!(*observed.lock().unwrap(), [expected]);
    }
}

#[test]
fn published_paths_are_told_apart_by_their_shape() {
    assert!(JournalPath::is_canonical_attempt(
        "events/ab12cd34/claims/0190-ab.json"
    ));
    assert!(!JournalPath::is_canonical_attempt(
        "events/ab12cd34/claims/0190-AB.json"
    ));
    assert!(!JournalPath::is_canonical_attempt(
        "events/ab12cd34/claims/.json"
    ));
    assert!(!JournalPath::is_canonical_attempt(
        "events/ab12cd34/claims/..json"
    ));
    assert!(!JournalPath::is_canonical_attempt("events//claims/x.json"));
    assert!(JournalPath::is_canonical_segment(
        "events/ab12cd34/000001.jsonl"
    ));
    assert!(!JournalPath::is_canonical_segment(
        "events/ab12cd34/00a001.jsonl"
    ));
    assert!(!JournalPath::is_canonical_segment(
        "events/ab12cd34/claims/000001.jsonl"
    ));
    assert!(!JournalPath::is_canonical_segment(
        "events/ab12cd34/../000001.jsonl"
    ));
    for machine in [
        "",
        ".",
        "..",
        "0000AB01",
        "ab12cd3",
        "ab12cd345",
        "arbitrary-name",
        "ab12\ncd3",
        "ab12\tcd3",
        "\"ab12cd\"",
        "ab12 cd3",
        "ab12\x01cd3",
        "ab12cd3\0",
        "caf\u{e9}0001",
        "line\u{2028}sep",
    ] {
        let segment = format!("events/{machine}/000001.jsonl");
        let attempt = format!("events/{machine}/claims/0190-ab.json");
        assert!(!JournalPath::is_canonical_segment(&segment), "{segment:?}");
        assert!(!JournalPath::is_canonical_attempt(&attempt), "{attempt:?}");
    }
    assert_eq!(stem(Path::new("a/0190-ab.json")), "0190-ab");
    assert_eq!(stem(Path::new("a/.json")), ".json");
}
