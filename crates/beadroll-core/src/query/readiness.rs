use std::collections::HashSet;

use crate::event::PARENT_CHILD;
use crate::id::EventId;
use crate::state::{Issue, State, Target};

use super::blocking;

#[derive(Clone, Debug)]
pub struct Readiness<'a> {
    state: &'a State,
    held: Vec<bool>,
    reached: Vec<bool>,
}

impl Readiness<'_> {
    pub fn is_blocked(&self, issue: &Issue) -> bool {
        match self.state.issues.get_index_of(&issue.uid()) {
            Some(at) => self.held.get(at).copied().unwrap_or(false),
            None => self.state.is_blocked(issue),
        }
    }

    pub(super) fn passes_blocker_to_children(&self, issue: &Issue) -> bool {
        match self.state.issues.get_index_of(&issue.uid()) {
            Some(at) => self.reached.get(at).copied().unwrap_or(false),
            None => false,
        }
    }
}

impl State {
    pub fn readiness(&self) -> Readiness<'_> {
        let at = |uid: EventId| self.issues.get_index_of(&uid);
        let named = |to: &Target| to.id().and_then(at);
        let flag = |flags: &[bool], at: usize| flags.get(at).copied().unwrap_or(false);
        let done: Vec<bool> = self.issues().map(|issue| self.is_done(issue)).collect();
        let own: Vec<bool> = (self.issues())
            .map(|issue| {
                (issue.deps().keys()).any(|edge| {
                    blocking(edge.kind())
                        && named(edge.to()).is_some_and(|target| !flag(&done, target))
                })
            })
            .collect();
        let mut reached = vec![false; done.len()];
        let mut pending: Vec<usize> = (0..done.len())
            .filter(|&at| !flag(&done, at) && flag(&own, at))
            .collect();
        for &at in &pending {
            if let Some(mark) = reached.get_mut(at) {
                *mark = true;
            }
        }
        while let Some(at) = pending.pop() {
            let Some((uid, _)) = self.issues.get_index(at) else {
                continue;
            };
            for child in self.children(*uid) {
                let Some(child) = self.issues.get_index_of(child) else {
                    continue;
                };
                if flag(&done, child) || flag(&reached, child) {
                    continue;
                }
                if let Some(mark) = reached.get_mut(child) {
                    *mark = true;
                }
                pending.push(child);
            }
        }
        let held = (self.issues().enumerate())
            .map(|(at, issue)| {
                flag(&own, at)
                    || issue.issue_type() == "epic"
                        && (self.children(issue.uid()).iter()).any(|child| {
                            self.issues
                                .get_index_of(child)
                                .is_some_and(|child| !flag(&done, child))
                        })
                    || (issue.deps().keys()).any(|edge| {
                        edge.kind() == PARENT_CHILD
                            && named(edge.to()).is_some_and(|parent| flag(&reached, parent))
                    })
            })
            .collect();
        Readiness {
            state: self,
            held,
            reached,
        }
    }

    pub fn is_blocked(&self, issue: &Issue) -> bool {
        self.waits_for_children(issue) || self.has_blocker(issue, |target| !self.is_done(target))
    }

    pub(super) fn has_blocker(&self, issue: &Issue, active: impl Fn(&Issue) -> bool) -> bool {
        if self.holds_directly(issue, &active) {
            return true;
        }
        let mut seen = HashSet::from([issue.uid()]);
        let mut pending: Vec<&Issue> = self.parent_issues(issue).collect();
        while let Some(parent) = pending.pop() {
            if !seen.insert(parent.uid()) || !active(parent) {
                continue;
            }
            if self.holds_directly(parent, &active) {
                return true;
            }
            pending.extend(self.parent_issues(parent));
        }
        false
    }

    pub(super) fn holds_directly(&self, issue: &Issue, active: impl Fn(&Issue) -> bool) -> bool {
        issue
            .deps()
            .keys()
            .any(|edge| blocking(edge.kind()) && self.target(edge.to()).is_some_and(&active))
    }

    fn waits_for_children(&self, issue: &Issue) -> bool {
        issue.issue_type() == "epic"
            && (self.children(issue.uid()).iter())
                .any(|child| self.issue(*child).is_some_and(|child| !self.is_done(child)))
    }

    fn parent_issues<'s>(&'s self, issue: &'s Issue) -> impl Iterator<Item = &'s Issue> {
        (issue.deps().keys())
            .filter(|edge| edge.kind() == PARENT_CHILD)
            .filter_map(|edge| self.target(edge.to()))
    }
}
