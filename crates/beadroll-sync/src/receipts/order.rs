use std::collections::{BTreeSet, HashMap, HashSet};

use beadroll_core::id::EventId;
use beadroll_core::journal::SettledJournal;

use super::Acceptance;

/// In which order an actor made its accepted attempts. Their names do not tell, since a clock may
/// go back, but each one's causes hold all that its store could read then.
pub(crate) struct Order {
    /// Those known to have been made before another of them.
    outdated: BTreeSet<EventId>,
    /// An event without trustworthy causes, which may be why another is not known to be.
    pub(crate) gap: Option<EventId>,
}

impl Order {
    pub(crate) fn of(journal: SettledJournal<'_>, accepted: &BTreeSet<EventId>) -> Self {
        let mut walk = Walk::new(journal);
        for &id in accepted {
            walk.visit_from(id);
        }
        let mut waiting: Vec<EventId> = accepted
            .iter()
            .flat_map(|id| walk.trusted(*id))
            .copied()
            .collect();
        let mut seen = HashSet::new();
        while let Some(id) = waiting.pop() {
            if seen.insert(id) {
                waiting.extend_from_slice(walk.trusted(id));
            }
        }
        let outdated = accepted.iter().filter(|id| seen.contains(id));
        Order {
            outdated: outdated.copied().collect(),
            gap: walk.gap,
        }
    }

    pub(crate) fn acceptance(&self, accepted: EventId) -> Acceptance {
        if self.outdated.contains(&accepted) {
            Acceptance::Outdated
        } else {
            Acceptance::Accepted
        }
    }
}

struct Walk<'a> {
    journal: SettledJournal<'a>,
    doubtful: HashSet<EventId>,
    gap: Option<EventId>,
    next_index: usize,
    index: HashMap<EventId, usize>,
    lowlink: HashMap<EventId, usize>,
    on_stack: HashSet<EventId>,
    stack: Vec<EventId>,
    cyclic: HashSet<EventId>,
}

impl<'a> Walk<'a> {
    fn new(journal: SettledJournal<'a>) -> Self {
        let invalid = journal.invalid().iter().filter_map(|found| found.event);
        let quarantined = journal.quarantined().keys().copied();
        Self {
            journal,
            doubtful: invalid.chain(quarantined).collect(),
            gap: None,
            next_index: 0,
            index: HashMap::new(),
            lowlink: HashMap::new(),
            on_stack: HashSet::new(),
            stack: Vec::new(),
            cyclic: HashSet::new(),
        }
    }

    /// Of an event with several records, nothing tells which of them names its causes.
    fn deps(&self, id: EventId) -> &'a [EventId] {
        if self.journal.quarantined().contains_key(&id) {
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

    fn discover(&mut self, id: EventId) {
        if self.journal.event(id).is_none() || self.doubtful.contains(&id) {
            self.gap.get_or_insert(id);
        }
        let discovered = self.next_index;
        self.next_index += 1;
        self.index.insert(id, discovered);
        self.lowlink.insert(id, discovered);
        self.stack.push(id);
        self.on_stack.insert(id);
    }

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
                    self.gap.get_or_insert(node);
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
                    self.gap.get_or_insert(node);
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
