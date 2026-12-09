use std::collections::{BTreeMap, BTreeSet};

use crate::id::EventId;
use crate::work::{Work, tally};

use super::{Dangling, Issue};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AwaitedEntry {
    pub(crate) key: String,
    pub(crate) uid: EventId,
    pub(crate) number: usize,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ListedAwaited {
    pub(crate) key: String,
    pub(crate) uid: EventId,
    pub(crate) at: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Awaiting {
    entries: BTreeSet<AwaitedEntry>,
    numbers: BTreeMap<EventId, Vec<usize>>,
    unsettled: BTreeMap<EventId, BTreeSet<usize>>,
}

pub(crate) fn named(dep: &Dangling) -> &str {
    tally(Work::Waiting, 1);
    dep.depends_on_id()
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
            self.entries.insert(AwaitedEntry {
                key: named(dep).to_owned(),
                uid: issue.uid,
                number,
            });
        }
        (self.numbers).insert(issue.uid, (0..issue.dangling.len()).collect());
    }

    pub(crate) fn names(&self, key: &str) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let from = AwaitedEntry {
            key: key.to_owned(),
            uid: EventId::from_u128(0),
            number: 0,
        };
        (self.entries.range(from..).next()).is_some_and(|entry| entry.key == key)
    }

    pub(crate) fn waiting(&self, key: &str) -> Vec<EventId> {
        let from = AwaitedEntry {
            key: key.to_owned(),
            uid: EventId::from_u128(0),
            number: 0,
        };
        let waiting: Vec<EventId> = (self.entries.range(from..))
            .take_while(|entry| entry.key == key)
            .map(|entry| entry.uid)
            .collect();
        tally(Work::Waiting, waiting.len());
        waiting
    }

    pub(crate) fn arrived(&mut self, key: &str) -> Vec<(EventId, usize)> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let range = AwaitedEntry {
            key: key.to_owned(),
            uid: EventId::from_u128(0),
            number: 0,
        }..=AwaitedEntry {
            key: key.to_owned(),
            uid: EventId::from_u128(u128::MAX),
            number: usize::MAX,
        };
        let arrived: Vec<(EventId, usize)> = (self.entries.extract_if(range, |_| true))
            .map(|entry| (entry.uid, entry.number))
            .collect();
        tally(Work::Waiting, arrived.len());
        arrived
    }

    pub(crate) fn retract(&mut self, issue: &Issue, key: &str, chosen: impl Fn(&Dangling) -> bool) {
        let Awaiting {
            entries,
            numbers,
            unsettled,
        } = self;
        let range = AwaitedEntry {
            key: key.to_owned(),
            uid: issue.uid,
            number: 0,
        }..=AwaitedEntry {
            key: key.to_owned(),
            uid: issue.uid,
            number: usize::MAX,
        };
        let retracted: Vec<usize> = (entries.extract_if(range, |entry| {
            tally(Work::Waiting, 1);
            (place(numbers, entry.uid, entry.number))
                .filter(|at| !unsettled.get(&entry.uid).is_some_and(|t| t.contains(at)))
                .and_then(|at| issue.dangling.get(at))
                .is_some_and(&chosen)
        }))
        .map(|entry| entry.number)
        .collect();
        for number in retracted {
            self.take(issue, number);
        }
    }

    pub(crate) fn take<'a>(&mut self, issue: &'a Issue, number: usize) -> Option<&'a Dangling> {
        let at = place(&self.numbers, issue.uid, number)?;
        let dep = issue.dangling.get(at)?;
        if !self.unsettled.entry(issue.uid).or_default().insert(at) {
            return None;
        }
        Some(dep)
    }

    pub(crate) fn settle(&mut self, issues: &mut super::Issues) {
        for (uid, taken_slots) in std::mem::take(&mut self.unsettled) {
            let Some(issue) = issues.get_mut(&uid) else {
                continue;
            };
            tally(Work::Waiting, issue.dangling.len());
            if let Some(numbers) = self.numbers.get_mut(&uid) {
                let mut at = 0;
                numbers.retain(|_| {
                    let kept = !taken_slots.contains(&at);
                    at += 1;
                    kept
                });
                if numbers.is_empty() {
                    self.numbers.remove(&uid);
                }
            }
            let mut at = 0;
            issue.dangling.retain(|_| {
                let kept = !taken_slots.contains(&at);
                at += 1;
                kept
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn is_taken(&self, uid: EventId, at: usize) -> bool {
        self.unsettled
            .get(&uid)
            .is_some_and(|taken| taken.contains(&at))
    }

    #[cfg(test)]
    pub(crate) fn has_unsettled(&self) -> bool {
        !self.unsettled.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn listed(
        &self,
        issues: &indexmap::IndexMap<EventId, Box<Issue>>,
    ) -> Vec<ListedAwaited> {
        let mut listed: Vec<ListedAwaited> = (self.entries.iter())
            .map(|entry| {
                let at = place(&self.numbers, entry.uid, entry.number).filter(|at| {
                    if self.is_taken(entry.uid, *at) {
                        return false;
                    }
                    let dep = issues
                        .get(&entry.uid)
                        .and_then(|issue| issue.dangling.get(*at));
                    dep.map(named) == Some(entry.key.as_str())
                });
                ListedAwaited {
                    key: entry.key.clone(),
                    uid: entry.uid,
                    at,
                }
            })
            .collect();
        listed.sort();
        listed
    }

    #[cfg(test)]
    pub(crate) fn numbered(&self) -> Vec<AwaitedEntry> {
        self.entries.iter().cloned().collect()
    }
}
