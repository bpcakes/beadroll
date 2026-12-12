mod drops;

use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{Actor, LockState, Workspace};
use beadroll_test_support::events::writer_id;
use beadroll_test_support::{Machine, Sandbox, built_bead, json};

use super::materialized::Materialized;
use super::{Spent, Tx, locked};
use crate::Error;
use crate::testing::machine_workspace;

#[derive(Debug)]
pub(crate) struct DropProbe {
    lock: PathBuf,
    observed: Arc<Mutex<Vec<LockState>>>,
    armed: bool,
}

impl DropProbe {
    pub(crate) fn new(lock: PathBuf, observed: Arc<Mutex<Vec<LockState>>>) -> Self {
        Self {
            lock,
            observed,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let file = File::options()
            .read(true)
            .write(true)
            .open(&self.lock)
            .expect("the existing store lock");
        let state = match file.try_lock() {
            Ok(()) => LockState::Unlocked,
            Err(TryLockError::WouldBlock) => LockState::Locked,
            Err(TryLockError::Error(error)) => panic!("probe the store lock: {error}"),
        };
        self.observed.lock().expect("observations").push(state);
    }
}

impl Spent {
    pub(crate) fn observe_drop(&mut self, lock: PathBuf) -> Arc<Mutex<Vec<LockState>>> {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let slot = match &mut self.materialized {
            Materialized::Projected { drop_probe, .. }
            | Materialized::Replayed { drop_probe, .. } => drop_probe,
            Materialized::ReplayNeeded => panic!("no retained view to observe"),
        };
        *slot = Some(DropProbe::new(lock, Arc::clone(&observed)));
        observed
    }
}

struct Fixture {
    ws: Workspace,
    actor: Actor,
    key: String,
    _sandbox: Sandbox,
}

impl Fixture {
    fn new(fault: &str) -> Self {
        let sandbox = Sandbox::new(built_bead());
        let machine = Machine::new(&sandbox, "a").with_bead(built_bead());
        machine.bead(["init", "--prefix", "ex"]);
        let key = machine.bead(["create", "x"]).expect("an issue")["id"]
            .as_str()
            .expect("an issue key")
            .to_owned();
        let ws = machine_workspace(&sandbox, &machine, fault);
        Self {
            ws,
            actor: Actor::writable(json!({"agent": "codex", "thread": "drop-order"})),
            key,
            _sandbox: sandbox,
        }
    }
}

#[test]
fn the_minted_create_id_is_its_issue_and_the_target_of_following_events() {
    let fixture = Fixture::new("");
    locked(&fixture.ws, || -> Result<(), Error> {
        let mut tx = Tx::new(&fixture.ws, &fixture.actor)?;
        let minted = tx.mint();
        let uid = minted.id();
        let key = tx.state()?.mint_key(uid, None).unwrap();
        let data = beadroll_core::json::Fields::new()
            .with("key", key.as_str())
            .with("fields", Object::new())
            .into_object();
        assert_eq!(tx.emit(OpName::Create, None, data, Some(minted))?, uid);
        let note = tx.emit(OpName::Comment, Some(uid), comment(), None)?;
        assert_eq!(tx.emitted[0].value["id"], Value::from(uid));
        assert_eq!(tx.emitted[0].value["issue"], Value::from(uid));
        assert_eq!(tx.emitted[1].value["id"], Value::from(note));
        assert_eq!(tx.emitted[1].value["issue"], Value::from(uid));
        assert_eq!(tx.state()?.issue(uid).unwrap().key(), key);
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_projection_waiting_for_a_cause_is_set_aside_before_batch_preparation() {
    use beadroll_core::projection::Record;
    use beadroll_test_support::events::{Event, id};

    let fixture = Fixture::new("journal.after-enumerate@always=sleep(0)");
    let ws = &fixture.ws;
    let waiting = Event::new(&id(2), "create")
        .replica("0000bb02")
        .deps(&[&id(1)])
        .data(json!({"key": "ex-waiting", "fields": {}}))
        .json();
    beadroll_store::append_events(ws, writer_id("0000bb02"), [waiting]).unwrap();
    let projection = beadroll_store::projection(ws).unwrap();
    assert!(!projection.extendable());
    let mut view = Materialized::projected(projection);
    let cause = Record {
        value: Event::new(&id(1), "create")
            .replica("0000aa01")
            .data(json!({"key": "ex-cause", "fields": {}}))
            .json(),
        replica: "0000aa01".into(),
        origin: String::new(),
        order: beadroll_core::journal::JournalOrder::Sequenced,
    };
    let reads = || ws.settings.failpoints.hits("journal.after-enumerate");
    let before = reads();
    let visits = std::cell::Cell::new(0);
    let emitted = std::iter::once(&cause).inspect(|_| {
        assert_eq!(reads(), before + 1, "record visited before full replay");
        visits.set(visits.get() + 1);
    });
    view.ensure(ws, writer_id("0000aa01"), emitted, None)
        .unwrap();
    assert_eq!(visits.get(), 1);
    assert!(matches!(view, Materialized::Replayed { applied: 1, .. }));
    assert!(view.state().unwrap().resolve("ex-waiting").is_some());
}

#[test]
fn replay_recovers_the_suffix_that_batch_preparation_leaves_unread() {
    use beadroll_core::projection::Record;
    use beadroll_test_support::events::{Event, id};

    let fixture = Fixture::new("");
    let projection = beadroll_store::projection(&fixture.ws).unwrap();
    assert!(projection.extendable());
    let mut view = Materialized::projected(projection);
    let create = Event::new(&id(1), "create")
        .replica("0000aa01")
        .data(json!({"key": "ex-after", "fields": {}}))
        .json();
    let records = [Value::Null, create].map(|value| Record {
        value,
        replica: "0000aa01".into(),
        origin: String::new(),
        order: beadroll_core::journal::JournalOrder::Sequenced,
    });
    let visits = [std::cell::Cell::new(0), std::cell::Cell::new(0)];
    let emitted = records.iter().enumerate().map(|(i, record)| {
        visits[i].set(visits[i].get() + 1);
        record
    });
    view.ensure(&fixture.ws, writer_id("0000aa01"), emitted, None)
        .unwrap();
    assert_eq!(visits.map(std::cell::Cell::into_inner), [2, 1]);
    assert!(matches!(view, Materialized::Replayed { applied: 2, .. }));
    assert!(view.state().unwrap().resolve("ex-after").is_some());
}

#[test]
fn an_event_nested_past_a_hundred_levels_is_refused() {
    let fixture = Fixture::new("");
    let nested = |depth: usize| {
        (0..depth).fold(Value::Array(Vec::new()), |inner, _| {
            Value::Array(vec![inner])
        })
    };
    locked(&fixture.ws, || -> Result<(), Error> {
        let mut tx = Tx::new(&fixture.ws, &fixture.actor)?;
        let uid = tx.state()?.resolve(&fixture.key).unwrap().uid();
        let comment = |depth: usize| {
            let mut data = Object::new();
            data.insert("text".into(), Value::from("deep"));
            data.insert("x_deep".into(), nested(depth - 1));
            data
        };
        tx.emit(OpName::Comment, Some(uid), comment(98), None)?;
        let refused = tx.emit(OpName::Comment, Some(uid), comment(99), None);
        match refused {
            Err(Error::Validation(message)) => {
                assert!(message.contains("more than 100 levels"), "{message}");
            }
            other => panic!("not refused as too deep: {other:?}"),
        }
        assert_eq!(tx.emitted.len(), 1, "the refused event was recorded");
        Ok(())
    })
    .unwrap();
}

#[test]
fn validation_mentioning_timestamp_is_not_mistaken_for_a_clock_past_2100() {
    let fixture = Fixture::new("");
    locked(&fixture.ws, || -> Result<(), Error> {
        let mut tx = Tx::new(&fixture.ws, &fixture.actor)?;
        let uid = tx.state()?.resolve(&fixture.key).unwrap().uid();
        let mut fields = Object::new();
        fields.insert("timestamp".into(), Value::from("2026-01-01T00:00:00Z"));
        let mut data = Object::new();
        data.insert("fields".into(), Value::from(fields));
        let refused = tx.emit(OpName::Set, Some(uid), data, None);
        assert_eq!(
            refused,
            Err(Error::Validation(
                "field 'timestamp' is not writable".to_owned()
            ))
        );
        Ok(())
    })
    .unwrap();

    let future = Fixture::new("clock@always=at(4429000000000000000)");
    locked(&future.ws, || -> Result<(), Error> {
        let mut tx = Tx::new(&future.ws, &future.actor)?;
        let uid = tx.state()?.resolve(&future.key).unwrap().uid();
        let refused = tx.emit(OpName::Comment, Some(uid), comment(), None);
        assert_eq!(
            refused,
            Err(Error::Validation(
                "the clock is beyond the year 2100; fix it before writing".to_owned()
            ))
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn attempt_emission_is_scoped_even_after_an_error() {
    let fixture = Fixture::new("");
    locked(&fixture.ws, || -> Result<(), Error> {
        let mut tx = Tx::new(&fixture.ws, &fixture.actor)?;
        let uid = tx.state()?.resolve(&fixture.key).unwrap().uid();
        tx.emit(OpName::Comment, Some(uid), comment(), None)?;
        {
            let mut attempt = tx.attempt();
            attempt.emit(OpName::Comment, Some(uid), comment(), None)?;
            let (_, mut emitter) = attempt.lend()?;
            emitter.emit(OpName::Comment, Some(uid), comment(), None)?;
            let mut malformed = Object::new();
            malformed.insert("text".into(), Value::from(1));
            assert!(
                emitter
                    .emit(OpName::Comment, Some(uid), malformed, None)
                    .is_err()
            );
        }
        let summary = tx.ownership().summary();
        assert_eq!(summary.len(), 2);
        for (event, record) in summary.iter().zip(&tx.emitted[1..]) {
            assert_eq!(event.id.to_string(), record.value["id"].as_str().unwrap());
            assert_eq!(event.issue, uid);
            assert_eq!(event.op, OpName::Comment);
        }
        let after = tx.emit(OpName::Comment, Some(uid), comment(), None);
        assert!(matches!(after, Err(Error::Validation(_))), "{after:?}");
        assert_eq!(
            tx.emitted
                .iter()
                .map(|record| record.order)
                .collect::<Vec<_>>(),
            [
                beadroll_core::journal::JournalOrder::Sequenced,
                beadroll_core::journal::JournalOrder::Attempt,
                beadroll_core::journal::JournalOrder::Attempt,
            ]
        );
        assert_eq!(
            tx.ownership().payload()?.events(),
            [tx.emitted[1].value.clone(), tx.emitted[2].value.clone()]
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_create_the_state_applies_is_a_parent_only_if_replay_made_it() {
    use std::collections::HashMap;

    use beadroll_core::id::EventId;
    use beadroll_core::journal::Journal;

    use super::{Made, parent_problem};

    let state = beadroll_core::replay::replay(Journal::new()).expect("an empty state");
    let made = EventId::parse("0190a8a2-5e9a-7000-8000-000000000001").expect("an id");
    let created = HashMap::from([(made, 3)]);
    let mut data = Object::new();
    data.insert("parent".into(), Value::from(made.to_string()));
    let judged = |applied| {
        let made = Made {
            state: Some(&state),
            applied,
        };
        parent_problem(made, &created, OpName::Create, &data)
    };
    assert!(judged(3).is_ok());
    assert!(matches!(judged(4), Err(Error::Validation(_))));
    let none = Made {
        state: None,
        applied: 0,
    };
    assert!(parent_problem(none, &created, OpName::Create, &data).is_ok());
}

#[test]
fn a_record_of_the_journal_after_the_attempt_began_is_refused() {
    let fixture = Fixture::new("");
    locked(&fixture.ws, || -> Result<(), Error> {
        let mut tx = Tx::new(&fixture.ws, &fixture.actor)?;
        let uid = tx.state()?.resolve(&fixture.key).unwrap().uid();
        let labels = || {
            let mut data = Object::new();
            data.insert("labels".into(), Value::Array(vec![Value::from("ui")]));
            data
        };
        let journal = tx.emit(OpName::Comment, Some(uid), comment(), None)?;
        let attempted = tx.attempt().emit(OpName::LabelAdd, Some(uid), labels(), None)?;
        let deps = |tx: &Tx<'_>, at: usize| -> Vec<String> {
            match &tx.emitted[at].value["deps"] {
                Value::Array(deps) => deps.iter().map(|dep| dep.as_str().unwrap().into()).collect(),
                _ => Vec::new(),
            }
        };
        assert_eq!(deps(&tx, 1), [journal.to_string()], "the attempt on the journal");
        let refused = |judged: Result<_, Error>| {
            matches!(&judged, Err(Error::Validation(problem)) if problem.contains("attempt"))
        };
        for read_between in [false, true] {
            if read_between {
                tx.state()?;
            }
            let undone = tx.emit(OpName::LabelRemove, Some(uid), labels(), None);
            assert!(refused(undone), "read between: {read_between}");
            let elsewhere = tx.emit(OpName::Comment, None, comment(), None);
            assert!(refused(elsewhere), "read between: {read_between}");
            let mut claim = Object::new();
            claim.insert("mode".into(), Value::from("online"));
            claim.insert("generation".into(), Value::from(1));
            assert!(tx.emit(OpName::Claim, Some(uid), claim, None).is_ok(), "an attempt's");
        }
        assert_eq!(tx.emitted.len(), 4, "nothing refused recorded");
        let after = tx.attempt().emit(OpName::LabelRemove, Some(uid), labels(), None)?;
        assert_eq!(deps(&tx, 4), [tx.emitted[3].value["id"].as_str().unwrap().to_owned()]);
        assert!(after != attempted);
        Ok(())
    })
    .unwrap();
}

fn comment() -> Object {
    let mut data = Object::new();
    data.insert("text".into(), Value::from("comment"));
    data
}
