use std::collections::{HashMap, HashSet, VecDeque};

use beadroll_core::id::EventId;
use beadroll_core::state::State;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    Active,
    Done,
}

#[derive(Clone, Copy)]
enum DagDecomp {
    Pure(usize, usize),
    Join {
        local_done: usize,
        local_total: usize,
        target: EventId,
    },
    Complex,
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
        let mut decomp: HashMap<EventId, DagDecomp> = HashMap::with_capacity(post_order.len());
        let mut exact: HashMap<EventId, (usize, usize)> = HashMap::with_capacity(post_order.len());
        for &node in post_order {
            let entry = self.classify_dag_node(node, &decomp, in_seen);
            decomp.insert(node, entry);
            self.resolve_dag_entry(node, entry, &mut exact);
        }
        if in_seen.get(&start).copied().unwrap_or(0) != 0 || exact.contains_key(&start) {
            return;
        }
        exact.insert(start, start_counts);
        let (mut cur, mut cur_done, mut cur_total) = (start, start_counts.0, start_counts.1);
        let mut deduced = false;
        while let Some(&DagDecomp::Join {
            local_done,
            local_total,
            target,
        }) = decomp.get(&cur)
        {
            if exact.contains_key(&target) {
                break;
            }
            let target_done = self.done_flag(target);
            cur_done = cur_done.saturating_sub(local_done + target_done);
            cur_total = cur_total.saturating_sub(local_total + 1);
            exact.insert(target, (cur_done, cur_total));
            if !self.st.children(target).is_empty() {
                self.memo.insert(target, (cur_done, cur_total));
            }
            deduced = true;
            cur = target;
        }
        if deduced {
            for &node in post_order {
                if !exact.contains_key(&node)
                    && let Some(&entry) = decomp.get(&node)
                {
                    self.resolve_dag_entry(node, entry, &mut exact);
                }
            }
        }
    }

    fn done_flag(&self, uid: EventId) -> usize {
        usize::from(self.st.issue(uid).is_some_and(|i| self.st.is_done(i)))
    }

    fn classify_dag_node(
        &self,
        node: EventId,
        decomp: &HashMap<EventId, DagDecomp>,
        in_seen: &HashMap<EventId, usize>,
    ) -> DagDecomp {
        let children = self.st.children(node);
        if children.is_empty() {
            return DagDecomp::Pure(0, 0);
        }
        if let [only] = children {
            let only_done = self.done_flag(*only);
            if in_seen.get(only).copied() == Some(1) {
                return match decomp.get(only).copied().unwrap_or(DagDecomp::Complex) {
                    DagDecomp::Pure(d, t) => DagDecomp::Pure(only_done + d, 1 + t),
                    DagDecomp::Join {
                        local_done,
                        local_total,
                        target,
                    } => DagDecomp::Join {
                        local_done: only_done + local_done,
                        local_total: 1 + local_total,
                        target,
                    },
                    DagDecomp::Complex => DagDecomp::Join {
                        local_done: 0,
                        local_total: 0,
                        target: *only,
                    },
                };
            }
            return DagDecomp::Join {
                local_done: 0,
                local_total: 0,
                target: *only,
            };
        }
        let mut local_done = 0usize;
        let mut local_total = 0usize;
        let mut join_target: Option<EventId> = None;
        for &child in children {
            if in_seen.get(&child).copied() == Some(1) {
                let child_done = self.done_flag(child);
                match decomp.get(&child).copied().unwrap_or(DagDecomp::Complex) {
                    DagDecomp::Pure(d, t) => {
                        local_done += child_done + d;
                        local_total += 1 + t;
                    }
                    DagDecomp::Join {
                        local_done: cd,
                        local_total: ct,
                        target,
                    } => {
                        if join_target.is_none_or(|t| t == target) {
                            join_target = Some(target);
                            local_done += child_done + cd;
                            local_total += 1 + ct;
                        } else {
                            return DagDecomp::Complex;
                        }
                    }
                    DagDecomp::Complex => {
                        if join_target.is_none_or(|t| t == child) {
                            join_target = Some(child);
                        } else {
                            return DagDecomp::Complex;
                        }
                    }
                }
            } else if join_target.is_none_or(|t| t == child) {
                join_target = Some(child);
            } else {
                return DagDecomp::Complex;
            }
        }
        match join_target {
            Some(target) => DagDecomp::Join {
                local_done,
                local_total,
                target,
            },
            None => DagDecomp::Pure(local_done, local_total),
        }
    }

    fn resolve_dag_entry(
        &mut self,
        node: EventId,
        entry: DagDecomp,
        exact: &mut HashMap<EventId, (usize, usize)>,
    ) {
        let resolved = match entry {
            DagDecomp::Pure(d, t) => Some((d, t)),
            DagDecomp::Join {
                local_done,
                local_total,
                target,
            } => exact
                .get(&target)
                .copied()
                .or_else(|| self.memo.get(&target).copied())
                .map(|(td, tt)| {
                    (
                        local_done + self.done_flag(target) + td,
                        local_total + 1 + tt,
                    )
                }),
            DagDecomp::Complex => None,
        };
        if let Some(counts) = resolved {
            exact.insert(node, counts);
            if !self.st.children(node).is_empty() {
                self.memo.insert(node, counts);
            }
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
