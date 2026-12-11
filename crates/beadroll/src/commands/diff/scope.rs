use std::collections::{BTreeSet, HashMap, HashSet};

use beadroll_core::event::PARENT_CHILD;
use beadroll_core::id::EventId;
use beadroll_core::journal::Event;
use beadroll_core::op::{DepRemoval, Op};
use beadroll_core::order::causal_order;
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::{FullKnowledge, Issue, State, Target};

pub(super) fn epic_events<'a>(
    snapshot: &'a Snapshot,
    epic: EventId,
    window: &[EventId],
) -> Vec<&'a Event> {
    let window_set: HashSet<EventId> = window.iter().copied().collect();
    if window_set.is_empty() {
        return Vec::new();
    }
    let settled = snapshot.journal();
    let st = snapshot.state();
    let knowledge = snapshot.knowledge();
    let inert: HashSet<EventId> = st.integrity().iter().filter_map(|e| e.event).collect();
    let (ordered, _) = causal_order(settled);
    let mut graph = ParentGraph::default();
    let mut matched = Vec::new();
    for id in ordered {
        let Some(event) = settled.event(id) else {
            continue;
        };
        let in_window = window_set.contains(&id);
        let before = in_window && event_in_subtree(event, &graph, epic);
        let skipped = matches!(event.op(), Op::Quarantined | Op::Invalid)
            || settled.quarantined().contains_key(&id)
            || inert.contains(&id);
        if !skipped {
            graph.apply(event, &st, knowledge);
        }
        if in_window && (before || event_in_subtree(event, &graph, epic)) {
            matched.push(event);
        }
    }
    matched
}

fn event_in_subtree(event: &Event, graph: &ParentGraph, epic: EventId) -> bool {
    if event
        .issue()
        .and_then(Target::id)
        .is_some_and(|uid| graph.in_subtree(uid, epic))
    {
        return true;
    }
    match event.op() {
        Op::Create(making) => {
            event.id() == epic
                || making
                    .parent
                    .is_some_and(|parent| graph.in_subtree(parent, epic))
        }
        _ => false,
    }
}

#[derive(Default)]
struct ParentGraph {
    created: HashSet<EventId>,
    tags: HashMap<(EventId, EventId), Vec<EventId>>,
    parents: HashMap<EventId, BTreeSet<EventId>>,
    retracted: HashMap<(EventId, EventId), Vec<EventId>>,
    pending_dangling: HashMap<EventId, Vec<EventId>>,
}

impl ParentGraph {
    fn in_subtree(&self, uid: EventId, epic: EventId) -> bool {
        if uid == epic {
            return true;
        }
        let mut seen = HashSet::new();
        let mut stack = vec![uid];
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            if let Some(parents) = self.parents.get(&current) {
                for &parent in parents {
                    if parent == epic {
                        return true;
                    }
                    stack.push(parent);
                }
            }
        }
        false
    }

    fn apply(&mut self, event: &Event, st: &State, knowledge: FullKnowledge<'_>) {
        match event.op() {
            Op::Create(making) => {
                let uid = event.id();
                self.created.insert(uid);
                for dep in &making.dangling {
                    if dep.kind() != PARENT_CHILD {
                        continue;
                    }
                    let Some(parent) = st.resolve(dep.depends_on_id()).map(Issue::uid) else {
                        continue;
                    };
                    if parent == uid {
                        continue;
                    }
                    if self.created.contains(&parent) {
                        self.bind_dangling(uid, parent, knowledge);
                    } else {
                        self.pending_dangling.entry(parent).or_default().push(uid);
                    }
                }
                if let Some(children) = self.pending_dangling.remove(&uid) {
                    for child in children {
                        self.bind_dangling(child, uid, knowledge);
                    }
                }
            }
            Op::DepAdd { to, kind, .. } if kind.as_deref() == Some(PARENT_CHILD) => {
                if let (Some(child), Some(parent)) =
                    (event.issue().and_then(Target::id), resolve_target(to, st))
                {
                    self.add_tag(child, parent, event.id());
                }
            }
            Op::DepRemove { target, kind } if kind.as_deref().is_none_or(|k| k == PARENT_CHILD) => {
                let Some(child) = event.issue().and_then(Target::id) else {
                    return;
                };
                self.remove(child, event.id(), target, st, knowledge);
            }
            _ => {}
        }
    }

    fn bind_dangling(&mut self, child: EventId, parent: EventId, knowledge: FullKnowledge<'_>) {
        let taken_back = self
            .retracted
            .get(&(child, parent))
            .is_some_and(|removals| removals.iter().any(|&r| knowledge.saw(r, child)));
        if !taken_back {
            self.add_tag(child, parent, child);
        }
    }

    fn add_tag(&mut self, child: EventId, parent: EventId, tag: EventId) {
        let entry = self.tags.entry((child, parent)).or_default();
        if !entry.contains(&tag) {
            entry.push(tag);
        }
        self.parents.entry(child).or_default().insert(parent);
    }

    fn remove(
        &mut self,
        child: EventId,
        removal: EventId,
        target: &DepRemoval,
        st: &State,
        knowledge: FullKnowledge<'_>,
    ) {
        match target {
            DepRemoval::Key(key) => {
                let Some(parent) = st.resolve(key).map(Issue::uid) else {
                    return;
                };
                if let Some(waiting) = self.pending_dangling.get_mut(&parent) {
                    waiting.retain(|&uid| uid != child);
                }
                if knowledge.saw(removal, child) {
                    self.drop_tags(child, parent, |tag| tag == child);
                }
            }
            DepRemoval::To(to) => {
                let Some(parent) = resolve_target(to, st) else {
                    return;
                };
                self.drop_tags(child, parent, |tag| knowledge.saw(removal, tag));
                self.retracted
                    .entry((child, parent))
                    .or_default()
                    .push(removal);
            }
            DepRemoval::MissingTarget => {}
        }
    }

    fn drop_tags(&mut self, child: EventId, parent: EventId, remove: impl Fn(EventId) -> bool) {
        let empty = match self.tags.get_mut(&(child, parent)) {
            Some(tags) => {
                tags.retain(|&tag| !remove(tag));
                tags.is_empty()
            }
            None => false,
        };
        if empty {
            self.tags.remove(&(child, parent));
            if let Some(parents) = self.parents.get_mut(&child) {
                parents.remove(&parent);
                if parents.is_empty() {
                    self.parents.remove(&child);
                }
            }
        }
    }
}

fn resolve_target(target: &Target, st: &State) -> Option<EventId> {
    match target {
        Target::Id(id) => Some(*id),
        Target::Text(raw) => st.resolve(raw.as_str()).map(Issue::uid),
    }
}
