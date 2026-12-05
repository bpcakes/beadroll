use indexmap::IndexSet;

use crate::event::PARENT_CHILD;
use crate::state::{Issue, State, Target};
use crate::work::{Work, tally};

use super::blocking;

const NONE: u32 = u32::MAX;

const EMPTY: u32 = 0;

fn small(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(NONE)
}

#[derive(Clone, Debug)]
struct Rows {
    starts: Vec<u32>,
    items: Vec<u32>,
}

impl Rows {
    fn of(count: usize, mut fill: impl FnMut(usize, &mut Vec<u32>)) -> Rows {
        let mut rows = Rows {
            starts: Vec::with_capacity(count + 1),
            items: Vec::new(),
        };
        rows.starts.push(0);
        for at in 0..count {
            fill(at, &mut rows.items);
            rows.starts.push(small(rows.items.len()));
        }
        rows
    }

    fn slice(&self, at: u32) -> &[u32] {
        let at = at as usize;
        match (self.starts.get(at), self.starts.get(at + 1)) {
            (Some(&from), Some(&to)) => {
                (self.items.get(from as usize..to as usize)).unwrap_or_default()
            }
            _ => &[],
        }
    }

    fn row(&self, at: u32) -> &[u32] {
        let row = self.slice(at);
        tally(Work::Edge, row.len());
        row
    }

    fn item(&self, at: u32, next: usize) -> Option<u32> {
        let item = self.slice(at).get(next).copied();
        tally(Work::Edge, usize::from(item.is_some()));
        item
    }
}

#[derive(Clone, Debug)]
enum Scope {
    All,
    Ancestors(IndexSet<usize>),
}

impl Scope {
    fn row(&self, global: usize) -> Option<usize> {
        match self {
            Self::All => Some(global),
            Self::Ancestors(places) => places.get_index_of(&global),
        }
    }

    fn done_at(&self, state: &State, done: &[bool], global: usize) -> bool {
        match self.row(global) {
            Some(row) => done[row],
            None => state
                .issues
                .get_index(global)
                .is_some_and(|(_, i)| state.is_done(i)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BlockerLists<'a> {
    state: &'a State,
    scope: Scope,
    done: Vec<bool>,
    parents: Rows,
    direct: Rows,
    inherited: Vec<u32>,
    sets: Vec<Box<[u32]>>,
}

impl<'a> BlockerLists<'a> {
    pub fn of(&self, issue: &Issue) -> Vec<&'a Issue> {
        let place = self.state.issues.get_index_of(&issue.uid());
        let at = place.and_then(|global| self.scope.row(global));
        let Some(at) = at.map(small) else {
            return self.state.open_blockers(issue);
        };
        let mut found: Vec<u32> = match self.inherited.get(at as usize) {
            Some(&set) if set != NONE => self.set(set).to_vec(),
            _ => {
                let mut found = self.direct.row(at).to_vec();
                for &parent in self.parents.row(at) {
                    if let Some(&set) = self.inherited.get(parent as usize) {
                        found.extend_from_slice(self.set(set));
                    }
                }
                found
            }
        };
        if issue.issue_type() == "epic" {
            let children = self.state.children(issue.uid()).iter();
            let places = children.filter_map(|child| self.state.issues.get_index_of(child));
            found.extend(
                places
                    .filter(|&child| !self.scope.done_at(self.state, &self.done, child))
                    .map(small),
            );
        }
        found.sort_unstable();
        found.dedup();
        let state = self.state;
        let mut listed: Vec<&'a Issue> = (found.iter())
            .filter_map(|&at| state.issues.get_index(at as usize))
            .map(|(_, issue)| &**issue)
            .collect();
        listed.sort_by(|a, b| a.key().cmp(b.key()));
        listed
    }

    fn set(&self, at: u32) -> &[u32] {
        self.sets
            .get(at as usize)
            .map(|set| &set[..])
            .unwrap_or_default()
    }
}

impl State {
    pub fn blocker_lists(&self) -> BlockerLists<'_> {
        self.build_blocker_lists(Scope::All)
    }

    pub fn blocker_lists_for(&self, issues: &[&Issue]) -> BlockerLists<'_> {
        let mut scope: IndexSet<usize> = issues
            .iter()
            .filter_map(|issue| self.issues.get_index_of(&issue.uid()))
            .collect();
        let mut next = 0;
        while let Some(&global) = scope.get_index(next) {
            next += 1;
            if let Some((_, issue)) = self.issues.get_index(global) {
                for edge in issue.deps().keys().filter(|e| e.kind() == PARENT_CHILD) {
                    if let Some((parent, _, issue)) =
                        edge.to().id().and_then(|id| self.issues.get_full(&id))
                        && !self.is_done(issue)
                    {
                        scope.insert(parent);
                    }
                }
            }
        }
        self.build_blocker_lists(Scope::Ancestors(scope))
    }

    fn build_blocker_lists(&self, scope: Scope) -> BlockerLists<'_> {
        let count = match &scope {
            Scope::All => self.issues.len(),
            Scope::Ancestors(places) => places.len(),
        };
        let issue_at = |row: usize| {
            let at = match &scope {
                Scope::All => row,
                Scope::Ancestors(places) => places[row],
            };
            self.issues.get_index(at).map(|(_, issue)| issue)
        };
        let place = |to: &Target| to.id().and_then(|uid| self.issues.get_index_of(&uid));
        let done: Vec<bool> = (0..count)
            .map(|row| issue_at(row).is_some_and(|i| self.is_done(i)))
            .collect();
        let edges = |row| issue_at(row).into_iter().flat_map(|i| i.deps().keys());
        let parents = Rows::of(count, |at, row| {
            let named = edges(at).filter(|edge| edge.kind() == PARENT_CHILD);
            let global = named.filter_map(|edge| place(edge.to()));
            row.extend(global.filter_map(|p| scope.row(p)).map(small));
        });
        let direct = Rows::of(count, |at, row| {
            let from = row.len();
            let named = edges(at).filter(|edge| blocking(edge.kind()));
            let targets = named.filter_map(|edge| place(edge.to()));
            row.extend(
                targets
                    .filter(|&to| !scope.done_at(self, &done, to))
                    .map(small),
            );
            if let Some(added) = row.get_mut(from..) {
                added.sort_unstable();
            }
        });
        let (inherited, sets) = Groups::new(&done, &parents, &direct).walk();
        BlockerLists {
            state: self,
            scope,
            done,
            parents,
            direct,
            inherited,
            sets,
        }
    }
}

struct Groups<'r> {
    done: &'r [bool],
    parents: &'r Rows,
    direct: &'r Rows,
    reached: Vec<u32>,
    low: Vec<u32>,
    open: Vec<bool>,
    stack: Vec<u32>,
    next: u32,
    inherited: Vec<u32>,
    sets: Vec<Box<[u32]>>,
}

impl<'r> Groups<'r> {
    fn new(done: &'r [bool], parents: &'r Rows, direct: &'r Rows) -> Groups<'r> {
        let count = done.len();
        Groups {
            done,
            parents,
            direct,
            reached: vec![NONE; count],
            low: vec![NONE; count],
            open: vec![false; count],
            stack: Vec::new(),
            next: 0,
            inherited: vec![NONE; count],
            sets: vec![Box::new([])],
        }
    }

    fn walk(mut self) -> (Vec<u32>, Vec<Box<[u32]>>) {
        for root in 0..small(self.done.len()) {
            if !self.is_done(root) && self.number(root) == NONE {
                self.from(root);
            }
        }
        (self.inherited, self.sets)
    }

    fn is_done(&self, at: u32) -> bool {
        self.done.get(at as usize).copied().unwrap_or(true)
    }

    fn number(&self, at: u32) -> u32 {
        self.reached.get(at as usize).copied().unwrap_or(NONE)
    }

    fn least(&self, at: u32) -> u32 {
        self.low.get(at as usize).copied().unwrap_or(NONE)
    }

    fn lower(&mut self, at: u32, to: u32) {
        if let Some(low) = self.low.get_mut(at as usize) {
            *low = (*low).min(to);
        }
    }

    fn enter(&mut self, at: u32) {
        let number = self.next;
        self.next += 1;
        if let (Some(reached), Some(low), Some(open)) = (
            self.reached.get_mut(at as usize),
            self.low.get_mut(at as usize),
            self.open.get_mut(at as usize),
        ) {
            (*reached, *low, *open) = (number, number, true);
        }
        self.stack.push(at);
    }

    fn from(&mut self, root: u32) {
        let mut work: Vec<(u32, usize)> = vec![(root, 0)];
        self.enter(root);
        while let Some(&(at, next)) = work.last() {
            if let Some(parent) = self.parents.item(at, next) {
                if let Some(top) = work.last_mut() {
                    top.1 += 1;
                }
                if self.is_done(parent) {
                    continue;
                }
                if self.number(parent) == NONE {
                    self.enter(parent);
                    work.push((parent, 0));
                } else if self.open.get(parent as usize).copied().unwrap_or(false) {
                    self.lower(at, self.number(parent));
                }
                continue;
            }
            work.pop();
            if let Some(&(below, _)) = work.last() {
                self.lower(below, self.least(at));
            }
            if self.least(at) == self.number(at) {
                self.close(at);
            }
        }
    }

    fn close(&mut self, first: u32) {
        let mut members = Vec::new();
        while let Some(member) = self.stack.pop() {
            if let Some(open) = self.open.get_mut(member as usize) {
                *open = false;
            }
            members.push(member);
            if member == first {
                break;
            }
        }
        let set = self.combine(&members);
        for member in members {
            if let Some(inherited) = self.inherited.get_mut(member as usize) {
                *inherited = set;
            }
        }
    }

    fn combine(&mut self, members: &[u32]) -> u32 {
        let mut own = false;
        let mut above: Vec<u32> = Vec::new();
        for &member in members {
            own |= !self.direct.row(member).is_empty();
            for &parent in self.parents.row(member) {
                if let Some(&set) = self.inherited.get(parent as usize).filter(|s| **s != NONE) {
                    above.push(set);
                }
            }
        }
        above.sort_unstable();
        above.dedup();
        match (own, above.as_slice()) {
            (false, []) => return EMPTY,
            (false, [only]) => return *only,
            _ => {}
        }
        let set = |at: u32| {
            self.sets
                .get(at as usize)
                .map(|set| &set[..])
                .unwrap_or_default()
        };
        let mut union: Vec<u32> = Vec::new();
        for &member in members {
            union.extend_from_slice(self.direct.row(member));
        }
        for &at in &above {
            union.extend_from_slice(set(at));
        }
        union.sort_unstable();
        union.dedup();
        if let Some(&whole) = (above.iter()).find(|&&at| set(at).len() == union.len()) {
            return whole;
        }
        self.sets.push(union.into_boxed_slice());
        small(self.sets.len() - 1)
    }
}
