use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use beadroll_core::code::Code;
use beadroll_core::json::{Format, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_store::{
    Actor, Endpoint, LockState, Workspace, append_events, pending_files, replica_id,
};
use beadroll_test_support::events::writer_id;
use beadroll_test_support::{Gate, Sandbox, built_bead, events, json};

use super::Link;
use super::tests::fixture;
use crate::tx::{DropProbe, with_lock_deferred, with_lock_keeping};
use crate::{Error, Mode, NetworkMode, coordinated_for_answer, synchronise};

struct Observation {
    lock: PathBuf,
    states: Arc<Mutex<Vec<LockState>>>,
}

thread_local! {
    static OBSERVATION: RefCell<Option<Observation>> = const { RefCell::new(None) };
}

pub(super) fn probe(ws: &Workspace) -> Option<DropProbe> {
    OBSERVATION.with_borrow(|slot| {
        slot.as_ref()
            .filter(|observation| observation.lock == ws.dir.join("lock"))
            .map(|observation| {
                DropProbe::new(observation.lock.clone(), Arc::clone(&observation.states))
            })
    })
}

struct Observing;

impl Drop for Observing {
    fn drop(&mut self) {
        OBSERVATION.with_borrow_mut(|slot| *slot = None);
    }
}

fn observe<T>(ws: &Workspace, body: impl FnOnce() -> T) -> (T, Vec<LockState>) {
    let states = Arc::new(Mutex::new(Vec::new()));
    OBSERVATION.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "observations must not nest");
        *slot = Some(Observation {
            lock: ws.dir.join("lock"),
            states: Arc::clone(&states),
        });
    });
    let _observing = Observing;
    let result = body();
    let states = states.lock().unwrap().clone();
    (result, states)
}

#[test]
fn merge_drop_probe_detects_destruction_while_locked() {
    let (_sandbox, ws) = fixture("");
    let (result, states) = observe(&ws, || {
        with_lock_deferred(&ws, |_, _| -> Result<(), Error> {
            let probe = probe(&ws).expect("active observation probe");
            drop(probe);
            Ok(())
        })
    });
    result.unwrap();
    assert_eq!(states, [LockState::Locked]);
}

#[test]
fn dropping_a_locked_merge_defers_its_destruction_until_unlocked() {
    let (sandbox, ws) = fixture("");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let (result, states) = observe(&ws, || {
        with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
            let tip = link.fetch()?;
            let merged = link.merge_from(tip.as_deref(), deferred)?;
            drop(merged);
            Ok(())
        })
    });
    result.unwrap();
    assert_eq!(states, [LockState::Unlocked]);
}

#[test]
fn replacing_a_kept_merge_defers_the_prior_view_until_unlocked() {
    let (sandbox, ws) = fixture("");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let second_issue = events::Event::new(&events::id(11), "create")
        .replica("bbbb0002")
        .data(json!({"key": "ex-second", "fields": {}}))
        .json();
    let ((result, kept), states) = observe(&ws, || {
        with_lock_keeping(&ws, |_, deferred, out| -> Result<(), Error> {
            let tip = link.fetch()?;
            let first = link.merge_from(tip.as_deref(), deferred)?;
            assert_eq!(first.state.as_ref().unwrap().state().issues().count(), 1);
            append_events(&ws, writer_id("bbbb0002"), [second_issue.clone()])?;
            let second = link.merge_from(tip.as_deref(), deferred)?;
            assert_eq!(second.state.as_ref().unwrap().state().issues().count(), 2);
            out.keep(first.state);
            out.keep(second.state);
            Ok(())
        })
    });
    result.unwrap();
    let kept = kept.expect("the second merge stays alive");
    assert_eq!(kept.state().issues().count(), 2);
    assert_eq!(states, [LockState::Unlocked]);
    drop(kept);

    let third_issue = events::Event::new(&events::id(12), "create")
        .replica("bbbb0003")
        .data(json!({"key": "ex-third", "fields": {}}))
        .json();
    let (result, states) = observe(&ws, || -> Result<(), Error> {
        let (result, kept) = with_lock_keeping(&ws, |_, deferred, out| -> Result<(), Error> {
            let tip = link.fetch()?;
            let first = link.merge_from(tip.as_deref(), deferred)?;
            assert_eq!(first.state.as_ref().unwrap().state().issues().count(), 2);
            append_events(&ws, writer_id("bbbb0003"), [third_issue.clone()])?;
            let second = link.merge_from(tip.as_deref(), deferred)?;
            assert_eq!(second.state.as_ref().unwrap().state().issues().count(), 3);
            out.keep(first.state);
            out.keep(second.state);
            Ok(())
        });
        result?;
        let kept = kept.expect("the second merge");
        assert_eq!(kept.state().issues().count(), 3);
        drop(kept);
        Ok(())
    });
    result.unwrap();
    assert_eq!(states, [LockState::Unlocked, LockState::Unlocked]);
}

#[test]
fn dropping_a_locked_merge_defers_its_facts_until_unlocked() {
    let (sandbox, ws) = fixture("");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
        let tip = link.fetch()?;
        let mut merged = link.merge_from(tip.as_deref(), deferred)?;
        merged.facts.drop_probe = Some(DropProbe::new(ws.dir.join("lock"), Arc::clone(&observed)));
        let _forks = std::mem::take(&mut merged.facts.forks);
        let _confirmed = std::mem::take(&mut merged.facts.confirmed);
        drop(merged);
        Ok(())
    })
    .unwrap();
    assert_eq!(*observed.lock().unwrap(), [LockState::Unlocked]);
}

#[test]
fn failed_sync_destroys_its_unused_merge_after_unlocking() {
    let (sandbox, ws) = fixture("publish.result=error(IO)");
    let (result, states) = observe(&ws, || {
        synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap())
    });
    assert_eq!(result.unwrap_err().code(), Code::Io);
    assert_eq!(ws.settings.failpoints.hits("publish.result"), 1);
    assert_eq!(states, [LockState::Unlocked]);
}

#[test]
fn accepted_receipt_destroys_its_unused_merge_after_unlocking() {
    let (_sandbox, ws) = fixture("ownership.after-confirm=error(IO)");
    let actor = Actor::writable(json!({"agent": "codex", "thread": "merge-drop"}));
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "claim"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let result = coordinated_for_answer(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        &signature,
        |tx, mode| -> Result<_, Error> {
            let uid = tx.state()?.issues().next().unwrap().uid();
            let mut data = Object::new();
            data.insert("mode".into(), Value::from(mode.as_str()));
            data.insert("generation".into(), Value::from(1));
            tx.emit(OpName::Claim, Some(uid), data, None)?;
            Ok(mode)
        },
    );
    assert_eq!(result.unwrap_err().code(), Code::Io);
    assert_eq!(ws.settings.failpoints.hits("ownership.after-confirm"), 1);
    assert_eq!(pending_files(&ws).unwrap().len(), 1);
    let (result, states) = observe(&ws, || {
        coordinated_for_answer(
            &ws,
            &actor,
            NetworkMode::Online,
            None,
            &signature,
            |_, _| -> Result<Mode, Error> { panic!("accepted receipt must skip the build") },
        )
    });
    let done = result.unwrap();
    let crate::Coordinated::Recognized(accepted) = done else {
        panic!("expected recognized receipt")
    };
    accepted.retire().unwrap();
    assert!(pending_files(&ws).unwrap().is_empty());
    assert_eq!(states, [LockState::Unlocked]);
}

#[test]
fn failed_reporting_merge_destroys_its_starting_projection_after_unlocking() {
    let (sandbox, ws) = fixture("");
    let own = replica_id(&ws.settings).unwrap().expect("own replica");
    let forked = events::Event::new(&events::id(8), "create")
        .replica(own.as_str())
        .data(json!({"key": "ex-forked", "fields": {}}))
        .json();
    let line = format!(
        "{}\n",
        write(&forked, Format::COMPACT).expect("compact event")
    );
    std::fs::write(ws.events_dir.join(own.as_str()).join("000001.jsonl"), line).unwrap();
    let (result, states) = observe(&ws, || {
        synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap())
    });
    assert!(matches!(result, Err(Error::JournalFork(_))), "{result:?}");
    assert_eq!(states, [LockState::Unlocked]);
}

#[test]
fn merge_with_own_chain_break_destroys_its_projection_after_unlocking() {
    let (sandbox, ws) = fixture("");
    let own = replica_id(&ws.settings).unwrap().expect("own replica");
    let broken = events::Event::new(&events::id(9), "create")
        .replica(own.as_str())
        .data(json!({"key": "ex-broken", "fields": {}}))
        .json();
    append_events(&ws, own, [broken]).unwrap();
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let (result, states) = observe(&ws, || {
        with_lock_deferred(&ws, |_, deferred| -> Result<(), Error> {
            let tip = link.fetch()?;
            link.merge_from(tip.as_deref(), deferred)?;
            Ok(())
        })
    });
    assert!(matches!(result, Err(Error::JournalFork(_))), "{result:?}");
    assert_eq!(states, [LockState::Unlocked]);
}

#[test]
fn coordinated_stale_merge_and_failed_tx_start_destroy_merged_views_after_unlocking() {
    let gate_sandbox = Sandbox::new(built_bead());
    let gate = Gate::new(&gate_sandbox, "stale-window");
    let (sandbox, ws) = fixture(&format!("ownership.before-transaction={}", gate.action()));
    let actor = Actor::writable(json!({"agent": "codex", "thread": "stale-drop"}));
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "claim"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let extra = events::Event::new(&events::id(10), "create")
        .replica("bbbb0002")
        .data(json!({"key": "ex-window", "fields": {}}))
        .json();
    let foreign_dir = ws.events_dir.join("bbbb0002");
    let foreign_seg = foreign_dir.join("000001.jsonl");
    let line = format!(
        "{}\n",
        write(&extra, Format::COMPACT).expect("compact event")
    );
    let ((result, states), met) = std::thread::scope(|scope| {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter = std::sync::Arc::clone(&done);
        let side = scope.spawn(move || {
            gate.meet(
                &|| waiter.load(std::sync::atomic::Ordering::Acquire),
                || {
                    std::fs::create_dir_all(&foreign_dir).unwrap();
                    std::fs::write(&foreign_seg, &line).unwrap();
                },
            )
        });
        let outcome = observe(&ws, || {
            coordinated_for_answer(
                &ws,
                &actor,
                NetworkMode::Online,
                None,
                &signature,
                |_, mode| -> Result<Mode, Error> { Ok(mode) },
            )
        });
        done.store(true, std::sync::atomic::Ordering::Release);
        (outcome, side.join().unwrap())
    });
    assert!(met.is_some(), "stale-window gate reached");
    assert_eq!(result.unwrap().mode(), Mode::Online);
    assert_eq!(states, [LockState::Unlocked]);
    drop(sandbox);

    let fail_gate = Gate::new(&gate_sandbox, "tx-start-fail");
    let (_sandbox, ws) = fixture(&format!(
        "ownership.before-transaction={}",
        fail_gate.action()
    ));
    let replica_file = ws.settings.home().unwrap().join("replica.json");
    let ((result, states), met) = std::thread::scope(|scope| {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter = std::sync::Arc::clone(&done);
        let side = scope.spawn(move || {
            fail_gate.meet(
                &|| waiter.load(std::sync::atomic::Ordering::Acquire),
                || {
                    std::fs::write(&replica_file, b"{").unwrap();
                },
            )
        });
        let outcome = observe(&ws, || {
            coordinated_for_answer(
                &ws,
                &actor,
                NetworkMode::Online,
                None,
                &signature,
                |_, mode| -> Result<Mode, Error> { Ok(mode) },
            )
        });
        done.store(true, std::sync::atomic::Ordering::Release);
        (outcome, side.join().unwrap())
    });
    assert!(met.is_some(), "tx-start-fail gate reached");
    assert_eq!(result.unwrap_err().code(), Code::Identity);
    assert_eq!(states, [LockState::Unlocked]);
}
