//! What the remote has accepted, and who is owed an answer about it.

use beadroll_core::id::EventId;

use super::{ACTORS, Attempt, Property, Tree, Undone, Verb, World};

impl World {
    /// A push that is not made on the tip is no fast-forward, and never becomes one.
    pub(in super::super) fn may_land(&self, commit: usize) -> bool {
        self.commits[commit].parent == self.tip
    }

    pub(in super::super) fn land(&mut self, commit: usize) -> bool {
        if !self.may_land(commit) && self.undone != Some(Undone::Lease) {
            return false;
        }
        let (before, after) = (self.tree_at(self.tip), self.tree_at(Some(commit)));
        self.tip = Some(commit);
        if !after.holds(&before) {
            let why = format!("version {commit} has {after:?} of {before:?}");
            self.breaks(Property::AcceptedStays, why);
        }
        let new: Vec<EventId> = after
            .attempts
            .difference(&before.attempts)
            .copied()
            .collect();
        for attempt in new {
            self.check_accepted(attempt, &before, &after);
        }
        true
    }

    fn check_accepted(&mut self, attempt: EventId, before: &Tree, after: &Tree) {
        let Attempt { actor, request, .. } = self.attempts[&attempt];
        if self.given_up.contains(&attempt) {
            let why = format!("{attempt} landed after its files were removed");
            self.breaks(Property::GivenUpNeverLands, why);
        }
        let known = (self.unanswered[actor].iter().rev()).find(|id| before.attempts.contains(*id));
        if let Some(known) = known.filter(|known| self.attempts[known].request == request) {
            let why = format!("{attempt} repeats {known}, which nobody was told of");
            self.breaks(Property::AcceptedOnce, why);
        }
        self.end_before(actor, attempt);
        // One made without knowing another may be at odds with it, and so may those after it.
        if after.attempts.iter().any(|id| self.attempts[id].unread) {
            return;
        }
        let standing = self.claim_in(after).map(|(claim, _)| claim);
        let expected = (request.verb != Verb::Release).then_some(attempt);
        let projection = self.replay(after);
        let doubts = projection.state().integrity().len();
        if standing != expected || doubts > 0 {
            let why = format!("{attempt} was accepted, but {standing:?} stands ({doubts} doubts)");
            self.breaks(Property::AcceptedTakesEffect, why);
        }
    }

    /// A command of the actor has succeeded that needed nothing accepted.
    pub(in super::super) fn goes_on(&mut self, actor: usize) {
        let outdated = std::mem::take(&mut self.unanswered[actor]);
        self.outdated[actor].extend(outdated);
    }

    /// The actor has written something else, which its store has on record.
    pub(in super::super) fn comments(&mut self, actor: usize) {
        self.goes_on(actor);
        self.commented[actor] = self.attempts.len();
        let store = &self.stores[ACTORS[actor]];
        let mut pending = store.pending.iter();
        self.unordered[actor] |= pending.any(|id| self.attempts[id].actor == actor);
    }

    /// The command of the attempt cannot be recognized any more, so nobody is owed an answer. That
    /// it was accepted still counts against older ones.
    pub(in super::super) fn lose_receipt(&mut self, store: usize, attempt: EventId) {
        self.stores[store].damaged_receipts.insert(attempt);
        let actor = self.attempts[&attempt].actor;
        self.unanswered[actor].retain(|other| *other != attempt);
        self.outdated[actor].insert(attempt);
    }

    pub(in super::super) fn latest_accepted(&self, actor: usize) -> Option<EventId> {
        let known = self.outdated[actor].iter().chain(&self.unanswered[actor]);
        let accepted = known.filter(|id| self.published(**id));
        let latest = accepted.max_by_key(|id| self.attempts[id].made).copied();
        latest.filter(|id| self.attempts[id].made >= self.commented[actor])
    }

    pub(in super::super) fn tell(&mut self, actor: usize, attempt: EventId) {
        self.end_before(actor, attempt);
        self.unanswered[actor].retain(|other| *other != attempt);
        self.outdated[actor].clear();
    }

    fn end_before(&mut self, actor: usize, attempt: EventId) {
        let made = |id: &EventId| self.attempts[id].made;
        let ended = self.unanswered[actor].partition_point(|other| made(other) < made(&attempt));
        self.unanswered[actor].drain(..ended);
    }

    pub(in super::super) fn give_up(&mut self, attempt: EventId) {
        if self.published(attempt) {
            let why = format!("the remote has {attempt}, whose files are removed");
            self.breaks(Property::AcceptedIsNotGivenUp, why);
        }
        self.given_up.insert(attempt);
        let actor = self.attempts[&attempt].actor;
        self.unanswered[actor].retain(|other| *other != attempt);
    }

    pub(in super::super) fn check(&mut self) {
        let unrecorded = self.flying.iter().find(|push| {
            let store = &self.stores[push.store];
            let recorded = push.attempt.is_none_or(|id| store.pending.contains(&id));
            self.may_land(push.commit) && store.lock.get().is_none() && !recorded
        });
        if let Some(push) = unrecorded {
            let why = format!("store {} forgot {:?}", push.store, push.attempt);
            self.breaks(Property::PushIsOnRecord, why);
        }
        let unknown = (0..ACTORS.len()).find_map(|actor| {
            let receipts = &self.stores[ACTORS[actor]].receipts;
            let mut owed = self.unanswered[actor].iter();
            owed.find(|id| {
                let store = &self.stores[ACTORS[actor]];
                let known = receipts.contains(id) && !store.damaged_receipts.contains(id);
                self.published(**id) && !known
            })
        });
        if let Some(attempt) = unknown {
            let why = format!("{attempt} was accepted, but only its command knows of it");
            self.breaks(Property::UnansweredIsOnRecord, why);
        }
        let remote = self.tree_at(self.tip);
        let ahead = self
            .stores
            .iter()
            .position(|store| !remote.holds(&store.noted));
        if let Some(at) = ahead {
            let why = format!("store {at} notes {:?} of {remote:?}", self.stores[at].noted);
            self.breaks(Property::NotesOnlyWhatIsPublished, why);
        }
    }
}
