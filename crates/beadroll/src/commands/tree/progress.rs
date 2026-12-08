use std::collections::{HashMap, HashSet, VecDeque};

use beadroll_core::id::EventId;
use beadroll_core::state::State;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    Active,
    Done,
}

pub(super) struct ProgressCache<'a> {
    st: &'a State,
    memo: HashMap<EventId, (usize, usize)>,
}

impl<'a> ProgressCache<'a> {
    pub(super) fn new(st: &'a State) -> ProgressCache<'a> {
        ProgressCache {
            st,
            memo: HashMap::new(),
        }
    }

    pub(super) fn of(&mut self, uid: EventId) -> (usize, usize) {
        if self.st.children(uid).is_empty() {
            return (0, 0);
        }
        if let Some(&cached) = self.memo.get(&uid) {
            return cached;
        }
        if let Some(reused) = self.reuse_sole_spine(uid) {
            return reused;
        }
        self.compute(uid)
    }

    fn reuse_sole_spine(&mut self, uid: EventId) -> Option<(usize, usize)> {
        let mut spine: Vec<(EventId, EventId)> = Vec::new();
        let mut seen: HashSet<EventId> = HashSet::from([uid]);
        let mut cur = uid;
        while let [child] = self.st.children(cur) {
            if let Some(&(mut done, mut total)) = self.memo.get(child) {
                spine.push((cur, *child));
                for (parent, next) in spine.into_iter().rev() {
                    let next_done =
                        usize::from(self.st.issue(next).is_some_and(|i| self.st.is_done(i)));
                    done += next_done;
                    total += 1;
                    self.memo.insert(parent, (done, total));
                }
                return Some((done, total));
            }
            if !seen.insert(*child) {
                break;
            }
            spine.push((cur, *child));
            cur = *child;
        }
        None
    }

    fn compute(&mut self, uid: EventId) -> (usize, usize) {
        let mut visit: HashMap<EventId, Visit> = HashMap::from([(uid, Visit::Active)]);
        let mut in_seen: HashMap<EventId, usize> = HashMap::new();
        let mut post_order: Vec<EventId> = Vec::new();
        let mut has_revisit = false;
        let mut has_cycle = false;
        let mut stack = vec![(uid, 0usize)];
        while let Some((node, next)) = stack.last_mut() {
            let cur = *node;
            if let Some(&child) = self.st.children(cur).get(*next) {
                *next += 1;
                *in_seen.entry(child).or_insert(0) += 1;
                match visit.get(&child).copied() {
                    None => {
                        visit.insert(child, Visit::Active);
                        stack.push((child, 0));
                    }
                    Some(Visit::Active) => {
                        has_revisit = true;
                        has_cycle = true;
                    }
                    Some(Visit::Done) => has_revisit = true,
                }
            } else {
                visit.insert(cur, Visit::Done);
                post_order.push(cur);
                stack.pop();
            }
        }
        if !has_revisit {
            let mut local: HashMap<EventId, (usize, usize)> =
                HashMap::with_capacity(post_order.len());
            for node in post_order {
                let counts = self.sum_children(node, &local);
                local.insert(node, counts);
            }
            let answer = local.get(&uid).copied().unwrap_or((0, 0));
            self.memo.extend(local);
            return answer;
        }
        visit.remove(&uid);
        let done = visit
            .keys()
            .filter(|&&d| self.st.issue(d).is_some_and(|i| self.st.is_done(i)))
            .count();
        let answer = (done, visit.len());
        self.memo.insert(uid, answer);
        if !has_cycle {
            self.memoize_dag_reusable(uid, answer, &post_order, &in_seen);
        } else {
            self.memoize_cycle_scc(uid, answer, &post_order, &in_seen);
            self.memoize_leading_chain(uid, answer, &in_seen);
        }
        answer
    }

    fn memoize_dag_reusable(
        &mut self,
        start: EventId,
        start_counts: (usize, usize),
        post_order: &[EventId],
        in_seen: &HashMap<EventId, usize>,
    ) {
        let mut pure: HashMap<EventId, (usize, usize)> = HashMap::new();
        for &node in post_order {
            let children = self.st.children(node);
            if children
                .iter()
                .all(|c| in_seen.get(c).copied() == Some(1) && pure.contains_key(c))
            {
                let counts = self.sum_children(node, &pure);
                pure.insert(node, counts);
                if !children.is_empty() {
                    self.memo.insert(node, counts);
                }
            }
        }
        if in_seen.get(&start).copied().unwrap_or(0) != 0 {
            return;
        }
        let (mut cur, mut cur_done, mut cur_total) = (start, start_counts.0, start_counts.1);
        loop {
            let mut heavy: Option<EventId> = None;
            let mut side_done = 0usize;
            let mut side_total = 0usize;
            let mut reusable = true;
            for &child in self.st.children(cur) {
                if in_seen.get(&child).copied() != Some(1) {
                    reusable = false;
                    break;
                }
                if let Some(&(cd, ct)) = pure.get(&child) {
                    let child_done =
                        usize::from(self.st.issue(child).is_some_and(|i| self.st.is_done(i)));
                    side_done += child_done + cd;
                    side_total += 1 + ct;
                } else if heavy.is_none() {
                    heavy = Some(child);
                } else {
                    reusable = false;
                    break;
                }
            }
            let Some(next) = heavy.filter(|_| reusable) else {
                break;
            };
            let next_done_self =
                usize::from(self.st.issue(next).is_some_and(|i| self.st.is_done(i)));
            cur_done = cur_done.saturating_sub(side_done + next_done_self);
            cur_total = cur_total.saturating_sub(side_total + 1);
            if self.memo.insert(next, (cur_done, cur_total)).is_some() {
                break;
            }
            cur = next;
        }
    }

    fn memoize_cycle_scc(
        &mut self,
        start: EventId,
        start_counts: (usize, usize),
        post_order: &[EventId],
        in_seen: &HashMap<EventId, usize>,
    ) {
        if in_seen.get(&start).copied().unwrap_or(0) == 0 {
            return;
        }
        let start_done = usize::from(self.st.issue(start).is_some_and(|i| self.st.is_done(i)));
        let all_done = start_counts.0 + start_done;
        let all_total = start_counts.1 + 1;
        let mut rev: HashMap<EventId, Vec<EventId>> = HashMap::with_capacity(post_order.len());
        for &node in post_order {
            for &child in self.st.children(node) {
                rev.entry(child).or_default().push(node);
            }
        }
        let mut scc = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            if let Some(parents) = rev.get(&cur) {
                for &parent in parents {
                    if scc.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        for member in scc {
            let member_done =
                usize::from(self.st.issue(member).is_some_and(|i| self.st.is_done(i)));
            self.memo.insert(
                member,
                (
                    all_done.saturating_sub(member_done),
                    all_total.saturating_sub(1),
                ),
            );
        }
    }

    fn memoize_leading_chain(
        &mut self,
        start: EventId,
        start_counts: (usize, usize),
        in_seen: &HashMap<EventId, usize>,
    ) {
        if in_seen.get(&start).copied().unwrap_or(0) != 0 {
            return;
        }
        let (mut cur, mut cur_done, mut cur_total) = (start, start_counts.0, start_counts.1);
        while let [child] = self.st.children(cur) {
            if in_seen.get(child).copied() != Some(1) {
                break;
            }
            let child_done = usize::from(self.st.issue(*child).is_some_and(|i| self.st.is_done(i)));
            cur_done = cur_done.saturating_sub(child_done);
            cur_total = cur_total.saturating_sub(1);
            if self.memo.insert(*child, (cur_done, cur_total)).is_some() {
                break;
            }
            cur = *child;
        }
    }

    fn sum_children(
        &self,
        node: EventId,
        local: &HashMap<EventId, (usize, usize)>,
    ) -> (usize, usize) {
        let mut done = 0usize;
        let mut total = 0usize;
        for &child in self.st.children(node) {
            let (cd, ct) = local.get(&child).copied().unwrap_or((0, 0));
            let child_done = usize::from(self.st.issue(child).is_some_and(|i| self.st.is_done(i)));
            done += child_done + cd;
            total += 1 + ct;
        }
        (done, total)
    }
}
