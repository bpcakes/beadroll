use super::{Dependents, Detail};
use crate::query::Readiness;
use crate::state::{HydratedIssue, Issue, State};

#[derive(Clone, Debug)]
pub struct Details<'s> {
    state: &'s State,
    dependents: Dependents<'s>,
    readiness: Option<Readiness<'s>>,
}

impl Details<'_> {
    pub fn of(&self, issue: HydratedIssue<'_>) -> Detail {
        (self.state).detail_judged(issue, &self.dependents, self.readiness.as_ref())
    }
}

impl State {
    pub fn details_of<'i>(&self, issues: impl IntoIterator<Item = &'i Issue>) -> Details<'_> {
        let dependents = self.dependents_of(issues);
        let readiness = (dependents.asked() > 1).then(|| self.readiness());
        Details {
            state: self,
            dependents,
            readiness,
        }
    }
}
