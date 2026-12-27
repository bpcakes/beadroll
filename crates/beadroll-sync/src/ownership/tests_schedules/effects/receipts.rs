//! What the receipts in a store say to a command, and how they are taken away.

use std::collections::BTreeSet;

use beadroll_core::id::EventId;

use super::super::super::protocol::Settlement;
use super::super::world::{ACTORS, Undone, World, replica};
use super::{Merged, Retry, Simulated};
use crate::error::Error;
use crate::receipts::{Judged, Order, judge};

impl Simulated {
    /// The receipts of this very command that was accepted before, and the others of its actor.
    fn receipts_found(&self, world: &mut World, merged: &Merged) -> (Vec<EventId>, Vec<EventId>) {
        let store = &world.stores[self.store];
        let settled = store.receipts.iter().filter(|receipt| {
            let unsettled = store.pending.contains(receipt) && !merged.accepted.contains(receipt);
            world.attempts[receipt].actor == self.actor && !unsettled
        });
        let settled: Vec<EventId> = settled.copied().collect();
        if !settled.is_empty() && world.fault("damaged-receipt", 40) {
            let which = settled[world.tape.below(settled.len())];
            world.lose_receipt(self.store, which);
        }
        let store = &world.stores[self.store];
        settled.into_iter().partition(|receipt| {
            world.attempts[receipt].request == self.request
                && store.tree.attempts.contains(receipt)
                && (!store.damaged_receipts.contains(receipt)
                    || world.undone == Some(Undone::DamagedReceipt))
        })
    }

    /// Where each stands among all that the actor wrote, and whether anything happened that may
    /// leave that unknown.
    fn order(&self, world: &mut World, merged: &Merged) -> (Order, bool) {
        let pending = &world.stores[self.store].pending;
        let elsewhere = pending.iter().filter(|id| !merged.accepted.contains(id));
        let elsewhere: BTreeSet<EventId> = elsewhere.copied().collect();
        let mut readable = world.stores[self.store].tree.clone();
        let own = |id: &&EventId| ACTORS[world.attempts[*id].actor] == self.store;
        let accepted: BTreeSet<EventId> = readable.attempts.iter().filter(own).copied().collect();
        let garbled = world.fault("garbled-attempt", 4);
        if garbled {
            let which = world.tape.below(readable.attempts.len());
            let which = readable.attempts.iter().nth(which).copied();
            readable.attempts.retain(|attempt| Some(*attempt) != which);
        }
        let disputed = !garbled && world.fault("conflicting-record", 4);
        let mut journal = match disputed {
            true => world.journal_in_conflict(&readable, &accepted),
            false => world.journal(&readable),
        };
        let actor = World::actor(self.actor);
        let order = Order::of(
            journal.settled_view(),
            replica(self.store),
            &actor,
            &accepted,
            &elsewhere,
        );
        let excused = garbled || disputed || world.unordered[self.actor];
        (order, excused)
    }

    pub(super) async fn judge_receipts(
        &mut self,
        merged: &Merged,
        recognized: Option<EventId>,
    ) -> Result<Settlement<Self>, Error> {
        self.read("read receipts").await?;
        let mut world = self.shared.borrow_mut();
        let (repeated, others) = self.receipts_found(&mut world, merged);
        let order =
            (!repeated.is_empty() || recognized.is_some()).then(|| self.order(&mut world, merged));
        drop(world);
        let (repeated, excused) = match order {
            None => (Vec::new(), false),
            Some((order, excused)) => {
                let placed = order
                    .repeated(repeated, recognized, |id| Some(*id))
                    .map_err(|error| self.gives(error))?;
                (placed, excused)
            }
        };
        let judged = match judge(repeated, others) {
            Judged::Recognized { accepted, .. } if self.undone(Undone::Recognize) => Judged::New {
                superseded: vec![accepted],
            },
            judged => judged,
        };
        self.known.set(match judged {
            Judged::Recognized { .. } => true,
            Judged::New { .. } => false,
            Judged::Unordered => self.known.get(),
        });
        match judged {
            Judged::Recognized { accepted, obsolete } => Ok(Settlement::Accepted {
                id: accepted,
                retry: Retry { accepted, obsolete },
            }),
            Judged::New { superseded } => Ok(Settlement::New { superseded }),
            Judged::Unordered => {
                let error = Error::InvalidAcceptedAttempt("simulated".to_owned());
                Err(match excused {
                    true => self.gives(error),
                    false => error,
                })
            }
        }
    }

    pub(super) async fn take_away(&mut self, receipts: Vec<EventId>) -> Result<(), Error> {
        let several = receipts.len() > 1;
        for receipt in receipts {
            if several && self.shared.borrow_mut().fault("failed-between-receipts", 4) {
                self.turn("remove a receipt").await;
                return Err(self.fails("remove a receipt"));
            }
            self.remove("remove a receipt", |store| {
                store.receipts.remove(&receipt);
                store.damaged_receipts.remove(&receipt);
            })
            .await?;
        }
        Ok(())
    }
}
