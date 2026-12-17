mod blockers;
mod close_impact;
mod components;
mod cycles;
mod dag;
#[cfg(test)]
mod fixture;
mod hierarchy;
mod leverage;
#[cfg(test)]
mod listing;
mod loops;
mod readiness;

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::event::{BLOCKS, DONE, Field, PARENT_CHILD, status};
use crate::id::EventId;
use crate::json::{self, Fields, Format, Int, Object, Value};
use crate::state::{HydratedIssue, Issue, Register, State, Texts};
use crate::time::event_time;

pub use blockers::BlockerLists;
pub use close_impact::{BeforeClose, CloseImpact};
pub use cycles::find_cycles;
pub use hierarchy::{
    HierarchyTree, IssueNeighborhood, NodeMarker, TreeEntry, TreePosition, TreeScope,
};
pub use leverage::{Bottleneck, EpicProgress, IssueLeverage, Leverage, SortOrder, sort_recent};
pub use loops::{GraphChange, OtherParents};
pub use readiness::Readiness;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subtree {
    IncludingRoot,
    DescendantsOnly,
}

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
        self.clone().into_value()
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

crate::json::from_object! {
    &Alternative => to_value,
    Alternative => into_value,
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

    fn alternatives(&self, register: &Register) -> Vec<Alternative> {
        match register {
            Register::Value(_, tags) => tags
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
        }
    }

    pub fn conflicts(&self, issue: HydratedIssue<'_>) -> Vec<(Field, Vec<Alternative>)> {
        issue
            .registers()
            .iter()
            .filter(|register| split(register))
            .map(|register| (register.field(), self.alternatives(register)))
            .collect()
    }

    pub fn status_conflicts(&self, issue: &Issue) -> Vec<Alternative> {
        issue
            .registers()
            .get(Field::Status)
            .filter(|register| split(register))
            .map(|register| self.alternatives(register))
            .unwrap_or_default()
    }

    pub fn status_event_reason(&self, issue: HydratedIssue<'_>, event: EventId) -> Option<String> {
        let raw = issue.as_issue();
        if let Some(reason) = raw
            .registers()
            .get(Field::Status)
            .and_then(Register::as_status)
            .and_then(|tags| tags.iter().find(|(id, _)| **id == event))
            .and_then(|(_, entry)| entry.close_reason.as_ref())
            .filter(|reason| reason.truthy())
            .map(crate::text::str_of)
        {
            return Some(reason);
        }
        raw.reopen_note_for(event).map(|note| note.reason.clone())
    }

    pub fn disputed_fields(&self, issue: &Issue) -> Vec<Field> {
        let mut out: Vec<Field> = (issue.registers().iter())
            .filter(|register| split(register))
            .map(Register::field)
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
        self.sorted_targets(issue, |kind| kind == PARENT_CHILD)
            .collect()
    }

    fn sorted_targets(
        &self,
        issue: &Issue,
        include: impl Fn(&str) -> bool,
    ) -> impl Iterator<Item = &Issue> {
        issue
            .deps()
            .sorted_matching(include)
            .filter_map(|edge| self.target(edge.to()))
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

    pub fn subtree(&self, root: EventId, mode: Subtree) -> BTreeSet<EventId> {
        let mut set = self.descendants(root);
        if mode == Subtree::IncludingRoot {
            set.insert(root);
        }
        set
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

    pub(crate) fn direct_predecessors(
        &self,
        issue: &Issue,
        scope: TreeScope,
    ) -> impl Iterator<Item = &Issue> {
        self.sorted_targets(issue, blocking)
            .filter(move |target| scope.includes(self, target))
    }

    fn predecessors(&self, issue: &Issue, scope: TreeScope) -> Vec<&Issue> {
        let mut found = HashMap::new();
        let mut add = |source: &Issue| {
            for target in self.direct_predecessors(source, scope) {
                found.insert(target.uid(), target);
            }
        };
        add(issue);
        self.ancestors_in(issue, TreeScope::Open).for_each(add);
        if issue.issue_type() == "epic" {
            for &uid in self.children(issue.uid()) {
                if let Some(child) = self.issue(uid).filter(|child| scope.includes(self, child)) {
                    found.insert(uid, child);
                }
            }
        }
        let mut predecessors: Vec<_> = found.into_values().collect();
        predecessors.sort_by_key(|issue| issue.key());
        predecessors
    }

    pub fn open_blockers(&self, issue: &Issue) -> Vec<&Issue> {
        self.predecessors(issue, TreeScope::Open)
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
        self.cycles_in(edges, None)
    }

    pub fn cycles_in(&self, edges: Edges, scope: Option<&BTreeSet<EventId>>) -> Vec<Vec<String>> {
        let within = |uid: &EventId| scope.is_none_or(|allowed| allowed.contains(uid));
        let follow = |uid: &EventId| -> Vec<EventId> {
            match edges {
                Edges::WaitsFor => self.waits_for(*uid).into_iter().filter(within).collect(),
                Edges::Blocking => {
                    let Some(issue) = self.issue(*uid) else {
                        return Vec::new();
                    };
                    issue
                        .deps()
                        .sorted_matching(blocking)
                        .filter_map(|edge| {
                            edge.to()
                                .id()
                                .filter(|to| self.issues.contains_key(to) && within(to))
                        })
                        .collect()
                }
            }
        };
        let mut nodes: Vec<EventId> = self.issues.keys().copied().filter(within).collect();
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
    if items.len() <= 4 {
        items.sort_by(|a, b| {
            a.priority()
                .cmp(&b.priority())
                .then_with(|| creation_and_key(a).cmp(&creation_and_key(b)))
        });
    } else {
        items.sort_by_cached_key(|issue| listing_key(issue));
    }
}

/// Sort the requested prefix as in [`sort_for_listing`]. The remaining items
/// stay in the slice in unspecified order.
#[inline]
pub fn sort_for_listing_prefix(items: &mut [&Issue], end: usize) {
    if items.len() < 2 || end == 0 {
        return;
    }
    if items.len() < 256 || end > items.len() / 8 {
        sort_for_listing(items);
        return;
    }
    select_prefix(items, end);
}

fn select_prefix(items: &mut [&Issue], end: usize) {
    let mut ranked: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, &issue)| (listing_key(issue), i, issue))
        .collect();
    if ranked.is_sorted_by(|a, b| a.0 <= b.0) {
        return;
    }
    if ranked.is_sorted_by(|a, b| a.0 > b.0) {
        items.reverse();
        return;
    }
    // The original position breaks ties just as a stable sort would.
    fn compare<K: Ord, T>(a: &(K, usize, T), b: &(K, usize, T)) -> std::cmp::Ordering {
        a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1))
    }
    let (page, _, _) = ranked.select_nth_unstable_by(end, compare);
    page.sort_unstable_by(compare);
    for (slot, (_, _, issue)) in items.iter_mut().zip(ranked) {
        *slot = issue;
    }
}

fn listing_key(issue: &Issue) -> (Int, (&str, &str)) {
    (issue.priority().number(), creation_and_key(issue))
}

fn creation_and_key(issue: &Issue) -> (&str, &str) {
    let created = issue.stamps.created_at.as_str().unwrap_or_default();
    (created, issue.key())
}

pub(crate) fn split(register: &Register) -> bool {
    register.len() > 1 && {
        match register {
            Register::Value(_, tags) => {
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
