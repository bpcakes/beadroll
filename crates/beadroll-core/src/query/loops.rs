use std::collections::{HashMap, HashSet, VecDeque};

use crate::event::PARENT_CHILD;
use crate::id::EventId;
use crate::query::blocking;
use crate::state::State;

impl State {
    pub fn would_wait_for_itself(&self, change: GraphChange) -> bool {
        let graph = Planned {
            st: self,
            change: Some(change),
        };
        match change.cycle_starts() {
            CycleStarts::SelfLoop(_) => true,
            CycleStarts::Search(starts) => {
                starts.into_iter().any(|start| graph.reaches(start, start))
            }
        }
    }

    pub fn cycle_witness(&self, change: GraphChange) -> Option<Vec<String>> {
        let graph = Planned {
            st: self,
            change: Some(change),
        };
        let key_of = |uid: EventId| {
            self.issue(uid)
                .map_or_else(|| uid.to_string(), |i| i.key().to_owned())
        };
        let starts = match change.cycle_starts() {
            CycleStarts::SelfLoop(uid) => {
                let key = key_of(uid);
                return Some(vec![key.clone(), key]);
            }
            CycleStarts::Search(starts) => starts,
        };
        for start in starts {
            if let Some(nodes) = graph.shortest_cycle(start) {
                let mut keys: Vec<String> = Vec::with_capacity(nodes.len());
                for node in nodes {
                    let key = key_of(node.id());
                    if keys.last() != Some(&key) {
                        keys.push(key);
                    }
                }
                if keys.len() >= 2 {
                    return Some(keys);
                }
            }
        }
        None
    }

    pub fn passes_down_to(&self, parent: EventId, goal: EventId) -> bool {
        let graph = Planned {
            st: self,
            change: None,
        };
        graph.reaches(Waiting::Passed(parent), Waiting::Issue(goal))
    }

    pub fn waits_on(&self, start: EventId, goal: EventId) -> bool {
        let graph = Planned {
            st: self,
            change: None,
        };
        start == goal || graph.reaches(Waiting::Issue(start), Waiting::Issue(goal))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphChange {
    Prerequisite {
        issue: EventId,
        target: EventId,
    },
    Parent {
        child: EventId,
        parent: EventId,
        others: OtherParents,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherParents {
    Kept,
    Replaced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Waiting {
    Issue(EventId),
    Passed(EventId),
}

impl Waiting {
    fn id(self) -> EventId {
        match self {
            Waiting::Issue(id) | Waiting::Passed(id) => id,
        }
    }
}

enum CycleStarts {
    SelfLoop(EventId),
    Search(Vec<Waiting>),
}

impl GraphChange {
    fn cycle_starts(self) -> CycleStarts {
        match self {
            Self::Prerequisite { issue, target } if issue == target => CycleStarts::SelfLoop(issue),
            Self::Parent { child, parent, .. } if child == parent => CycleStarts::SelfLoop(child),
            Self::Prerequisite { issue, .. } => {
                CycleStarts::Search(vec![Waiting::Issue(issue), Waiting::Passed(issue)])
            }
            Self::Parent { child, parent, .. } => CycleStarts::Search(vec![
                Waiting::Issue(parent),
                Waiting::Issue(child),
                Waiting::Passed(child),
            ]),
        }
    }
}

struct Planned<'s> {
    st: &'s State,
    change: Option<GraphChange>,
}

impl Planned<'_> {
    fn shortest_cycle(&self, start: Waiting) -> Option<Vec<Waiting>> {
        let mut parent: HashMap<Waiting, Waiting> = HashMap::new();
        let mut queue = VecDeque::from([start]);
        while let Some(node) = queue.pop_front() {
            for next in self.next(node) {
                if next == start {
                    let mut path = vec![start];
                    let mut cursor = node;
                    while cursor != start {
                        path.push(cursor);
                        cursor = *parent.get(&cursor)?;
                    }
                    path.push(start);
                    path.reverse();
                    return Some(path);
                }
                if let std::collections::hash_map::Entry::Vacant(slot) = parent.entry(next) {
                    slot.insert(node);
                    queue.push_back(next);
                }
            }
        }
        None
    }

    fn reaches(&self, start: Waiting, goal: Waiting) -> bool {
        let mut seen = HashSet::new();
        let mut stack = self.next(start);
        while let Some(node) = stack.pop() {
            if node == goal {
                return true;
            }
            if seen.insert(node) {
                stack.extend(self.next(node));
            }
        }
        false
    }

    fn next(&self, node: Waiting) -> Vec<Waiting> {
        let id = node.id();
        let mut out: Vec<Waiting> = self
            .prerequisites(id)
            .into_iter()
            .map(Waiting::Issue)
            .collect();
        if matches!(node, Waiting::Issue(_)) {
            out.extend(self.children(id).into_iter().map(Waiting::Issue));
        }
        out.extend(self.parents(id).into_iter().map(Waiting::Passed));
        out
    }

    fn targets(&self, id: EventId, include: impl Fn(&str) -> bool) -> Vec<EventId> {
        (self.st.issues.get(&id).into_iter())
            .flat_map(|issue| issue.deps().keys())
            .filter(|edge| include(edge.kind()))
            .filter_map(|edge| edge.to().id().filter(|to| self.st.issues.contains_key(to)))
            .collect()
    }

    fn prerequisites(&self, id: EventId) -> Vec<EventId> {
        let mut out = self.targets(id, blocking);
        if let Some(GraphChange::Prerequisite { issue, target }) = self.change
            && issue == id
        {
            out.push(target);
        }
        out
    }

    fn parents(&self, id: EventId) -> Vec<EventId> {
        let replaced = matches!(
            self.change,
            Some(GraphChange::Parent {
                child,
                others: OtherParents::Replaced,
                ..
            }) if child == id
        );
        let mut out: Vec<EventId> = if replaced {
            Vec::new()
        } else {
            self.targets(id, |kind| kind == PARENT_CHILD)
        };
        if let Some(GraphChange::Parent { child, parent, .. }) = self.change
            && child == id
        {
            out.push(parent);
        }
        out
    }

    fn children(&self, id: EventId) -> Vec<EventId> {
        let mut out: Vec<EventId> = self.st.children(id).to_vec();
        if let Some(GraphChange::Parent {
            child,
            parent,
            others,
        }) = self.change
        {
            if others == OtherParents::Replaced && parent != id {
                out.retain(|c| *c != child);
            }
            if parent == id && !out.contains(&child) {
                out.push(child);
            }
        }
        out
    }
}
