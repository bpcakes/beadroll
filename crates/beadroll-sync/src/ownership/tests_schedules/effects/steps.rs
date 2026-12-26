//! The steps that a command's effects are made of. The stand-in for `bead sync` takes them too.

use std::future::pending;
use std::rc::Rc;

use beadroll_core::id::EventId;
use beadroll_git::PushOutcome;

use super::super::world::{Lock, MACHINES, Tree, Undone, take};
use super::{Merged, Push, Simulated};
use crate::error::Error;
use crate::link::{PublishFailure, PublishMode};

impl Simulated {
    pub(in super::super) async fn locked(&mut self) -> Result<Lock, Error> {
        self.turn("take the lock").await;
        if self.shared.borrow_mut().fault("failed-lock", 150) {
            return Err(self.fails("take the lock"));
        }
        let held = Rc::clone(&self.shared.borrow().stores[self.store].lock);
        Ok(take(held, self.id).await)
    }

    pub(in super::super) async fn fetch_tip(&mut self) -> Result<Option<usize>, Error> {
        self.git("fetch").await?;
        if self.shared.borrow_mut().fault("unreachable", 20) {
            let error = Error::RemoteUnreachable("simulated".to_owned());
            return Err(self.gives(error));
        }
        let tip = self.shared.borrow().tip;
        self.fetched = Some(tip);
        self.sent_before = self.shared.borrow().commits.len();
        self.learned = tip;
        Ok(tip)
    }

    pub(in super::super) async fn merge_tip(
        &mut self,
        tip: Option<usize>,
    ) -> Result<Merged, Error> {
        self.git("read the version fetched").await?;
        let theirs = self.shared.borrow().tree_at(tip);
        let mut accepted = Vec::new();
        let written = self.merge_files(&theirs, &mut accepted).await;
        self.settled.extend(&accepted);
        if let Err(error) = written {
            for attempt in accepted {
                self.turn("drop accepted pending").await;
                let mut world = self.shared.borrow_mut();
                world.stores[self.store].pending.remove(&attempt);
            }
            return Err(error);
        }
        Ok(Merged { theirs, accepted })
    }

    async fn merge_files(
        &mut self,
        theirs: &Tree,
        accepted: &mut Vec<EventId>,
    ) -> Result<(), Error> {
        if self.undone(Undone::Merge) {
            return Ok(());
        }
        for (machine, held) in theirs.journals.into_iter().enumerate() {
            if self.shared.borrow().stores[self.store].tree.journals[machine] < held {
                self.write("merge a journal", |store| {
                    store.tree.journals[machine] = held
                })
                .await?;
            }
        }
        for attempt in &theirs.attempts {
            let known = {
                let world = self.shared.borrow();
                world.stores[self.store].tree.attempts.contains(attempt)
            };
            if !known {
                self.write("merge an attempt", |store| {
                    store.tree.attempts.insert(*attempt);
                })
                .await?;
            }
            let world = self.shared.borrow();
            if world.stores[self.store].pending.contains(attempt) {
                accepted.push(*attempt);
            }
        }
        Ok(())
    }

    pub(in super::super) async fn drop_accepted(&mut self, merged: &Merged) -> Result<(), Error> {
        // An error that it follows is the one to answer with.
        let earlier = self.failed.clone();
        let mut first = Ok(());
        for attempt in &merged.accepted {
            let dropped = self
                .remove("drop accepted pending", |store| {
                    store.pending.remove(attempt);
                })
                .await;
            first = first.and(dropped);
        }
        self.failed = earlier.or(first.clone().err());
        first
    }

    pub(in super::super) async fn pending_attempts(&mut self) -> Result<Vec<EventId>, Error> {
        self.read("list pending attempts").await?;
        let world = self.shared.borrow();
        Ok(world.stores[self.store].pending.iter().copied().collect())
    }

    pub(in super::super) fn has_journals(&self) -> bool {
        let world = self.shared.borrow();
        world.stores[self.store].tree.journals != [0; MACHINES]
    }

    pub(in super::super) fn receipts(&self) -> Vec<EventId> {
        let world = self.shared.borrow();
        let receipts = world.stores[self.store].receipts.iter();
        let own = receipts.filter(|receipt| world.attempts[receipt].actor == self.actor);
        own.copied().collect()
    }

    pub(in super::super) fn nothing_published(&mut self) -> Error {
        self.gives(Error::NotInitialized("simulated".to_owned()))
    }

    pub(in super::super) async fn give_up(&mut self, attempt: EventId) -> Result<(), Error> {
        self.remove("drop a receipt", |store| {
            store.receipts.remove(&attempt);
        })
        .await?;
        self.remove("drop a pending attempt", |store| {
            store.pending.remove(&attempt);
        })
        .await?;
        self.shared.borrow_mut().give_up(attempt);
        Ok(())
    }

    pub(super) async fn fence_with(&mut self, tree: Tree) -> Result<PushOutcome, PublishFailure> {
        if self.undone(Undone::Fence) {
            return Ok(PushOutcome::Ok);
        }
        let mode = match self.undone(Undone::FenceWithoutChange) {
            true => PublishMode::IfChanged,
            false => PublishMode::Fence,
        };
        self.push_tree(tree, None, mode).await
    }

    /// Publishes what the store holds, and the attempt.
    pub(in super::super) async fn push(
        &mut self,
        attempt: Option<EventId>,
        mode: PublishMode,
    ) -> Result<PushOutcome, PublishFailure> {
        let mut tree = self.shared.borrow().stores[self.store].tree.clone();
        tree.attempts.extend(attempt);
        self.push_tree(tree, attempt, mode).await
    }

    async fn push_tree(
        &mut self,
        tree: Tree,
        attempt: Option<EventId>,
        mode: PublishMode,
    ) -> Result<PushOutcome, PublishFailure> {
        let pushed = match self.git("build a version").await {
            Ok(()) => {
                self.turn("push").await;
                let Some(pushed) = self.pushed_now(tree, attempt, mode) else {
                    return pending().await;
                };
                pushed
            }
            Err(error) => Err(PublishFailure::BeforePush(error)),
        };
        let line = format!("    pushed: {pushed:?}");
        self.shared.borrow_mut().say(line);
        self.pushed = pushed.as_ref().ok().map(|&outcome| Push { mode, outcome });
        let dead = matches!(
            pushed,
            Ok(PushOutcome::Rejected | PushOutcome::Refused) | Err(PublishFailure::BeforePush(_))
        );
        self.settled.extend(attempt.filter(|_| dead));
        pushed
    }

    pub(super) fn notes(&self, tree: &Tree) {
        self.shared.borrow_mut().stores[self.store].noted.add(tree);
    }
}
