//! How an effect waits for its turn, and how it can fail.

use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use beadroll_store::UncertainPush;

use super::super::super::protocol::LockBudget;
use super::super::world::{Flying, Lock, Property, STORES, Store, Undone, number_of, take};
use super::Simulated;
use super::checks::Due;
use crate::error::Error;
use crate::link::BoardPushResult;

fn failed(effect: &str) -> Error {
    Error::Store(beadroll_store::Error::io_message(format!(
        "failed to {effect}"
    )))
}

impl Simulated {
    pub(in super::super) async fn turn(&self, effect: &str) {
        let mut waited = false;
        poll_fn(|_| match std::mem::replace(&mut waited, true) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
        let line = format!("#{} on store {}: {effect}", self.id, self.store);
        self.shared.borrow_mut().say(line);
    }

    /// Fails before it takes effect, or after, when a rename or a removal cannot be flushed.
    pub(super) async fn write(
        &self,
        effect: &str,
        apply: impl FnOnce(&mut Store),
    ) -> Result<(), Error> {
        self.turn(effect).await;
        let mut world = self.shared.borrow_mut();
        if world.fault("failed-write", 80) {
            return Err(failed(effect));
        }
        apply(&mut world.stores[self.store]);
        match world.fault("failed-flush", 120) {
            true => Err(failed(effect)),
            false => Ok(()),
        }
    }

    pub(super) async fn write_under(
        &mut self,
        lock: &Lock,
        effect: &str,
        apply: impl FnOnce(&mut Store),
    ) -> Result<(), Error> {
        let written = self.write(effect, apply).await;
        written.map_err(|error| self.failed_under(lock.budget, error))
    }

    pub(super) async fn read(&self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        match self.shared.borrow_mut().fault("failed-read", 200) {
            true => Err(failed(effect)),
            false => Ok(()),
        }
    }

    pub(super) async fn try_lock(&mut self, budget: LockBudget) -> Result<Lock, Error> {
        self.turn("take ws.lock").await;
        self.recorded = false;
        self.budget = budget;
        if self.shared.borrow_mut().fault("busy-lock", 40) {
            return Err(Error::Store(beadroll_store::Error::Timeout));
        }
        let ws = Rc::clone(&self.shared.borrow().stores[self.store].ws);
        Ok(take(ws, self.id, budget).await)
    }

    /// Reads or writes `sync.git`, which may turn out to be damaged.
    pub(super) async fn git(&mut self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        let mut world = self.shared.borrow_mut();
        let error = if world.fault("damaged-in-place", 150) {
            world.damage(self.store)
        } else if world.fault("failed-git", 300) {
            failed(effect)
        } else {
            return Ok(());
        };
        drop(world);
        Err(self.ended_by(error))
    }

    /// Drops the digests of the last publication, as the store does within `fetch_failed`.
    pub(super) async fn invalidate(&mut self) -> Result<(), Error> {
        let _lock = self.try_lock(LockBudget::Cleanup).await?;
        let empty = self.shared.borrow().published(&[0; STORES]);
        self.write("record no publication", |store| {
            store.meta.published_state = Some(empty);
        })
        .await
    }

    /// The answer of a push, or none when the command is killed before it hears one.
    pub(super) fn pushed_now(&mut self, attempt: &UncertainPush) -> Option<BoardPushResult> {
        let commit = number_of(&attempt.commit_oid);
        let lease = number_of(attempt.fetched_tip.as_ref().expect("an exchange's lease"));
        self.check_lease(lease);
        self.check_handed_on("push");
        self.check_shown("push");
        self.check_due(&Due::Push);
        let mut world = self.shared.borrow_mut();
        if self.fetched == Some(lease) {
            self.check_recorded(&mut world, lease, "push");
        }
        let recorded = &world.stores[self.store].marker;
        if recorded.as_ref() != Some(attempt) {
            let why = format!("#{} pushes {commit} with {recorded:?} on record", self.id);
            world.breaks(Property::PushIsOnRecord, why);
        }
        let uncertain = |undone: Option<Undone>, error: Option<Error>| match undone {
            Some(Undone::UncertainAnswer) => BoardPushResult::Refused {
                message: "simulated".to_owned(),
            },
            _ => BoardPushResult::Uncertain {
                message: "simulated".to_owned(),
                error,
            },
        };
        let undone = world.undone;
        let fault = match world.faults && world.tape.once_in(3) {
            true => world.tape.below(8),
            false if world.rejects_all => 7,
            false => 0,
        };
        if !matches!(fault, 5..=6) {
            self.pushed.push(commit);
        }
        let flying = Flying {
            lease,
            commit,
            store: self.store,
            displaced: false,
        };
        Some(match fault {
            1 => {
                world.note("lost-reply");
                world.land(lease, commit);
                uncertain(undone, None)
            }
            2 => {
                world.note("held-push");
                world.flying.push(flying);
                let timeout = Error::RemoteUnreachable("simulated".to_owned());
                uncertain(undone, Some(timeout))
            }
            3 => {
                world.note("lost-push");
                uncertain(undone, None)
            }
            4 => {
                world.note("killed-in-push");
                world.flying.push(flying);
                world.killed = true;
                return None;
            }
            5 if world.tape.below(2) == 0 => {
                world.note("damaged-before-push");
                BoardPushResult::FailedBeforeStart(world.damage(self.store))
            }
            5 => {
                world.note("never-started");
                BoardPushResult::FailedBeforeStart(failed("start the push"))
            }
            6 => {
                world.note("refused");
                BoardPushResult::Refused {
                    message: "simulated".to_owned(),
                }
            }
            7 => {
                world.note("rejected-in-place");
                BoardPushResult::Rejected
            }
            _ if world.land(lease, commit) => {
                world.show(self.store, Some(commit));
                self.asked = true;
                BoardPushResult::Ok
            }
            _ => BoardPushResult::Rejected,
        })
    }
}
