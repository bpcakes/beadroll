use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::{Event, SettledJournal};
use beadroll_core::json::Value;
use beadroll_core::order::causal_order;

use crate::error::Error;

/// Where an accepted attempt stands among all that its actor wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// All the rest is known to have been written before it.
    Last,
    /// Something is known to have been written after it.
    Followed,
    Unknown,
}

/// In which order an actor wrote what the journal of one replica has of it. Names do not tell,
/// since a clock may go back, but the causes of an event hold all that its store could read then.
pub(crate) struct Order {
    followed: HashSet<EventId>,
    /// What is not known to have been followed by anything. In a sound journal, only the last.
    open: BTreeSet<EventId>,
    /// Attempts whose events, authorship or order cannot be established.
    unclear: BTreeSet<EventId>,
    /// An event without trustworthy causes, which may be why several are open.
    pub(crate) gap: Option<EventId>,
}

impl Order {
    /// `accepted` are all attempts on record in the replica. One that the journal lacks cannot be
    /// read, so it may be the actor's. Those `elsewhere` do not count: another remote accepted
    /// them, and this one has yet to be asked.
    pub(crate) fn of(
        journal: SettledJournal<'_>,
        replica: ReplicaId,
        actor: &Value,
        accepted: &BTreeSet<EventId>,
        elsewhere: &BTreeSet<EventId>,
    ) -> Self {
        // The records in the journal of the replica tell what is the actor's. The event that replay
        // settles on may stand for one that another replica has under the same id.
        let mut read = HashMap::new();
        let mut unclear = BTreeSet::new();
        let mut unapplied = BTreeSet::new();
        let mut attempts: BTreeMap<EventId, EventId> = BTreeMap::new();
        // The events of an attempt stand or fall together, even if a segment repeats one.
        let mut commands: BTreeMap<EventId, EventId> = BTreeMap::new();
        let named = replica.as_str();
        for record in journal
            .records()
            .filter(|record| record.found_in() == named)
        {
            let attempt = attempt_of(record);
            if record.replica() != named {
                if let Some(attempt) = attempt {
                    // A misplaced later event cannot undo the identity of the first.
                    read.entry(attempt).or_insert(false);
                    unapplied.insert(attempt);
                }
                continue;
            }
            let by_actor = record.actor() == Some(actor);
            if let Some(attempt) = attempt {
                // A pending filename says nothing about a sequenced event with the same id.
                if elsewhere.contains(&attempt) {
                    continue;
                }
                // A file that starts with another event has the contents of another attempt.
                let is_its_own = read.entry(attempt).or_insert(record.id() == attempt);
                if !*is_its_own {
                    continue;
                }
                if !by_actor || journal.quarantined().contains_key(&record.id()) {
                    unclear.insert(attempt);
                }
                if record.flaw().is_some() {
                    unapplied.insert(attempt);
                }
            }
            if by_actor {
                let id = record.id();
                commands.entry(id).or_insert(id);
                if let Some(attempt) = attempt {
                    let first = *attempts.entry(id).or_insert(attempt);
                    // Only one of two files that share an event tells what belongs together.
                    if first != attempt {
                        unclear.extend([first, attempt]);
                    }
                }
            }
        }
        commands.extend(attempts);
        let unread = accepted.difference(elsewhere).copied();
        let unread: BTreeSet<EventId> = unread.filter(|id| read.get(id) != Some(&true)).collect();
        commands.extend(unread.iter().map(|id| (*id, *id)));

        let mut walk = Walk::new(journal, &unread);
        for &id in commands.keys() {
            walk.visit_from(id);
        }
        unclear.extend(walk.cyclic.iter().filter_map(|id| commands.get(id)));
        let mut followed = HashSet::new();
        let mut gap = None;
        walk.reach(commands.keys().copied(), |id| {
            if gap.is_none() && walk.is_doubtful(id) {
                gap = Some(id);
            }
            for cause in walk
                .trusted(id)
                .iter()
                .filter(|cause| !walk.is_disputed(**cause))
            {
                let earlier = commands.get(cause);
                followed.extend(earlier.filter(|earlier| commands.get(&id) != Some(*earlier)));
            }
        });
        let mut open: BTreeSet<EventId> = commands.values().copied().collect();
        open.retain(|id| !followed.contains(id));
        // A later write can supersede an earlier one even while it waits on a missing cause.
        // Only a fully placed attempt can itself answer a retry.
        if gap.is_some() {
            let (_, pending) = causal_order(journal);
            unapplied.extend(pending.iter().filter_map(|id| commands.get(id)));
        }
        unclear.extend(open.intersection(&unapplied));
        Order {
            followed,
            open,
            unclear: &unclear | &unread,
            gap,
        }
    }

    /// Losing a receipt during backoff cannot turn an accepted retry into a new command.
    pub(crate) fn repeated<N>(
        &self,
        receipts: Vec<N>,
        recognized: Option<EventId>,
        identify: impl Fn(&N) -> Option<EventId>,
    ) -> Result<Vec<(N, Place)>, Error> {
        if let Some(id) = recognized
            && !receipts.iter().any(|receipt| identify(receipt) == Some(id))
            && self.place(id) != Place::Followed
        {
            return Err(Error::InvalidAcceptedAttempt(format!(
                "the receipt for accepted attempt {id} is missing or has changed"
            )));
        }
        Ok(receipts
            .into_iter()
            .map(|receipt| {
                let place = identify(&receipt).map_or(Place::Unknown, |id| self.place(id));
                (receipt, place)
            })
            .collect())
    }

    /// The place of an attempt that a receipt says is the actor's.
    pub(crate) fn place(&self, accepted: EventId) -> Place {
        if self.unclear.contains(&accepted) {
            Place::Unknown
        } else if self.followed.contains(&accepted) {
            Place::Followed
        } else if self.open.len() == 1 && self.open.contains(&accepted) {
            Place::Last
        } else {
            Place::Unknown
        }
    }
}

/// The attempt whose file has the event.
fn attempt_of(event: &Event) -> Option<EventId> {
    EventId::parse(Path::new(event.origin()).file_stem()?.to_str()?)
}

struct Walk<'a> {
    journal: SettledJournal<'a>,
    /// Attempts whose own records are not there. Whatever else goes by their ids is not theirs.
    unread: &'a BTreeSet<EventId>,
    doubtful: HashSet<EventId>,
    next_index: usize,
    index: HashMap<EventId, usize>,
    lowlink: HashMap<EventId, usize>,
    on_stack: HashSet<EventId>,
    stack: Vec<EventId>,
    cyclic: HashSet<EventId>,
}

impl<'a> Walk<'a> {
    fn new(journal: SettledJournal<'a>, unread: &'a BTreeSet<EventId>) -> Self {
        let invalid = journal.invalid().iter().filter_map(|found| found.event);
        let quarantined = journal.quarantined().keys().copied();
        Self {
            journal,
            unread,
            doubtful: invalid.chain(quarantined).collect(),
            next_index: 0,
            index: HashMap::new(),
            lowlink: HashMap::new(),
            on_stack: HashSet::new(),
            stack: Vec::new(),
            cyclic: HashSet::new(),
        }
    }

    /// Whether several events go by this id. Nothing tells which of them names its causes, nor which
    /// one another event names as its own cause.
    fn is_disputed(&self, id: EventId) -> bool {
        let is_known =
            || self.journal.event(id).is_some() || self.journal.unplaced_event(id).is_some();
        self.journal.quarantined().contains_key(&id) || (self.unread.contains(&id) && is_known())
    }

    fn deps(&self, id: EventId) -> &'a [EventId] {
        if self.is_disputed(id) {
            return &[];
        }
        self.journal.event(id).map_or(&[], |event| event.deps())
    }

    /// The causes of an event, unless it is on a cycle, where one of them has to be false.
    fn trusted(&self, id: EventId) -> &'a [EventId] {
        if self.cyclic.contains(&id) {
            return &[];
        }
        self.deps(id)
    }

    fn is_doubtful(&self, id: EventId) -> bool {
        self.journal.event(id).is_none() || self.doubtful.contains(&id) || self.cyclic.contains(&id)
    }

    /// Meets the events and all that is known to have come before them, once each.
    fn reach(&self, events: impl IntoIterator<Item = EventId>, mut meet: impl FnMut(EventId)) {
        let mut waiting: Vec<EventId> = events.into_iter().collect();
        let mut seen = HashSet::new();
        while let Some(id) = waiting.pop() {
            if seen.insert(id) {
                meet(id);
                waiting.extend_from_slice(self.trusted(id));
            }
        }
    }

    fn discover(&mut self, id: EventId) {
        let discovered = self.next_index;
        self.next_index += 1;
        self.index.insert(id, discovered);
        self.lowlink.insert(id, discovered);
        self.stack.push(id);
        self.on_stack.insert(id);
    }

    /// Finds the events on cycles.
    fn visit_from(&mut self, root: EventId) {
        if self.index.contains_key(&root) {
            return;
        }
        self.discover(root);
        let mut frames = vec![(root, 0usize)];
        while let Some((node, next_dep)) = frames.last_mut() {
            let node = *node;
            if let Some(&dep) = self.deps(node).get(*next_dep) {
                *next_dep += 1;
                if dep == node {
                    self.cyclic.insert(node);
                } else if !self.index.contains_key(&dep) {
                    self.discover(dep);
                    frames.push((dep, 0));
                } else if self.on_stack.contains(&dep)
                    && let Some(&dep_index) = self.index.get(&dep)
                    && let Some(node_low) = self.lowlink.get_mut(&node)
                {
                    *node_low = (*node_low).min(dep_index);
                }
                continue;
            }
            frames.pop();
            let node_low = self.lowlink.get(&node).copied();
            if node_low == self.index.get(&node).copied() {
                if self.stack.last() == Some(&node) {
                    self.stack.pop();
                    self.on_stack.remove(&node);
                } else {
                    while let Some(member) = self.stack.pop() {
                        self.on_stack.remove(&member);
                        self.cyclic.insert(member);
                        if member == node {
                            break;
                        }
                    }
                }
            }
            if let Some(node_low) = node_low
                && let Some(&(parent, _)) = frames.last()
                && let Some(parent_low) = self.lowlink.get_mut(&parent)
            {
                *parent_low = (*parent_low).min(node_low);
            }
        }
    }
}
