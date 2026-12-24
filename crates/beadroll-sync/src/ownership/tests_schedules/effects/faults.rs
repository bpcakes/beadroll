//! How an effect waits for its turn, and how it can fail.

use std::future::poll_fn;
use std::task::Poll;

use beadroll_core::id::EventId;
use beadroll_git::{Oid, PushOutcome};

use super::super::world::{Commit, Flying, MACHINES, Property, Pushes, Store, Tree, Undone};
use super::Simulated;
use crate::error::Error;
use crate::link::{PublishFailure, PublishMode};

pub(super) fn commit_oid(commit: usize) -> Oid {
    Oid::parse(&format!("{commit:040x}")).expect("forty hexadecimal digits")
}

pub(super) fn number_of(oid: &Oid) -> usize {
    usize::from_str_radix(oid.as_str(), 16).expect("the number of a commit")
}

pub(super) fn cancelled() -> Error {
    Error::Store(beadroll_store::Error::Cancelled)
}

impl Simulated {
    pub(in super::super) async fn turn(&self, effect: &str) {
        let mut waited = false;
        poll_fn(|_| match std::mem::replace(&mut waited, true) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
        let line = format!("#{} by t{}: {effect}", self.id, self.actor);
        self.shared.borrow_mut().say(line);
    }

    pub(super) fn gives(&mut self, error: Error) -> Error {
        self.failed = Some(error.clone());
        error
    }

    pub(super) fn fails(&mut self, effect: &str) -> Error {
        self.gives(Error::Store(beadroll_store::Error::io_message(format!(
            "failed to {effect}"
        ))))
    }

    /// Fails before it takes effect, or after, when a rename cannot be flushed.
    pub(super) async fn write(
        &mut self,
        effect: &str,
        apply: impl FnOnce(&mut Store),
    ) -> Result<(), Error> {
        self.turn(effect).await;
        if self.shared.borrow_mut().fault("failed-write", 100) {
            return Err(self.fails(effect));
        }
        apply(&mut self.shared.borrow_mut().stores[self.store]);
        if self.shared.borrow_mut().fault("failed-flush", 150) {
            return Err(self.fails(effect));
        }
        Ok(())
    }

    /// Fails only before it takes effect, since a removal is never flushed.
    pub(super) async fn remove(
        &mut self,
        effect: &str,
        apply: impl FnOnce(&mut Store),
    ) -> Result<(), Error> {
        self.turn(effect).await;
        // Failures often come together, and then one of them has to be answered with.
        let once_in = if self.failed.is_some() { 2 } else { 100 };
        if self.shared.borrow_mut().fault("failed-removal", once_in) {
            self.stuck = true;
            return Err(self.fails(effect));
        }
        apply(&mut self.shared.borrow_mut().stores[self.store]);
        Ok(())
    }

    pub(super) async fn read(&mut self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        if self.shared.borrow_mut().fault("failed-read", 200) {
            return Err(self.fails(effect));
        }
        Ok(())
    }

    /// Uses `sync.git`, which may be or turn out to be damaged.
    pub(super) async fn git(&mut self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        let mut world = self.shared.borrow_mut();
        if world.stores[self.store].damaged || world.fault("damaged-in-place", 150) {
            let error = world.damage(self.store);
            drop(world);
            return Err(self.gives(error));
        }
        let fails = world.fault("failed-git", 300);
        drop(world);
        match fails {
            true => Err(self.fails(effect)),
            false => Ok(()),
        }
    }

    /// The answer of a push, or none when the command is killed before it hears one.
    pub(super) fn pushed_now(
        &mut self,
        tree: Tree,
        attempt: Option<EventId>,
        mode: PublishMode,
    ) -> Option<Result<PushOutcome, PublishFailure>> {
        let mut world = self.shared.borrow_mut();
        let parent = self.fetched.flatten();
        let unchanged = parent.is_some_and(|parent| world.commits[parent].tree == tree);
        if mode == PublishMode::IfChanged && unchanged {
            return Some(Ok(PushOutcome::Ok));
        }
        let owed = self.owed(&world, &world.stores[self.store].tree.attempts);
        if let Some(owed) = owed.filter(|_| !unchanged) {
            let why = format!("#{} is owed {owed}, but adds to what is published", self.id);
            world.breaks(Property::RepeatPublishesNothing, why);
        }
        if tree.journals == [0; MACHINES] {
            let why = format!("#{} publishes a version without a tracker", self.id);
            world.breaks(Property::PublishesATracker, why);
        }
        let commit = world.commits.len();
        world.commits.push(Commit { parent, tree });
        let uncertain = match world.undone {
            Some(Undone::UncertainAnswer) => PushOutcome::Rejected,
            _ => PushOutcome::Uncertain,
        };
        let flying = Flying {
            commit,
            store: self.store,
            attempt,
        };
        let fault = match world.faults && world.tape.once_in(3) {
            true => world.tape.below(9),
            false => match world.pushes {
                Pushes::Judged => 0,
                Pushes::Unheard => 1,
                Pushes::Held => 2,
                Pushes::Rejected => 8,
            },
        };
        let outcome = match fault {
            1 => {
                world.note("lost-reply");
                world.exposed[self.actor] = attempt.is_some();
                world.land(commit);
                uncertain
            }
            2 => {
                world.note("held-push");
                world.exposed[self.actor] = attempt.is_some();
                world.flying.push(flying);
                uncertain
            }
            3 => {
                world.note("lost-push");
                uncertain
            }
            4 => {
                world.note("killed-in-push");
                world.flying.push(flying);
                world.killed = true;
                return None;
            }
            5 => {
                world.note("cancelled-in-push");
                world.flying.push(flying);
                drop(world);
                let error = self.gives(cancelled());
                return Some(Err(PublishFailure::AfterPushStarted(error)));
            }
            6 => {
                world.note("never-started");
                let damaged = (world.tape.below(2) == 1).then(|| world.damage(self.store));
                drop(world);
                let error = match damaged {
                    Some(error) => self.gives(error),
                    None => self.fails("start the push"),
                };
                return Some(Err(PublishFailure::BeforePush(error)));
            }
            7 => {
                world.note("refused");
                PushOutcome::Refused
            }
            8 => {
                world.note("rejected-in-place");
                PushOutcome::Rejected
            }
            _ if world.land(commit) => {
                self.learned = Some(commit);
                world.exposed[self.actor] = attempt.is_some();
                PushOutcome::Ok
            }
            _ => PushOutcome::Rejected,
        };
        Some(Ok(outcome))
    }
}
