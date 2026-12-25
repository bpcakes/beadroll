//! What the receipts in a store say to a command, and how they are taken away.

use std::collections::BTreeSet;

use beadroll_core::id::EventId;

use super::super::super::protocol::Settlement;
use super::super::world::{Undone, World};
use super::{Merged, Retry, Simulated};
use crate::error::Error;
use crate::receipts::{
    Acceptance, Judged, Order, SignatureMatch, Step, depends_on_order, judge, remove_each,
    retire_together,
};

type Settled = Vec<(EventId, SignatureMatch, Acceptance)>;

impl Simulated {
    fn settled_receipts(&self, world: &World, merged: &Merged) -> Settled {
        let store = &world.stores[self.store];
        let settled = store.receipts.iter().filter(|receipt| {
            let unsettled = store.pending.contains(receipt) && !merged.accepted.contains(receipt);
            world.attempts[receipt].actor == self.actor && !unsettled
        });
        let settled = settled.map(|receipt| {
            let asked_the_same = world.attempts[receipt].request == self.request;
            let matched = match asked_the_same && !store.blank.contains(receipt) {
                true => SignatureMatch::Matches,
                false => SignatureMatch::Other,
            };
            let acceptance = match store.tree.attempts.contains(receipt) {
                true => Acceptance::Accepted,
                false => Acceptance::Unaccepted,
            };
            (*receipt, matched, acceptance)
        });
        settled.collect()
    }

    /// Returns whether anything happened that may leave their order unknown.
    fn put_in_order(&self, world: &mut World, settled: &mut Settled) -> bool {
        let on_record = settled
            .iter()
            .filter(|found| found.2 == Acceptance::Accepted);
        let accepted: BTreeSet<EventId> = on_record.map(|found| found.0).collect();
        let mut readable = world.stores[self.store].tree.clone();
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
        let order = Order::of(journal.settled_view(), &accepted);
        for (receipt, _, acceptance) in settled {
            if accepted.contains(receipt) {
                *acceptance = order.acceptance(*receipt);
            }
        }
        garbled || disputed || accepted.iter().any(|id| world.attempts[id].unread)
    }

    pub(super) async fn judge_receipts(
        &mut self,
        merged: &Merged,
    ) -> Result<Settlement<Self>, Error> {
        self.read("read receipts").await?;
        let mut world = self.shared.borrow_mut();
        let mut settled = self.settled_receipts(&world, merged);
        let excused = depends_on_order(&settled) && self.put_in_order(&mut world, &mut settled);
        drop(world);
        let judged = match judge(settled) {
            Judged::Recognized { accepted, obsolete } if self.undone(Undone::Recognize) => {
                Judged::New {
                    obsolete,
                    superseded: vec![accepted],
                }
            }
            judged => judged,
        };
        match judged {
            Judged::Recognized { accepted, obsolete } => Ok(Settlement::Accepted(Retry {
                accepted,
                obsolete: remove_each(obsolete),
            })),
            Judged::New {
                obsolete,
                superseded,
            } => Ok(Settlement::New {
                obsolete: remove_each(obsolete),
                superseded: self.together(superseded),
            }),
            Judged::Unordered => {
                let error = Error::InvalidAcceptedAttempt("simulated".to_owned());
                Err(match excused {
                    true => self.gives(error),
                    false => error,
                })
            }
        }
    }

    pub(in super::super) fn together(&self, receipts: Vec<EventId>) -> Vec<Step<EventId>> {
        match self.undone(Undone::Together) {
            true => remove_each(receipts),
            false => retire_together(receipts),
        }
    }

    pub(super) async fn take_away(&mut self, receipts: Vec<Step<EventId>>) -> Result<(), Error> {
        let several = receipts.len() > 1;
        for step in receipts {
            if several && self.shared.borrow_mut().fault("failed-between-receipts", 4) {
                self.turn("take a receipt away").await;
                return Err(self.fails("take a receipt away"));
            }
            match step {
                Step::Blank(receipt) => {
                    self.write("blank a receipt", |store| {
                        store.blank.insert(receipt);
                    })
                    .await?;
                }
                Step::Remove(receipt) => {
                    self.remove("remove a receipt", |store| {
                        store.receipts.remove(&receipt);
                        store.blank.remove(&receipt);
                    })
                    .await?;
                }
            }
        }
        Ok(())
    }
}
