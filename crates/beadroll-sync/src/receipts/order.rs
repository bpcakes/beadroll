use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::{Event, SettledJournal};
use beadroll_core::json::Value;
use beadroll_core::order::causal_order;
use beadroll_core::query::visit_components;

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
    last: Option<EventId>,
    pub(super) last_events: Vec<EventId>,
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
        let conflicts = walk.find_cycles(&commands);
        unapplied.extend(&conflicts);
        unclear.extend(walk.cyclic.iter().filter_map(|id| commands.get(id)));
        let (followed, gap) = walk.followed(&commands, &conflicts);
        let mut open: BTreeSet<EventId> = commands.values().copied().collect();
        open.retain(|id| !followed.contains(id));
        // A later write can supersede an earlier one even while it waits on a missing cause.
        // Only a fully placed attempt can itself answer a retry.
        if gap.is_some() {
            let (_, pending) = causal_order(journal);
            unapplied.extend(pending.iter().filter_map(|id| commands.get(id)));
        }
        unclear.extend(open.intersection(&unapplied));
        let last = open.first().copied().filter(|_| open.len() == 1);
        let last_events = commands
            .into_iter()
            .filter_map(|(event, command)| (Some(command) == last).then_some(event))
            .collect();
        Order {
            followed,
            last,
            last_events,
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
        } else if self.last == Some(accepted) {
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
    cyclic: BTreeSet<EventId>,
}

impl<'a> Walk<'a> {
    fn new(journal: SettledJournal<'a>, unread: &'a BTreeSet<EventId>) -> Self {
        let invalid = journal.invalid().iter().filter_map(|found| found.event);
        let quarantined = journal.quarantined().keys().copied();
        Self {
            journal,
            unread,
            doubtful: invalid.chain(quarantined).collect(),
            cyclic: BTreeSet::new(),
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
        // Replay can place an invalid envelope using just the readable part of its causes.
        if self.doubtful.contains(&id) || self.is_disputed(id) {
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

    fn followed(
        &self,
        commands: &BTreeMap<EventId, EventId>,
        conflicts: &HashSet<EventId>,
    ) -> (HashSet<EventId>, Option<EventId>) {
        let mut followed = HashSet::new();
        let mut gap = None;
        let mut origins = HashMap::new();
        let mut waiting = Vec::new();
        for (&event, &command) in commands.iter().rev() {
            if conflicts.contains(&command) {
                continue;
            }
            waiting.push(event);
            while let Some(id) = waiting.pop() {
                if gap.is_none() && self.is_doubtful(id) {
                    gap = Some(id);
                }
                for &cause in self.trusted(id) {
                    if let Some(&earlier) = commands.get(&cause) {
                        if earlier != command && !self.is_disputed(cause) {
                            followed.insert(earlier);
                        }
                        // Only an independent later command can order the members of a cycle.
                        if !conflicts.contains(&earlier) {
                            continue;
                        }
                    }
                    // Keep the originating command when following indirect dependencies.
                    // Two distinct origins suffice since at most one can be the earlier command.
                    match origins.entry(cause) {
                        Entry::Vacant(slot) => {
                            slot.insert(Some(command));
                        }
                        Entry::Occupied(mut slot) if slot.get().is_some_and(|c| c != command) => {
                            slot.insert(None);
                        }
                        Entry::Occupied(_) => continue,
                    }
                    waiting.push(cause);
                }
            }
        }
        (followed, gap)
    }

    fn find_cycles(&mut self, commands: &BTreeMap<EventId, EventId>) -> HashSet<EventId> {
        let events = self.journal.events();
        let mut edges: Vec<Vec<usize>> = events
            .keys()
            .map(|&id| {
                self.deps(id)
                    .iter()
                    .filter_map(|dep| events.get_index_of(dep))
                    .collect()
            })
            .collect();
        let id_at = |&at: &usize| events.get_index(at).map(|(&id, _)| id);
        visit_components(events.len(), &edges, |members| {
            if members.len() > 1 || members.first().is_some_and(|&i| edges[i].contains(&i)) {
                self.cyclic.extend(members.iter().filter_map(id_at));
            }
        });

        let mut conflicts = HashSet::new();
        if commands.iter().all(|(event, command)| event == command) {
            return conflicts;
        }
        for id in &self.cyclic {
            if let Some(i) = events.get_index_of(id) {
                edges[i].clear();
            }
        }
        // Joining each batch can put different commands on a cycle even in an acyclic journal.
        let mut first = HashMap::new();
        for (event, command) in commands {
            if let Some(i) = events.get_index_of(event) {
                let j = *first.entry(command).or_insert(i);
                if i != j {
                    edges[i].push(j);
                    edges[j].push(i);
                }
            }
        }
        visit_components(events.len(), &edges, |members| {
            let mut group = members
                .iter()
                .filter_map(id_at)
                .filter_map(|id| commands.get(&id));
            if let Some(first) = group.next()
                && group.clone().any(|other| other != first)
            {
                conflicts.insert(*first);
                conflicts.extend(group);
            }
        });
        conflicts
    }
}
