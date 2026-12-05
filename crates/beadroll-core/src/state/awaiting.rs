use std::collections::{BTreeMap, BTreeSet};

use crate::id::EventId;
use crate::json::Value;
use crate::work::{Work, tally};

use super::Issue;

#[derive(Clone, Debug, Default)]
pub(crate) struct Awaiting {
    entries: BTreeSet<(String, EventId, usize)>,
    numbers: BTreeMap<EventId, Vec<usize>>,
    unsettled: Vec<EventId>,
}

pub(crate) fn named(dep: &Value) -> Option<&str> {
    tally(Work::Waiting, 1);
    dep.get("depends_on_id").and_then(Value::as_str)
}

fn taken(dep: &Value) -> bool {
    matches!(dep, Value::Null)
}

fn place(numbers: &BTreeMap<EventId, Vec<usize>>, uid: EventId, number: usize) -> Option<usize> {
    numbers.get(&uid)?.binary_search(&number).ok()
}

impl Awaiting {
    pub(crate) fn of<'a>(issues: impl Iterator<Item = &'a Issue>) -> Awaiting {
        let mut awaiting = Awaiting::default();
        for issue in issues {
            awaiting.wait(issue);
        }
        awaiting
    }

    pub(crate) fn wait(&mut self, issue: &Issue) {
        if issue.dangling.is_empty() {
            return;
        }
        for (number, dep) in issue.dangling.iter().enumerate() {
            if let Some(key) = named(dep) {
                self.entries.insert((key.to_owned(), issue.uid, number));
            }
        }
        (self.numbers).insert(issue.uid, (0..issue.dangling.len()).collect());
    }

    pub(crate) fn names(&self, key: &str) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let from = (key.to_owned(), EventId::from_u128(0), 0);
        (self.entries.range(from..).next()).is_some_and(|(named, _, _)| named == key)
    }

    pub(crate) fn waiting(&self, key: &str) -> Vec<EventId> {
        let from = (key.to_owned(), EventId::from_u128(0), 0);
        let waiting: Vec<EventId> = (self.entries.range(from..))
            .take_while(|(named, _, _)| named == key)
            .map(|(_, uid, _)| *uid)
            .collect();
        tally(Work::Waiting, waiting.len());
        waiting
    }

    pub(crate) fn arrived(&mut self, key: &str) -> Vec<(EventId, usize)> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let range = (key.to_owned(), EventId::from_u128(0), 0)
            ..=(key.to_owned(), EventId::from_u128(u128::MAX), usize::MAX);
        let arrived: Vec<(EventId, usize)> = (self.entries.extract_if(range, |_| true))
            .map(|(_, uid, number)| (uid, number))
            .collect();
        tally(Work::Waiting, arrived.len());
        arrived
    }

    pub(crate) fn retract(
        &mut self,
        issue: &mut Issue,
        key: &str,
        chosen: impl Fn(&Value) -> bool,
    ) {
        let Awaiting {
            entries, numbers, ..
        } = self;
        let range = (key.to_owned(), issue.uid, 0)..=(key.to_owned(), issue.uid, usize::MAX);
        let retracted: Vec<usize> = (entries.extract_if(range, |(_, uid, number)| {
            tally(Work::Waiting, 1);
            (place(numbers, *uid, *number))
                .and_then(|at| issue.dangling.get(at))
                .is_some_and(&chosen)
        }))
        .map(|(_, _, number)| number)
        .collect();
        for number in retracted {
            self.take(issue, number);
        }
    }

    pub(crate) fn take(&mut self, issue: &mut Issue, number: usize) -> Option<Value> {
        let at = place(&self.numbers, issue.uid, number)?;
        let slot = issue.dangling.get_mut(at).filter(|dep| !taken(dep))?;
        self.unsettled.push(issue.uid);
        Some(std::mem::replace(slot, Value::Null))
    }

    pub(crate) fn settle(&mut self, issues: &mut super::Issues) {
        let mut unsettled = std::mem::take(&mut self.unsettled);
        unsettled.sort_unstable();
        unsettled.dedup();
        for uid in unsettled {
            let Some(issue) = issues.get_mut(&uid) else {
                continue;
            };
            tally(Work::Waiting, issue.dangling.len());
            if let Some(numbers) = self.numbers.get_mut(&uid) {
                let mut at = 0;
                numbers.retain(|_| {
                    let kept = issue.dangling.get(at).is_some_and(|dep| !taken(dep));
                    at += 1;
                    kept
                });
                if numbers.is_empty() {
                    self.numbers.remove(&uid);
                }
            }
            issue.dangling.retain(|dep| !taken(dep));
        }
    }

    #[cfg(test)]
    pub(crate) fn listed(
        &self,
        issues: &indexmap::IndexMap<EventId, Box<Issue>>,
    ) -> Vec<(String, EventId, Option<usize>)> {
        let mut listed: Vec<(String, EventId, Option<usize>)> = (self.entries.iter())
            .map(|(key, uid, number)| {
                let at = place(&self.numbers, *uid, *number).filter(|at| {
                    let dep = issues.get(uid).and_then(|issue| issue.dangling.get(*at));
                    dep.and_then(named) == Some(key.as_str())
                });
                (key.clone(), *uid, at)
            })
            .collect();
        listed.sort();
        listed
    }

    #[cfg(test)]
    pub(crate) fn numbered(&self) -> Vec<(String, EventId, usize)> {
        self.entries.iter().cloned().collect()
    }
}
