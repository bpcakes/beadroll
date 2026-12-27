//! What must hold as a command goes along, and of the answer it ends with.

use std::collections::BTreeSet;

use beadroll_core::id::EventId;
use beadroll_git::{Oid, PushOutcome};

use super::super::super::protocol::{Done, Stopped};
use super::super::world::{Flying, Property, Tree, World};
use super::{Answer, Beside, Push, Refusal, Simulated, faults};
use crate::error::Error;
use crate::link::PublishMode;
use crate::synchronise::ROUNDS;

type Ended = Result<Done<Simulated>, Stopped<Refusal>>;

impl Simulated {
    fn breaks(&self, property: Property, why: &str) {
        let why = format!("#{} {why}", self.id);
        self.shared.borrow_mut().breaks(property, why);
    }

    pub(in super::super) fn how(&self, ended: &Ended) -> &'static str {
        match (ended, self.beside) {
            (Ok(Done::Built(_)), _) => "built",
            (Ok(Done::Confirmed { .. }), Beside::Nothing) => "confirmed",
            (Ok(Done::Confirmed { .. }), _) => "confirmed-beside-pending",
            (Ok(Done::Recognized(_)), Beside::Nothing) => "recognized",
            (Ok(Done::Recognized(_)), Beside::Pending) => "recognized-beside-pending",
            (Ok(Done::Recognized(_)), Beside::Unpublished) => "recognized-beside-unpublished",
            (Err(Stopped::Declined(_)), _) => "declined",
            (Err(Stopped::Failed(_)), _) => "failed",
        }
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
    pub(super) fn owed(&self, world: &World, accepted: &BTreeSet<EventId>) -> Option<EventId> {
        let latest = self.latest(world, accepted);
        latest.filter(|id| world.attempts[id].request == self.request)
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
        let owed = self.owed(&world, &published);
        let store = &world.stores[self.store];
        let noted = store.noted.holds(&world.tree_at(self.learned));
        let mine = store.receipts.iter().filter(|receipt| {
            world.attempts[receipt].actor == self.actor && !store.pending.contains(receipt)
        });
        let kept: Vec<EventId> = mine.copied().collect();
        let pending = named.is_some_and(|attempt| store.pending.contains(&attempt));
        let latest = world.latest_accepted(self.actor);
        let latest = latest.filter(|id| world.attempts[id].request == self.request);
        let still_known = named.is_some() && named == latest;
        let damaged =
            matches!(ended, Ok(Done::Recognized(id)) if store.damaged_receipts.contains(id));
        drop(world);
        if damaged {
            self.breaks(
                Property::AnswersWithWhatWasAccepted,
                "recognizes a damaged receipt",
            );
        }
        if named != owed && !(owed.is_none() && still_known) {
            let why = format!("answers with {named:?}, but {owed:?} was accepted");
            self.breaks(Property::AnswersWithWhatWasAccepted, &why);
        }
        match ended {
            Ok(Done::Recognized(attempt)) if self.made.contains(attempt) => {
                let why = "takes its own attempt for an earlier command's";
                self.breaks(Property::AnswersWithWhatWasAccepted, why);
            }
            _ => self.check_final(),
        }
        if !noted && !self.unnoted {
            self.breaks(Property::NotesWhatItLearned, "leaves out what is published");
        }
        let due = match ended {
            Ok(Done::Built(_)) => None,
            Ok(_) => named,
            Err(_) => return,
        };
        if pending || kept != Vec::from_iter(due) {
            let why = format!("keeps the receipts {kept:?}, not {due:?}, pending: {pending}");
            self.breaks(Property::AnsweredLeavesNoFiles, &why);
        }
        if let Ok(Done::Confirmed {
            answer,
            events,
            attempt,
        }) = ended
            && (events != attempt || *answer != Answer::Changed(*attempt))
        {
            self.breaks(
                Property::AnswersWithWhatWasAccepted,
                "mixes two attempts up",
            );
        }
    }

    /// An attempt that its store sent before could undo what the command answers.
    fn check_final(&self) {
        let world = self.shared.borrow();
        let before = |push: &&Flying| push.store == self.store && push.commit < self.sent_before;
        let landing = world.flying.iter().filter(before);
        let mut landing = landing.filter(|push| world.may_land(push.commit));
        let late = landing.find_map(|push| push.attempt);
        drop(world);
        if let Some(attempt) = late {
            let why = format!("answers while {attempt} may still land");
            self.breaks(Property::AnswersOnceNothingCanLand, &why);
        }
    }

    fn check_failure(&self, error: &Error) {
        let (told, error) = match error {
            Error::AfterAcceptance(error) => (true, &**error),
            error => (false, error),
        };
        if told != (self.known.get() && !error.interrupted()) {
            let why = format!("fails with {error}, told that it was accepted: {told}");
            self.breaks(Property::AnswersWithWhatFailed, &why);
        }
        let pushed = |mode, outcome| self.pushed == Some(Push { mode, outcome });
        let fence = match self.beside {
            Beside::Nothing => "the fence",
            Beside::Pending | Beside::Unpublished => "the standing fence",
        };
        let caused = match error {
            Error::SyncConflict(_) => self.rounds == ROUNDS,
            Error::RemoteRefused(what) if what == "the attempt" => {
                pushed(PublishMode::IfChanged, PushOutcome::Refused)
            }
            Error::RemoteRefused(what) => {
                what == fence && pushed(PublishMode::Fence, PushOutcome::Refused)
            }
            Error::Unresolved(what) => {
                what == fence && pushed(PublishMode::Fence, PushOutcome::Uncertain)
            }
            error => self.failed.as_ref() == Some(error),
        };
        let mended = !matches!(error, Error::SyncRepoDamaged(_)) || self.rebuilt;
        if !caused || !mended {
            let why = format!("fails with {error}, not {:?}", self.failed);
            self.breaks(Property::AnswersWithWhatFailed, &why);
        }
    }
}
