use std::sync::{Arc, Mutex};

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::LockState;

use super::super::materialized::Materialized;
use super::super::{Tx, locked, with_lock_deferred, writing};
use super::{DropProbe, Fixture, comment};
use crate::{Error, Mode, NetworkMode, coordinated_for_answer};

#[derive(Clone, Copy, Debug)]
enum View {
    Projection,
    Replay,
}

#[derive(Clone, Copy, Debug)]
enum Write {
    Local,
    Coordinated,
}

impl Fixture {
    fn write(
        &self,
        write: Write,
        mut body: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, Error>,
    ) -> Result<Mode, Error> {
        match write {
            Write::Local => writing(&self.ws, &self.actor, |tx| body(tx, Mode::Local)),
            Write::Coordinated => coordinated_for_answer(
                &self.ws,
                &self.actor,
                NetworkMode::Online,
                None,
                "drop-order",
                |tx, mode| {
                    assert_eq!(mode, Mode::Online, "exercise the coordinated lock");
                    body(tx, mode)
                },
            )
            .map(|done| done.mode),
        }
    }
}

fn observe(tx: &mut Tx<'_>, view: View, observed: &Arc<Mutex<Vec<LockState>>>) {
    if matches!(view, View::Replay) {
        tx.materialized = Materialized::ReplayNeeded;
    }
    tx.state().expect("a materialized view");
    let slot = match (&mut tx.materialized, view) {
        (Materialized::Projected { drop_probe, .. }, View::Projection)
        | (Materialized::Replayed { drop_probe, .. }, View::Replay) => drop_probe,
        _ => panic!("the requested view was not materialized"),
    };
    *slot = Some(DropProbe::new(tx.ws.dir.join("lock"), Arc::clone(observed)));
}

#[test]
fn a_drop_probe_detects_a_view_destroyed_while_locked() {
    let fixture = Fixture::new("");
    for view in [View::Projection, View::Replay] {
        let observed = Arc::new(Mutex::new(Vec::new()));
        locked(&fixture.ws, || -> Result<(), Error> {
            let mut tx = Tx::new(&fixture.ws, &fixture.actor)?;
            observe(&mut tx, view, &observed);
            drop(tx);
            Ok(())
        })
        .expect("the locked control");
        assert_eq!(*observed.lock().unwrap(), [LockState::Locked]);
    }
}

#[test]
fn dropping_a_deferred_transaction_destroys_its_view_after_unlocking() {
    let fixture = Fixture::new("");
    for view in [View::Projection, View::Replay] {
        let observed = Arc::new(Mutex::new(Vec::new()));
        with_lock_deferred(&fixture.ws, |_, deferred| -> Result<(), Error> {
            let mut tx = Tx::new_deferred(&fixture.ws, &fixture.actor, deferred)?;
            observe(&mut tx, view, &observed);
            drop(tx);
            Ok(())
        })
        .expect("the deferred lock");
        assert_eq!(*observed.lock().unwrap(), [LockState::Unlocked]);
    }
}

#[test]
fn failed_append_keeps_unconsumed_records_for_deferred_drop_and_success_consumes_them() {
    let fixture = Fixture::new("");
    with_lock_deferred(&fixture.ws, |_, deferred| -> Result<(), Error> {
        let mut tx = Tx::new_deferred(&fixture.ws, &fixture.actor, deferred)?;
        let uid = tx.state()?.resolve(&fixture.key).unwrap().uid().to_string();
        tx.emit(OpName::Comment, Some(&uid), comment(), None)?;
        tx.emit(OpName::Comment, Some(&uid), comment(), None)?;
        let blocker = fixture
            .ws
            .events_dir
            .join(tx.replica())
            .join("999999.jsonl");
        std::fs::create_dir_all(&blocker).unwrap();
        let (mut prepared, _spent) = tx.prepare(deferred);
        assert_eq!(prepared.append(&fixture.ws).unwrap_err().code(), Code::Io);
        assert_eq!(prepared.emitted.len(), 2);

        std::fs::remove_dir(&blocker).unwrap();
        assert!(prepared.append(&fixture.ws)?);
        assert_eq!(prepared.emitted.len(), 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn failed_builds_destroy_the_view_after_unlocking() {
    for write in [Write::Local, Write::Coordinated] {
        let fixture = Fixture::new("");
        for view in [View::Projection, View::Replay] {
            let observed = Arc::new(Mutex::new(Vec::new()));
            let result = fixture.write(write, |tx, _| {
                observe(tx, view, &observed);
                Err(Error::Validation("body refused".to_owned()))
            });
            assert_eq!(result, Err(Error::Validation("body refused".to_owned())));
            assert_eq!(*observed.lock().unwrap(), [LockState::Unlocked]);
        }
    }
}

#[test]
fn failed_persistence_destroys_the_view_after_unlocking() {
    for write in [Write::Local, Write::Coordinated] {
        let point = match write {
            Write::Local => "atomic-write:claims/",
            Write::Coordinated => "atomic-write:pending/",
        };
        for view in [View::Projection, View::Replay] {
            let fixture = Fixture::new(&format!("{point}=errno(ENOSPC)"));
            let observed = Arc::new(Mutex::new(Vec::new()));
            let result = fixture.write(write, |tx, mode| {
                let issue = tx.state()?.resolve(&fixture.key).expect("the issue");
                let uid = issue.uid().to_string();
                let mut data = Object::new();
                data.insert("mode".into(), Value::from(mode.as_str()));
                data.insert("generation".into(), Value::Int(1.into()));
                tx.emit(OpName::Claim, Some(&uid), data, None)?;
                observe(tx, view, &observed);
                Ok(mode)
            });
            assert_eq!(result.expect_err("persistence failed").code(), Code::Io);
            assert_eq!(fixture.ws.settings.failpoints.hits(point), 1);
            assert_eq!(*observed.lock().unwrap(), [LockState::Unlocked]);
        }
    }
}
