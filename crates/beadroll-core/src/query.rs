mod blockers;
mod loops;
mod readiness;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use crate::event::{BLOCKS, DONE, Field, PARENT_CHILD, status};
use crate::id::EventId;
use crate::json::{self, Fields, Format, Object, Value};
use crate::state::{Edge, HydratedIssue, Issue, Register, State, Texts};
use crate::time::event_time;

pub use blockers::BlockerLists;
pub use loops::{GraphChange, OtherParents};
pub use readiness::Readiness;

const MAX_CYCLES: usize = 200;

pub fn blocking(kind: &str) -> bool {
    kind == BLOCKS
}

#[derive(Clone, Debug, PartialEq)]
pub struct Alternative {
    pub value: Value,
    pub close_reason: Option<Value>,
    pub by: String,
    pub at: String,
    pub event: EventId,
}

impl Alternative {
    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("value", self.value.clone())
            .with_some("close_reason", self.close_reason.clone())
            .with("by", self.by.as_str())
            .with("at", self.at.as_str())
            .with("event", self.event.to_string())
            .into_object()
    }

    pub fn into_value(self) -> Object {
        Fields::new()
            .with("value", self.value)
            .with_some("close_reason", self.close_reason)
            .with("by", self.by)
            .with("at", self.at)
            .with("event", self.event.to_string())
            .into_object()
    }
}

impl From<&Alternative> for Value {
    fn from(alternative: &Alternative) -> Value {
        Value::from(alternative.to_value())
    }
}

impl From<Alternative> for Value {
    fn from(alternative: Alternative) -> Value {
        Value::from(alternative.into_value())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edges {
    WaitsFor,
    Blocking,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyScope {
    All,
    Subtree(EventId),
}

impl State {
    fn alternative(
        &self,
        event: EventId,
        value: Value,
        close_reason: Option<Value>,
    ) -> Alternative {
        Alternative {
            value,
            close_reason,
            by: self.who(event),
            at: event_time(event.millis()),
            event,
        }
    }

    pub fn conflicts(&self, issue: HydratedIssue<'_>) -> Vec<(Field, Vec<Alternative>)> {
        let mut out = Vec::new();
        for (field, register) in issue.registers() {
            if split(register) {
                let alternatives = match register {
                    Register::Value(tags) => tags
                        .iter()
                        .map(|(event, value)| self.alternative(*event, value.clone(), None))
                        .collect(),
                    Register::Status(tags) => tags
                        .iter()
                        .map(|(event, entry)| {
                            self.alternative(
                                *event,
                                entry.status.clone(),
                                entry.conflict_reason().cloned(),
                            )
                        })
                        .collect(),
                };
                out.push((*field, alternatives));
            }
        }
        out
    }

    pub fn disputed_fields(&self, issue: &Issue) -> Vec<Field> {
        let mut out: Vec<Field> = (issue.registers().iter())
            .filter(|(_, register)| split(register))
            .map(|(field, _)| *field)
            .collect();
        if let Texts::There(stored) = issue.texts() {
            out.extend(stored.disputed.iter().copied());
        }
        out
    }

    pub fn disputed(&self, issue: &Issue, field: Field) -> bool {
        self.disputed_fields(issue).contains(&field)
    }

    pub fn is_done(&self, issue: &Issue) -> bool {
        DONE.contains(&issue.status()) && !self.disputed(issue, Field::Status)
    }

    #[cfg(test)]
    pub(crate) fn reaches(&self, start: EventId, goal: EventId) -> bool {
        let (mut stack, mut seen) = (vec![start], HashSet::new());
        while let Some(uid) = stack.pop() {
            if uid == goal {
                return true;
            }
            if !self.issues.contains_key(&uid) || !seen.insert(uid) {
                continue;
            }
            stack.extend(self.waits_for(uid));
        }
        false
    }

    pub fn parents_of(&self, issue: &Issue) -> Vec<&Issue> {
        let mut edges: Vec<&Edge> = issue.deps().keys().collect();
        edges.sort();
        edges
            .into_iter()
            .filter(|edge| edge.kind() == PARENT_CHILD)
            .filter_map(|edge| self.target(edge.to()))
            .collect()
    }

    pub fn descendants(&self, uid: EventId) -> BTreeSet<EventId> {
        let mut found = BTreeSet::new();
        let mut stack: Vec<EventId> = self.children(uid).to_vec();
        while let Some(child) = stack.pop() {
            if child != uid && found.insert(child) {
                stack.extend(self.children(child).iter().copied());
            }
        }
        found
    }

    pub fn subtrees_leaf_up(&self, roots: &[EventId]) -> Vec<EventId> {
        let pending = |uid: EventId| {
            let mut children = self.children(uid).to_vec();
            children.reverse();
            children
        };
        let mut listed = Vec::new();
        let mut seen = HashSet::new();
        for &root in roots {
            if !seen.insert(root) {
                continue;
            }
            let mut stack = vec![(root, pending(root))];
            while let Some((_, children)) = stack.last_mut() {
                match children.pop() {
                    Some(child) => {
                        if seen.insert(child) {
                            stack.push((child, pending(child)));
                        }
                    }
                    None => listed.extend(stack.pop().map(|(uid, _)| uid)),
                }
            }
        }
        listed
    }

    pub(crate) fn direct_blockers(&self, issue: &Issue) -> Vec<&Issue> {
        let mut edges: Vec<&Edge> = issue.deps().keys().collect();
        edges.sort();
        edges
            .into_iter()
            .filter(|edge| blocking(edge.kind()))
            .filter_map(|edge| self.target(edge.to()))
            .filter(|target| !self.is_done(target))
            .collect()
    }

    pub fn open_blockers(&self, issue: &Issue) -> Vec<&Issue> {
        let mut found: HashMap<EventId, &Issue> = self
            .direct_blockers(issue)
            .into_iter()
            .map(|b| (b.uid(), b))
            .collect();
        if issue.issue_type() == "epic" {
            for child in self.children(issue.uid()) {
                if let Some(child) = self.issue(*child).filter(|child| !self.is_done(child)) {
                    found.insert(child.uid(), child);
                }
            }
        }
        let mut seen = HashSet::from([issue.uid()]);
        let mut queue = self.parents_of(issue);
        while let Some(parent) = queue.pop() {
            if seen.contains(&parent.uid()) || self.is_done(parent) {
                continue;
            }
            seen.insert(parent.uid());
            found.extend(
                self.direct_blockers(parent)
                    .into_iter()
                    .map(|b| (b.uid(), b)),
            );
            queue.extend(self.parents_of(parent));
        }
        let mut blockers: Vec<&Issue> = found.into_values().collect();
        blockers.sort_by(|a, b| a.key().cmp(b.key()));
        blockers
    }

    pub fn is_ready(&self, held: &Readiness<'_>, issue: &Issue) -> bool {
        issue.status() == status::OPEN
            && issue.claim().is_none()
            && !held.is_blocked(issue)
            && !self.disputed(issue, Field::Status)
    }

    pub fn ready(&self, scope: ReadyScope) -> Vec<&Issue> {
        let beneath = match scope {
            ReadyScope::All => None,
            ReadyScope::Subtree(root) => Some(self.descendants(root)),
        };
        let held = self.readiness();
        let mut items: Vec<&Issue> = self
            .issues()
            .filter(|issue| {
                beneath
                    .as_ref()
                    .is_none_or(|beneath| beneath.contains(&issue.uid()))
            })
            .filter(|issue| self.is_ready(&held, issue))
            .collect();
        sort_for_listing(&mut items);
        items
    }

    pub fn cycles(&self, edges: Edges) -> Vec<Vec<String>> {
        let follow = |uid: &EventId| -> Vec<EventId> {
            match edges {
                Edges::WaitsFor => self.waits_for(*uid),
                Edges::Blocking => {
                    let Some(issue) = self.issue(*uid) else {
                        return Vec::new();
                    };
                    let mut targets: Vec<&Edge> = issue.deps().keys().collect();
                    targets.sort();
                    targets
                        .into_iter()
                        .filter(|edge| blocking(edge.kind()))
                        .filter_map(|edge| edge.to().id().filter(|to| self.issues.contains_key(to)))
                        .collect()
                }
            }
        };
        let mut nodes: Vec<EventId> = self.issues.keys().copied().collect();
        nodes.sort_unstable();
        find_cycles(&nodes, &follow)
            .into_iter()
            .map(|cycle| {
                cycle
                    .iter()
                    .map(|uid| {
                        self.issue(*uid)
                            .map_or_else(|| uid.to_string(), |i| i.key().to_owned())
                    })
                    .collect()
            })
            .collect()
    }
}

pub fn sort_for_listing(items: &mut [&Issue]) {
    items.sort_by(|a, b| {
        (a.priority().cmp(&b.priority()))
            .then_with(|| created(a).cmp(created(b)))
            .then_with(|| a.key().cmp(b.key()))
    });
}

fn created(issue: &Issue) -> &str {
    (issue.get(Field::CreatedAt))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

pub(crate) fn split(register: &Register) -> bool {
    register.len() > 1 && {
        match register {
            Register::Value(tags) => {
                let distinct: HashSet<String> = tags.values().map(dumps).collect();
                distinct.len() > 1
            }
            Register::Status(tags) => {
                let distinct: HashSet<(String, Option<String>)> = (tags.values())
                    .map(|entry| (dumps(&entry.status), entry.conflict_reason().map(dumps)))
                    .collect();
                distinct.len() > 1
            }
        }
    }
}

fn dumps(value: &Value) -> String {
    json::write(value, Format::SORTED_ASCII).unwrap_or_else(|_| format!("{value:?}"))
}

fn strongly_connected<N, F>(nodes: &[N], edges: &F) -> Vec<Vec<N>>
where
    N: Clone + Ord + Hash,
    F: Fn(&N) -> Vec<N>,
{
    let mut index: HashMap<N, usize> = HashMap::new();
    let mut low: HashMap<N, usize> = HashMap::new();
    let (mut on_stack, mut stack, mut out) = (HashSet::new(), Vec::new(), Vec::new());
    for root in nodes {
        if index.contains_key(root) {
            continue;
        }
        let mut work = vec![(root.clone(), edges(root).into_iter())];
        index.insert(root.clone(), index.len());
        low.insert(root.clone(), index.len() - 1);
        stack.push(root.clone());
        on_stack.insert(root.clone());
        while let Some((node, children)) = work.last_mut() {
            let node = node.clone();
            if let Some(child) = children.next() {
                if !index.contains_key(&child) {
                    let at = index.len();
                    index.insert(child.clone(), at);
                    low.insert(child.clone(), at);
                    stack.push(child.clone());
                    on_stack.insert(child.clone());
                    let next = edges(&child).into_iter();
                    work.push((child, next));
                } else if on_stack.contains(&child) {
                    let reached = index.get(&child).copied().unwrap_or(usize::MAX);
                    if let Some(own) = low.get_mut(&node) {
                        *own = (*own).min(reached);
                    }
                }
                continue;
            }
            work.pop();
            let node_low = low.get(&node).copied().unwrap_or(usize::MAX);
            if let Some((parent, _)) = work.last()
                && let Some(parent_low) = low.get_mut(parent)
            {
                *parent_low = (*parent_low).min(node_low);
            }
            if Some(&node_low) == index.get(&node) {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack.remove(&member);
                    let last = member == node;
                    component.push(member);
                    if last {
                        break;
                    }
                }
                if component.len() > 1 || edges(&node).contains(&node) {
                    component.sort();
                    out.push(component);
                }
            }
        }
    }
    out
}

pub fn find_cycles<N, F>(nodes: &[N], edges: &F) -> Vec<Vec<N>>
where
    N: Clone + Ord + Hash,
    F: Fn(&N) -> Vec<N>,
{
    let mut cycles: Vec<Vec<N>> = Vec::new();
    let mut components = strongly_connected(nodes, edges);
    while cycles.len() < MAX_CYCLES {
        let Some(component) = components.pop() else {
            break;
        };
        let mut component: BTreeSet<N> = component.into_iter().collect();
        let Some(start) = component.first().cloned() else {
            continue;
        };
        let inside = |uid: &N, component: &BTreeSet<N>| -> Vec<N> {
            edges(uid)
                .into_iter()
                .filter(|to| component.contains(to))
                .collect()
        };
        let mut path = vec![start.clone()];
        let mut blocked: HashSet<N> = HashSet::from([start.clone()]);
        let mut closed: HashSet<N> = HashSet::new();
        let mut unblock_later: HashMap<N, BTreeSet<N>> = HashMap::new();
        let mut work = vec![(start.clone(), inside(&start, &component).into_iter())];
        while cycles.len() < MAX_CYCLES {
            let Some((node, children)) = work.last_mut() else {
                break;
            };
            let node = node.clone();
            if let Some(child) = children.next() {
                if child == start {
                    cycles.push(path.clone());
                    closed.extend(path.iter().cloned());
                } else if !blocked.contains(&child) {
                    path.push(child.clone());
                    blocked.insert(child.clone());
                    closed.remove(&child);
                    let next = inside(&child, &component).into_iter();
                    work.push((child, next));
                }
                continue;
            }
            work.pop();
            path.pop();
            if closed.contains(&node) {
                let mut queue = vec![node];
                while let Some(unblocked) = queue.pop() {
                    if blocked.remove(&unblocked) {
                        queue.extend(unblock_later.remove(&unblocked).unwrap_or_default());
                    }
                }
            } else {
                for to in inside(&node, &component) {
                    unblock_later.entry(to).or_default().insert(node.clone());
                }
            }
        }
        component.remove(&start);
        let remaining: Vec<N> = component.iter().cloned().collect();
        let within = |uid: &N| inside(uid, &component);
        components.extend(strongly_connected(&remaining, &within));
    }
    cycles
}
