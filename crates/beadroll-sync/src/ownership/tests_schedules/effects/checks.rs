//! What must hold as a command goes along, and of the answer it ends with.

use std::collections::BTreeSet;

use beadroll_core::id::EventId;
use beadroll_git::{Oid, PushOutcome};

use super::super::super::protocol::{Done, Stopped};
use super::super::world::{Property, Tree, World};
use super::{Answer, Push, Refusal, Simulated, faults};
use crate::error::Error;
use crate::link::PublishMode;
use crate::receipts::Receipts;
use crate::synchronise::ROUNDS;

type Ended = Result<Done<Simulated>, Stopped<Refusal>>;

impl Simulated {
    fn breaks(&self, property: Property, why: &str) {
        let why = format!("#{} {why}", self.id);
        self.shared.borrow_mut().breaks(property, why);
    }

    /// Only damage, a rejection and an uncertain claim leave a command something to do.
    pub(super) fn check_rounds(&self) {
        let mended = |error: &Error| matches!(error, Error::SyncRepoDamaged(_));
        let failed = self.failed.as_ref().is_some_and(|error| !mended(error));
        let stopped = self.pushed.is_some_and(|push| match push.outcome {
            PushOutcome::Ok | PushOutcome::Rejected => false,
            PushOutcome::Refused => true,
            PushOutcome::Uncertain => push.mode == PublishMode::Fence,
        });
        if failed || stopped {
            let why = format!("goes on after {:?} and {:?}", self.failed, self.pushed);
            self.breaks(Property::StopsWhenItFails, &why);
        }
        if self.rounds > ROUNDS {
            self.breaks(Property::RoundsAreCounted, "goes on after its last round");
        }
    }

    pub(super) fn check_pause(&self, round: u32) {
        if round != self.rounds {
            let why = format!("pauses for round {round} in round {}", self.rounds);
            self.breaks(Property::RoundsAreCounted, &why);
        }
    }

    pub(super) fn check_unlocked(&self, effect: &str) {
        let holder = self.shared.borrow().stores[self.store].lock.get();
        if holder == Some(self.id) {
            let why = format!("holds the lock to {effect}");
            self.breaks(Property::WaitsWithoutTheLock, &why);
        }
    }

    pub(super) fn check_lease(&self, tip: Option<&Oid>) {
        let tip = tip.map(faults::number_of);
        if self.fetched != Some(tip) {
            let why = format!("publishes on {tip:?}, having fetched {:?}", self.fetched);
            self.breaks(Property::PublishesOnWhatItFetched, &why);
        }
    }

    pub(super) fn check_settled(&self, theirs: &Tree) {
        let world = self.shared.borrow();
        let store = &world.stores[self.store];
        let (merged, pending) = (store.tree.holds(theirs), store.pending.len());
        drop(world);
        if !merged || pending > 0 {
            let why = format!("decides with {pending} attempts pending, merged: {merged}");
            self.breaks(Property::DecidesOnceSettled, &why);
        }
    }

    /// The latest of the actor's attempts that was accepted, unless it has been told so.
    fn latest(&self, world: &World, accepted: &BTreeSet<EventId>) -> Option<EventId> {
        let mut unanswered = world.unanswered[self.actor].iter().rev();
        unanswered.find(|id| accepted.contains(id)).copied()
    }

    /// The accepted attempt that this command, asked again, has to answer with.
    fn owed(&self, world: &World, accepted: &BTreeSet<EventId>) -> Option<EventId> {
        let latest = self.latest(world, accepted);
        latest.filter(|id| world.attempts[id].request == self.request)
    }

    pub(super) fn check_retired(&mut self, receipt: EventId) {
        let world = self.shared.borrow();
        let accepted = &world.stores[self.store].tree.attempts;
        let (owed, latest) = (self.owed(&world, accepted), self.latest(&world, accepted));
        drop(world);
        if owed == Some(receipt) {
            let why = format!("forgets {receipt} before it has answered with it");
            self.breaks(Property::KeepsReceiptsUntilAnswered, &why);
        }
        self.let_go = self.let_go.or(latest.filter(|latest| *latest == receipt));
    }

    /// Files that nobody needs any more would make the next command push a fence for nothing.
    fn check_left(&self) {
        let world = self.shared.borrow();
        let pending = &world.stores[self.store].pending;
        let left = self
            .settled
            .iter()
            .find(|attempt| pending.contains(attempt))
            .copied();
        drop(world);
        if let Some(attempt) = left.filter(|_| !self.stuck) {
            let why = format!("leaves {attempt}, whose fate it knows");
            self.breaks(Property::LeavesOnlyWhatMayLand, &why);
        }
    }

    pub(in super::super) fn check_ended(&self, ended: &Ended) {
        self.check_left();
        if matches!(ended, Ok(Done::Built(Answer::Commented))) && !self.commented {
            self.breaks(Property::CommentIsWritten, "has not written its comment");
        }
        let named = match ended {
            Ok(Done::Built(Answer::Changed(attempt)))
            | Ok(Done::Recognized(attempt))
            | Ok(Done::Confirmed { attempt, .. }) => Some(*attempt),
            Ok(Done::Built(_)) | Err(Stopped::Declined(_)) => None,
            Err(Stopped::Failed(error)) => return self.check_failure(error),
        };
        let world = self.shared.borrow();
        let published = world.tree_at(world.tip).attempts;
        let owed = self.untold.or_else(|| self.owed(&world, &published));
        let store = &world.stores[self.store];
        let noted = store.noted.holds(&world.tree_at(self.learned));
        let mine = store.receipts.iter().filter(|receipt| {
            world.attempts[receipt].actor == self.actor && !store.pending.contains(receipt)
        });
        let kept: Vec<EventId> = mine.copied().collect();
        let pending = named.is_some_and(|attempt| store.pending.contains(&attempt));
        drop(world);
        if named != owed {
            let why = format!("answers with {named:?}, but {owed:?} was accepted");
            self.breaks(Property::AnswersWithWhatWasAccepted, &why);
        }
        match ended {
            Ok(Done::Recognized(attempt)) if self.made.contains(attempt) => {
                let why = "takes its own attempt for an earlier command's";
                self.breaks(Property::AnswersWithWhatWasAccepted, why);
            }
            _ => self.check_final(named),
        }
        if !noted && !self.unnoted {
            self.breaks(Property::NotesWhatItLearned, "leaves out what is published");
        }
        let due = match ended {
            Ok(Done::Built(_)) => None,
            Ok(_) => named,
            Err(_) => return self.check_declined(),
        };
        if pending || kept != Vec::from_iter(due) {
            let why = format!("keeps the receipts {kept:?}, not {due:?}, pending: {pending}");
            self.breaks(Property::AnsweredLeavesNoFiles, &why);
        }
        let until_answered = self.request.receipts == Receipts::UntilAnswered;
        if let Ok(Done::Built(Answer::Changed(_))) = ended
            && until_answered
        {
            self.breaks(Property::KeepsReceiptsUntilAnswered, "has no receipt left");
        }
        if let Ok(Done::Confirmed {
            events, attempt, ..
        }) = ended
            && events != attempt
        {
            self.breaks(
                Property::AnswersWithWhatWasAccepted,
                "mixes two attempts up",
            );
        }
    }

    /// An attempt that landed later would change what this command has just found, or undo what
    /// its actor was granted.
    fn check_final(&self, named: Option<EventId>) {
        let world = self.shared.borrow();
        let landing = world
            .flying
            .iter()
            .filter(|push| world.may_land(push.commit));
        let late = (landing.filter(|push| push.store == self.store))
            .filter_map(|push| push.attempt)
            .find(|attempt| named.is_none() || world.attempts[attempt].actor == self.actor);
        drop(world);
        if let Some(attempt) = late {
            let why = format!("answers while {attempt} may still land");
            self.breaks(Property::AnswersOnceNothingCanLand, &why);
        }
    }

    fn check_declined(&self) {
        if let Some(receipt) = self.let_go {
            let why = format!("declines, having forgotten {receipt}");
            self.breaks(Property::KeepsReceiptsUntilAnswered, &why);
        }
    }

    fn check_failure(&self, error: &Error) {
        if let Some(attempt) = self.untold {
            let why = format!("fails with {error}, though {attempt} was accepted");
            self.breaks(Property::AcceptedIsAnswered, &why);
        }
        let pushed = |mode, outcome| self.pushed == Some(Push { mode, outcome });
        let caused = match error {
            Error::SyncConflict(_) => self.rounds == ROUNDS,
            Error::RemoteRefused(what) if what == "the fence" => {
                pushed(PublishMode::Fence, PushOutcome::Refused)
            }
            Error::RemoteRefused(_) => pushed(PublishMode::IfChanged, PushOutcome::Refused),
            Error::Unresolved(_) => pushed(PublishMode::Fence, PushOutcome::Uncertain),
            error => self.failed.as_ref() == Some(error),
        };
        let mended = !matches!(error, Error::SyncRepoDamaged(_)) || self.rebuilt;
        if !caused || !mended {
            let why = format!("fails with {error}, not {:?}", self.failed);
            self.breaks(Property::AnswersWithWhatFailed, &why);
        }
    }
}
