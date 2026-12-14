use std::collections::HashMap;

use crate::id::EventId;
use crate::state::{Issue, State, Target};

#[derive(Clone, Debug)]
pub struct Dependents<'s> {
    state: &'s State,
    asked: HashMap<EventId, usize>,
    found: Vec<Vec<(&'s Issue, &'s str)>>,
}

impl<'s> Dependents<'s> {
    pub fn of(&self, issue: &Issue) -> Option<&[(&'s Issue, &'s str)]> {
        let at = *self.asked.get(&issue.uid())?;
        self.found.get(at).map(Vec::as_slice)
    }

    pub(crate) fn found_in(&self, state: &State) -> bool {
        std::ptr::eq(self.state, state)
    }

    pub(crate) fn asked(&self) -> usize {
        self.asked.len()
    }
}

impl State {
    pub fn dependents_of<'i>(&self, issues: impl IntoIterator<Item = &'i Issue>) -> Dependents<'_> {
        let mut asked: HashMap<EventId, usize> = HashMap::new();
        for issue in issues {
            let next = asked.len();
            asked.entry(issue.uid()).or_insert(next);
        }
        let mut found: Vec<Vec<(&Issue, &str)>> = vec![Vec::new(); asked.len()];
        if asked.is_empty() {
            return Dependents {
                state: self,
                asked,
                found,
            };
        }
        let only = match asked.len() {
            1 => asked.keys().next().copied(),
            _ => None,
        };
        let place = |to: &Target| {
            let to = to.id()?;
            match only {
                Some(uid) => (to == uid).then_some(0),
                None => asked.get(&to).copied(),
            }
        };
        let mut edges: Vec<(usize, &str)> = Vec::new();
        for other in self.issues() {
            edges.clear();
            let named = (other.deps().keys())
                .filter_map(|edge| place(edge.to()).map(|at| (at, edge.kind())));
            edges.extend(named);
            edges.sort_unstable();
            for &(at, kind) in &edges {
                if let Some(listed) = found.get_mut(at) {
                    listed.push((other, kind));
                }
            }
        }
        Dependents {
            state: self,
            asked,
            found,
        }
    }
}
