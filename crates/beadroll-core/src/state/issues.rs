use std::ops::Deref;

use indexmap::IndexMap;

use super::issue::Issue;
use super::texts::Texts;
use crate::id::EventId;
#[cfg(test)]
use crate::projection::tests::HistoryKind;

#[derive(Clone, Debug, Default)]
pub(crate) struct Issues {
    map: IndexMap<EventId, Box<Issue>>,
    read: usize,
    marks: Vec<u64>,
}

impl Deref for Issues {
    type Target = IndexMap<EventId, Box<Issue>>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl Issues {
    fn mark(&mut self, at: usize) {
        if let Some(word) = self.marks.get_mut(at / 64) {
            *word |= 1 << (at % 64);
        }
    }

    pub(crate) fn get_mut(&mut self, uid: &EventId) -> Option<&mut Issue> {
        let (at, _, issue) = self.map.get_full_mut(uid)?;
        if let Some(word) = self.marks.get_mut(at / 64) {
            *word |= 1 << (at % 64);
        }
        Some(issue)
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut Issue> {
        self.marks.fill(u64::MAX);
        self.map.values_mut().map(|issue| &mut **issue)
    }

    pub(crate) fn reserve(&mut self, n: usize) {
        self.map.reserve_exact(n);
    }

    pub(crate) fn insert(&mut self, uid: EventId, issue: Box<Issue>) {
        let (at, _) = self.map.insert_full(uid, issue);
        self.mark(at);
    }

    pub(crate) fn read_in(&mut self, uid: &EventId) -> Option<&mut Issue> {
        self.map.get_mut(uid).map(|issue| &mut **issue)
    }

    pub(crate) fn relabel(&mut self, uid: &EventId) {
        if let Some(issue) = self.map.get_mut(uid) {
            issue.relabel();
        }
    }

    pub(crate) fn relabel_all(&mut self) {
        for issue in self.map.values_mut() {
            issue.relabel();
        }
    }

    pub(crate) fn hold_as_read(&mut self) {
        self.read = self.map.len();
        self.marks = vec![0; self.read.div_ceil(64)];
    }

    pub(crate) fn changed(&self, at: usize) -> bool {
        let marked = (self.marks.get(at / 64)).is_none_or(|word| word & (1 << (at % 64)) != 0);
        at >= self.read
            || marked
            || (self.map.get_index(at)).is_some_and(|(_, issue)| matches!(issue.texts, Texts::Here))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::projection::tests::history;
    use crate::replay::replay;

    fn read_back() -> Issues {
        let journal = crate::projection::journal_of(history(3, 30, HistoryKind::Valid));
        let mut issues = replay(journal).unwrap().issues;
        for issue in issues.values_mut() {
            issue.texts = Texts::Read(crate::state::TextPlace {
                at: 0,
                len: 0,
                sum: crate::state::ContentSum::ZERO,
            });
        }
        issues.hold_as_read();
        issues
    }

    fn marked(issues: &Issues) -> Vec<usize> {
        (0..issues.len()).filter(|at| issues.changed(*at)).collect()
    }

    #[test]
    fn what_changes_an_issue_marks_it_and_nothing_else_does() {
        let mut issues = read_back();
        let count = issues.len();
        assert!(count > 20, "{count} issues");
        assert_eq!(marked(&issues), [] as [usize; 0]);
        let uid = |issues: &Issues, at: usize| *issues.get_index(at).unwrap().0;
        let third = uid(&issues, 3);
        issues.get_mut(&third).unwrap();
        assert_eq!(marked(&issues), [3]);
        let fifth = uid(&issues, 5);
        issues.read_in(&fifth).unwrap();
        issues.relabel(&fifth);
        issues.relabel_all();
        assert_eq!(marked(&issues), [3]);
        issues.read_in(&fifth).unwrap().texts = Texts::Here;
        assert_eq!(marked(&issues), [3, 5]);
        let seventh = uid(&issues, 7);
        let again = issues.get(&seventh).unwrap().clone();
        issues.insert(seventh, again);
        assert_eq!(issues.len(), count);
        assert_eq!(uid(&issues, 7), seventh);
        assert_eq!(marked(&issues), [3, 5, 7]);
        let mut new = issues.get(&seventh).unwrap().clone();
        new.uid = EventId::from_u128(1);
        issues.insert(new.uid, new);
        assert_eq!(marked(&issues), [3, 5, 7, count]);
        issues.values_mut().for_each(drop);
        assert_eq!(marked(&issues), (0..=count).collect::<Vec<_>>());
        issues.hold_as_read();
        let none: Vec<usize> = (0..=count).filter(|at| issues.changed(*at)).collect();
        assert_eq!(none, [5]);
    }

    #[test]
    fn a_state_replay_made_has_every_issue_changed() {
        let journal = crate::projection::journal_of(history(3, 10, HistoryKind::Valid));
        let issues = replay(journal).unwrap().issues;
        assert!(!issues.is_empty());
        assert!((0..issues.len()).all(|at| issues.changed(at)));
    }
}
