use beadroll_store::UncertainPush;

use super::super::super::protocol::{Effects, Ended, LockBudget, Pulled};
use super::super::super::pull::{BoardPublication, ReconciledUncertain};
use super::super::world::{Flying, Log, Property, Undone, World, commit_oid, holds, number_of};
use super::Simulated;
use crate::board_sync::remote::BoardPushResult;
use crate::error::Error;
use crate::synchronise::ROUNDS;

/// What an exchange has to do next, by what its effects have shown it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Due {
    Round,
    /// Until the round shows that there is nothing to push, or fails.
    Push,
    Pause,
    Rebuild,
    /// To take the last publication off the record, after a fetch failed with this error.
    Invalidation(Error),
    /// To clear the dirty mark after that.
    Unmark(Error),
    /// The local ref of an accepted push, which added so many events.
    Keep(i64),
    Answer(End),
}

/// What a command answers. A pull is as good as an exchange that had nothing to push.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum End {
    Unchanged,
    /// How many events the push added.
    Pushed(i64),
    Failed(Error, BoardPublication),
    Refused(String),
    Uncertain(String),
    Contended,
}

impl Due {
    pub(super) fn fails(error: Error) -> Self {
        Self::Answer(End::Failed(error, BoardPublication::Unconfirmed))
    }
}

impl End {
    fn of(ended: &Ended<Log>) -> Self {
        match ended {
            Ended::Unchanged { .. } => Self::Unchanged,
            Ended::Pushed { pushed, .. } => Self::Pushed(*pushed),
            Ended::Failed { error, publication } => Self::Failed(error.clone(), *publication),
            Ended::Refused(message) => Self::Refused(message.clone()),
            Ended::Uncertain(message) => Self::Uncertain(message.clone()),
            Ended::Contended => Self::Contended,
        }
    }

    fn publication(&self) -> BoardPublication {
        match self {
            Self::Unchanged | Self::Pushed(_) => BoardPublication::Confirmed,
            Self::Failed(_, publication) => *publication,
            Self::Refused(_) | Self::Contended => BoardPublication::Unconfirmed,
            Self::Uncertain(_) => BoardPublication::Unknown,
        }
    }
}

impl Simulated {
    /// Damage to `sync.git` ends the exchange only after a rebuild, any other error at once. One
    /// that has nothing to push, or no round left, may still fail on its way out.
    pub(super) fn ended_by(&mut self, error: Error) -> Error {
        let damaged = matches!(error, Error::SyncRepoDamaged(_));
        self.due = match &self.due {
            Due::Answer(end) if !matches!(end, End::Unchanged | End::Contended) => return error,
            _ if damaged && !self.rebuilt => Due::Rebuild,
            _ => Due::fails(error.clone()),
        };
        error
    }

    pub(super) fn fetch_fails(&mut self, error: Error) -> Error {
        if !self.unmarked && !self.contradicts_record(&error) {
            return self.ended_by(error);
        }
        self.due = Due::Invalidation(error.clone());
        error
    }

    pub(super) fn check_invalidates(&self, budget: LockBudget) {
        let due = matches!(self.due, Due::Invalidation(_));
        if due != (budget == LockBudget::Invalidation) {
            let why = format!("#{} locks for {budget:?}, with {:?} due", self.id, self.due);
            (self.shared.borrow_mut()).breaks(Property::DoesWhatIsDue, why);
        }
    }

    /// The fetch still failed. Only a store without a dirty mark has to be told of its record.
    fn give_up_invalidation(&mut self) {
        if let Due::Invalidation(error) = self.due.clone() {
            self.due = Due::fails(match self.unmarked {
                true => self.still_on_record(error),
                false => error,
            });
        }
    }

    /// Ends the round, or leaves a clean-up undone, which is warned of. Either way the marker on
    /// disk may outlast the exchange.
    pub(super) fn failed_under(&mut self, budget: LockBudget, error: Error) -> Error {
        if budget == LockBudget::Invalidation {
            self.give_up_invalidation();
            return error;
        }
        let marker = self.shared.borrow().stores[self.store].marker.clone();
        self.stuck.extend(marker.map(|marker| marker.commit_oid));
        match budget {
            LockBudget::Round | LockBudget::Invalidation => self.ended_by(error),
            LockBudget::Cleanup => {
                self.unrecorded = true;
                self.owes_warning(error)
            }
        }
    }

    /// What the answer of a push leaves the exchange to do.
    pub(super) fn hear(&mut self, attempt: &UncertainPush, answer: &BoardPushResult) {
        let end = match answer {
            BoardPushResult::Ok => {
                let commit = number_of(&attempt.commit_oid);
                self.due = Due::Keep(self.shared.borrow().added(commit));
                return;
            }
            BoardPushResult::Refused { message } => End::Refused(message.clone()),
            BoardPushResult::Uncertain { message, error } => {
                self.uncertain = Some(attempt.commit_oid.clone());
                match error {
                    Some(error) => End::Failed(error.clone(), BoardPublication::Unknown),
                    None => End::Uncertain(message.clone()),
                }
            }
            BoardPushResult::Rejected => {
                self.lose_lease(attempt);
                self.rejections += 1;
                if self.rejections < ROUNDS {
                    self.due = Due::Pause;
                    return;
                }
                self.shared.borrow_mut().note("rejected-every-round");
                End::Contended
            }
            BoardPushResult::FailedBeforeStart(error) => {
                self.ended_by(error.clone());
                return;
            }
        };
        self.due = Due::Answer(end);
    }

    fn lose_lease(&mut self, attempt: &UncertainPush) {
        let lease = number_of(attempt.fetched_tip.as_ref().expect("an exchange's lease"));
        let world = self.shared.borrow();
        if world.tip() != Some(lease) {
            self.rejected = Some((lease, world.tips.len() - 1));
        }
    }

    pub(super) fn owes_warning(&mut self, error: Error) -> Error {
        if let Some(earlier) = self.unwarned.replace(error.clone()) {
            let why = format!("#{} never warns: {earlier}", self.id);
            (self.shared.borrow_mut()).breaks(Property::WarnsOfWhatFailed, why);
        }
        error
    }

    pub(super) fn check_warning(&mut self, message: &str) {
        let failed = self.unwarned.take();
        if !failed.is_some_and(|error| message.contains(&error.to_string())) {
            let why = format!("#{} warns of what did not fail: {message}", self.id);
            (self.shared.borrow_mut()).breaks(Property::WarnsOfWhatFailed, why);
        }
    }

    /// `began` is the remote's tip, by its place in `tips`, when the exchange began.
    pub(in super::super) fn answer(&self, ended: &Ended<Log>, answers_for: &Log, began: usize) {
        let publication = ended.publication();
        let mut world = self.shared.borrow_mut();
        let id = self.id;
        world.say(format!("#{id} answers {publication:?}"));
        let answer = End::of(ended);
        let due = matches!(&self.due, Due::Answer(end) if *end == answer);
        if !due || publication != answer.publication() {
            let why = format!(
                "#{id}: {answer:?}, {publication:?}, with {:?} due",
                self.due
            );
            world.breaks(Property::DoesWhatIsDue, why);
        }
        if let Some(error) = &self.unwarned {
            let why = format!("#{id} never warns: {error}");
            world.breaks(Property::WarnsOfWhatFailed, why);
        }
        let reached = world.reached(answers_for, began);
        if publication == BoardPublication::Confirmed && !(reached && self.asked) {
            let asked = self.asked;
            let why = format!("#{id} answers for {answers_for:?}: {reached}, asked: {asked}");
            world.breaks(Property::ConfirmedReachedTheRemote, why);
        }
        if publication == BoardPublication::Confirmed {
            self.check_settled(&mut world);
        }
        let marker = world.stores[self.store].marker.as_ref();
        let left = marker.map(|marker| marker.commit_oid.clone());
        let own = left
            .as_ref()
            .is_some_and(|left| self.attempts.contains(left) && !self.stuck.contains(left));
        if publication == BoardPublication::Unconfirmed && own {
            let why = format!("#{id} left its push on record, and says it cannot have landed");
            world.breaks(Property::UnconfirmedLeavesNoMarker, why);
        }
        let unsure = self.uncertain.is_some() && left == self.uncertain;
        if publication == BoardPublication::Unknown && !unsure {
            let why = format!("#{id} does not know, and has {left:?} on record");
            world.breaks(Property::PushIsOnRecord, why);
        }
        let landable = self.pushed.iter().find(|push| {
            let flies = |flying: &Flying| flying.commit == **push;
            world.tips.contains(&Some(**push)) || world.flying.iter().any(flies)
        });
        if publication == BoardPublication::Unconfirmed
            && let Some(push) = landable
        {
            let why = format!("#{id} pushed {push}, which landed or still can");
            world.breaks(Property::UnconfirmedCannotLand, why);
        }
        if world.settling && !matches!(answer, End::Unchanged | End::Pushed(_)) {
            let why = format!("#{id} had no fault to blame");
            world.breaks(Property::SettledSyncConfirms, why);
        }
    }

    /// A store with nothing to publish holds nothing that the remote has not shown it.
    pub(in super::super) fn check_up_to_date(&self, held: &Log, began: usize) {
        let mut world = self.shared.borrow_mut();
        if !world.reached(held, began) {
            let why = format!("#{} has nothing to publish of {held:?}", self.id);
            world.breaks(Property::ConfirmedReachedTheRemote, why);
        }
    }

    /// How long a pause may be depends on how many rounds were rejected.
    pub(super) fn check_rounds(&self, rejected: u32) {
        if rejected != self.rejections {
            let why = format!("#{}: {rejected}, not {}", self.id, self.rejections);
            (self.shared.borrow_mut()).breaks(Property::RoundsAreCounted, why);
        }
    }

    /// A pull has what the remote then had, and leaves what an exchange leaves.
    pub(in super::super) fn check_pulled(&self, pulled: &Result<Pulled<Log>, Error>) {
        let mut world = self.shared.borrow_mut();
        let answer = match pulled {
            Ok(_) => End::Unchanged,
            Err(error) => End::Failed(error.clone(), BoardPublication::Unconfirmed),
        };
        world.say(format!("#{} pulled: {answer:?}", self.id));
        if !matches!(&self.due, Due::Answer(end) if *end == answer) {
            let why = format!("#{} pulled {answer:?}, with {:?} due", self.id, self.due);
            world.breaks(Property::DoesWhatIsDue, why);
        }
        let Ok(pulled) = pulled else { return };
        let (tip, seen) = (number_of(&pulled.tip), world.stores[self.store].seen);
        let log = world.commits[tip].log;
        let state = Some(pulled.state);
        if seen != Some(tip) || !holds(&pulled.state, &log) || state != self.validated {
            let why = format!("#{}: {state:?}, {tip} of {seen:?} holds {log:?}", self.id);
            world.breaks(Property::AnswersWithWhatItPublished, why);
        }
        if pulled.settled != self.judged {
            let why = format!("#{}: {:?}, not {:?}", self.id, pulled.settled, self.judged);
            world.breaks(Property::ConfirmedLeavesNothingToSettle, why);
        }
        self.check_settled(&mut world);
    }

    /// Every round but the last was rejected, and the state and the tip of an answer are those of
    /// the board the remote then had.
    pub(in super::super) fn check_ended(&self, ended: &Ended<Log>) {
        let (rounds, answered) = match ended {
            Ended::Unchanged {
                tip,
                state,
                attempts,
            }
            | Ended::Pushed {
                tip,
                state,
                attempts,
                ..
            } => (*attempts, Some((tip, state))),
            Ended::Contended => (ROUNDS + 1, None),
            _ => return,
        };
        self.check_rounds(rounds - 1);
        let Some((tip, state)) = answered else { return };
        let mut world = self.shared.borrow_mut();
        let (tip, seen) = (number_of(tip), world.stores[self.store].seen);
        let log = world.commits[tip].log;
        if seen != Some(tip) || log != *state {
            let why = format!("#{}: {state:?}, {tip} of {seen:?} holds {log:?}", self.id);
            world.breaks(Property::AnswersWithWhatItPublished, why);
        }
    }

    /// A confirmed exchange has recorded what the remote now holds, and leaves a marker only for an
    /// earlier push that is still on its way. Each may only be left undone by its own failure, and
    /// not by what others have appended since.
    fn check_settled(&self, world: &mut World) {
        let store = &world.stores[self.store];
        let Some(seen) = store.seen else { return };
        let settled = store.marker.as_ref().is_none_or(|marker| {
            let judged = world.reconciled(marker, &commit_oid(seen));
            matches!(judged, ReconciledUncertain::StillInFlight(_))
                || self.stuck.contains(&marker.commit_oid)
        });
        if !settled {
            let why = format!("#{} leaves {:?} at {seen}", self.id, store.marker);
            world.breaks(Property::ConfirmedLeavesNothingToSettle, why);
        }
        self.check_recorded(world, seen, "answer");
    }

    /// The publication on record is the one that the remote has shown.
    pub(super) fn check_recorded(&self, world: &mut World, tip: usize, before: &str) {
        if world.undone == Some(Undone::DigestsBeforePush) {
            return;
        }
        let store = &world.stores[self.store];
        let shown = world.published(&world.commits[tip].log);
        let recorded = self.unrecorded || store.meta.published_state.as_ref() == Some(&shown);
        if !recorded || (store.dirty && !self.still_dirty) {
            let (dirty, meta) = (store.dirty, &store.meta.published_state);
            let why = format!("#{} at its {before}: dirty {dirty}, {meta:?}", self.id);
            world.breaks(Property::PublicationIsOnRecord, why);
        }
    }

    /// A lease that lost once is only worth another push if the remote came back to it.
    pub(super) fn check_lease(&self, lease: usize) {
        let mut world = self.shared.borrow_mut();
        if let Some((lost, at)) = self.rejected
            && lost == lease
            && !world.tips[at..].contains(&Some(lease))
        {
            let why = format!("#{} pushes again on {lease}, which had moved on", self.id);
            world.breaks(Property::RetrySeesTheRemoteMove, why);
        }
    }

    /// A push of unknown fate is judged against the remote as it is now, not against a seed.
    pub(super) fn check_judged_afresh(&self) {
        let mut world = self.shared.borrow_mut();
        if let Some(marker) = &world.stores[self.store].marker {
            let why = format!("#{} reuses its seed, with {marker:?} on record", self.id);
            world.breaks(Property::JudgesPushesAfresh, why);
        }
    }

    pub(super) fn holds_ws_lock(&self) -> bool {
        self.shared.borrow().stores[self.store].ws.get() == Some(self.id)
    }

    /// What has to be done before the remote is asked, or the command answered.
    pub(in super::super) fn check_handed_on(&self, before: &str) {
        let id = self.id;
        if self.holds_ws_lock() {
            let why = format!("#{id} holds ws.lock at its {before}");
            (self.shared.borrow_mut()).breaks(Property::NoNetworkUnderWsLock, why);
        }
        if self.deferred {
            let why = format!("#{id} still holds what it deferred at its {before}");
            (self.shared.borrow_mut()).breaks(Property::ValidatedStateIsHandedOn, why);
        }
    }

    /// The observer has the state of the round that ends, or knows that it has none.
    pub(in super::super) fn check_shown(&self, before: &str) {
        let (shown, validated) = (self.shown, self.validated);
        if shown != validated {
            let why = format!("#{} showed {shown:?} for {validated:?}: {before}", self.id);
            (self.shared.borrow_mut()).breaks(Property::ValidatedStateIsHandedOn, why);
        }
    }

    pub(super) fn begin_round(&mut self) {
        self.check_shown("round");
        self.check_due(&Due::Round);
        self.due = Due::Push;
        self.validated = None;
        self.unchanged = false;
        self.unrecorded = false;
    }

    pub(super) fn check_due(&self, begun: &Due) {
        if self.due != *begun {
            let why = format!("#{} begins a {begun:?}, with {:?} due", self.id, self.due);
            (self.shared.borrow_mut()).breaks(Property::DoesWhatIsDue, why);
        }
    }
}
