mod content;
mod event;
mod read;
mod settled;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use content::Digest;
use event::{Admitted, Shared, Source};
use indexmap::IndexMap;

use crate::event::Envelope;
use crate::id::EventId;
use crate::json::Value;
use crate::op::Op;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JournalOrder {
    Sequenced,
    Attempt,
}

pub use event::Event;
pub(crate) use event::Rest;
pub use read::{
    AttemptEnvelopes, AttemptLine, LegacyDigester, LegacyRecordKind, LegacyRecordMatch,
    attempt_envelopes, classify_attempt_line, is_retained_segment_line, read_attempt, read_segment,
};
pub use settled::SettledJournal;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub event: Option<EventId>,
    pub origin: String,
    pub problem: String,
}

impl Problem {
    fn new(event: Option<EventId>, origin: String, problem: impl Into<String>) -> Problem {
        Problem {
            event,
            origin,
            problem: problem.into(),
        }
    }
}

/// ```compile_fail,E0624
/// use beadroll_core::journal::Journal;
/// let journal = Journal::new();
/// let _ = journal.events(); // Readers require journal.settled_view().
/// ```
#[derive(Clone, Debug)]
pub struct Journal {
    events: IndexMap<EventId, Event>,
    order: IndexMap<String, Vec<EventId>>,
    quarantined: IndexMap<EventId, Vec<Event>>,
    invalid: Vec<Problem>,
    // Settlement appends its findings together. Reports can precede or follow them.
    settlement_findings: Range<usize>,
    raw: Vec<Event>,
    unplaced: HashMap<EventId, Event>,
    counter: u64,
    settled: bool,
    shared: Shared,
    last_source: Option<Arc<Source>>,
}

pub(crate) struct Parts {
    pub(crate) events: IndexMap<EventId, Event>,
    pub(crate) order: IndexMap<String, Vec<EventId>>,
    pub(crate) quarantined: HashSet<EventId>,
    pub(crate) invalid: Vec<Problem>,
}

impl Default for Journal {
    fn default() -> Journal {
        Journal::new()
    }
}

impl Journal {
    /// ```compile_fail,E0499
    /// use beadroll_core::journal::Journal;
    /// let mut journal = Journal::new();
    /// let settled = journal.settled_view();
    /// journal.add_segment(b"", "a", "segment");
    /// let _ = settled.events();
    /// ```
    pub fn settled_view(&mut self) -> SettledJournal<'_> {
        self.settle();
        SettledJournal::new(self)
    }

    pub fn settled(&self) -> Option<SettledJournal<'_>> {
        self.settled.then(|| SettledJournal::new(self))
    }

    pub fn report(&mut self, problem: Problem) {
        self.invalid.push(problem);
    }

    pub fn new() -> Journal {
        Journal {
            events: IndexMap::new(),
            order: IndexMap::new(),
            quarantined: IndexMap::new(),
            invalid: Vec::new(),
            settlement_findings: 0..0,
            raw: Vec::new(),
            unplaced: HashMap::new(),
            counter: 0,
            settled: true,
            shared: Shared::default(),
            last_source: None,
        }
    }

    pub fn legacy_digester(&self) -> LegacyDigester {
        LegacyDigester::new(self.shared.digester.clone())
    }

    pub fn add(&mut self, event: Value, replica: &str, origin: &str, journal_order: JournalOrder) {
        let digest = self.shared.digester.digest_of(&event);
        self.add_for_replay(
            Envelope::from_value(event),
            digest,
            replica,
            origin,
            journal_order,
        );
    }

    fn add_for_replay(
        &mut self,
        envelope: Envelope,
        digest: Digest,
        replica: &str,
        origin: &str,
        order: JournalOrder,
    ) {
        match Admitted::for_replay(envelope, order) {
            Ok(record) => self.add_read(record, digest, replica, origin),
            Err(problem) => self.report(Problem::new(None, origin.to_owned(), problem)),
        }
    }

    fn add_read(&mut self, record: Admitted, digest: Digest, replica: &str, origin: &str) {
        self.counter += 1;
        let source = self.source(replica, origin, record.order);
        let record = Event::read(record, digest, &source, self.counter, &mut self.shared);
        let id = record.id();
        let first = !self.events.contains_key(&id) && !self.unplaced.contains_key(&id);
        let fresh = first && record.own();
        self.raw.push(record.clone());
        if self.settled && fresh {
            self.install(record);
        } else {
            self.settled = false;
        }
    }

    fn source(&mut self, replica: &str, origin: &str, order: JournalOrder) -> Arc<Source> {
        if let Some(last) = &self.last_source
            && *last.replica == *replica
            && *last.origin == *origin
            && last.order == order
        {
            return Arc::clone(last);
        }
        let source = Arc::new(Source {
            replica: self.shared.text(replica),
            origin: self.shared.text(origin),
            order,
        });
        self.last_source = Some(Arc::clone(&source));
        source
    }

    fn install(&mut self, event: Event) {
        let id = event.id();
        let source = Arc::clone(event.source());
        if source.order == JournalOrder::Sequenced {
            match self.order.get_mut(&*source.replica) {
                Some(ids) => ids.push(id),
                None => {
                    self.order.insert(source.replica.to_string(), vec![id]);
                }
            }
        }
        self.events.insert(id, event);
    }

    pub fn settle(&mut self) {
        if self.settled {
            return;
        }
        self.events.clear();
        self.order.clear();
        self.quarantined.clear();
        self.unplaced.clear();
        self.invalid.drain(self.settlement_findings.clone());
        let first_finding = self.invalid.len();
        let raw = std::mem::take(&mut self.raw);
        let mut by_id: IndexMap<EventId, Vec<&Event>> = IndexMap::new();
        for record in &raw {
            by_id.entry(record.id()).or_default().push(record);
        }
        struct Placed<'a> {
            records: &'a [&'a Event],
            own: bool,
            placement: &'a Event,
        }
        let mut placed: Vec<Placed<'_>> = Vec::new();
        for records in by_id.values() {
            let own = records.iter().find(|record| record.own()).copied();
            let placement = own.or_else(|| records.first().copied());
            if let Some(placement) = placement {
                placed.push(Placed {
                    records: records.as_slice(),
                    own: own.is_some(),
                    placement,
                });
            }
        }
        placed.sort_by_key(|entry| entry.placement.counter());
        for Placed {
            records,
            own,
            placement,
        } in placed
        {
            let id = placement.id();
            let mut distinct: Vec<&Event> = Vec::new();
            for record in records {
                if !distinct.iter().any(|seen| seen.digest() == record.digest()) {
                    distinct.push(record);
                }
            }
            let origin = &placement.source().origin;
            if distinct.len() > 1 {
                self.quarantined
                    .insert(id, distinct.into_iter().cloned().collect());
                let trusted = if own {
                    placement.deps().into()
                } else {
                    Box::default()
                };
                let issue = placement.issue().cloned();
                let stand_in = Event::stand_in(placement, Op::Quarantined, trusted, issue);
                self.install(stand_in);
                continue;
            }
            if let Some(problem) = placement.problem() {
                self.invalid
                    .push(Problem::new(Some(id), origin.to_string(), problem));
                let stand_in =
                    Event::stand_in(placement, Op::Invalid, placement.deps().into(), None);
                self.install(stand_in);
                continue;
            }
            if !own {
                let writer = placement.replica();
                let replica = &placement.source().replica;
                let problem = format!(
                    "written by machine {writer} but found only in machine {replica}'s journal"
                );
                self.invalid
                    .push(Problem::new(Some(id), origin.to_string(), problem));
                self.unplaced.insert(id, placement.clone());
                continue;
            }
            self.install(placement.clone());
        }
        drop(by_id);
        self.raw = raw;
        self.settlement_findings = first_finding..self.invalid.len();
        self.settled = true;
    }

    pub(crate) fn into_parts(mut self) -> Parts {
        self.settle();
        Parts {
            events: self.events,
            order: self.order,
            quarantined: self.quarantined.into_keys().collect(),
            invalid: self.invalid,
        }
    }

    pub fn causal_past_of(mut self, target: EventId) -> Option<Journal> {
        #[derive(Clone, Copy)]
        enum Visit {
            Visiting,
            Done,
        }

        let keep = {
            let settled = self.settled_view();
            let mut state = HashMap::new();
            state.insert(target, Visit::Visiting);
            let mut stack: Vec<(EventId, Visit)> = crate::order::effective_deps(settled, target)?
                .into_iter()
                .map(|id| (id, Visit::Visiting))
                .collect();
            while let Some((id, phase)) = stack.pop() {
                match phase {
                    Visit::Visiting => match state.get(&id).copied() {
                        Some(Visit::Visiting) => return None,
                        Some(Visit::Done) => continue,
                        None => {
                            state.insert(id, Visit::Visiting);
                            stack.push((id, Visit::Done));
                            for dep in crate::order::effective_deps(settled, id)? {
                                stack.push((dep, Visit::Visiting));
                            }
                        }
                    },
                    Visit::Done => {
                        state.insert(id, Visit::Done);
                    }
                }
            }
            state.remove(&target);
            state
        };
        self.events.retain(|id, _| keep.contains_key(id));
        for chain in self.order.values_mut() {
            chain.retain(|id| keep.contains_key(id));
        }
        self.order.retain(|_, chain| !chain.is_empty());
        self.quarantined.retain(|id, _| keep.contains_key(id));
        self.unplaced.retain(|id, _| keep.contains_key(id));
        self.retain_problems(|entry| entry.event.is_some_and(|id| keep.contains_key(&id)));
        self.raw.retain(|event| keep.contains_key(&event.id()));
        Some(self)
    }

    fn retain_problems(&mut self, keep: impl Fn(&Problem) -> bool) {
        let retained = |range: Range<usize>| self.invalid[range].iter().filter(|p| keep(p)).count();
        let start = retained(0..self.settlement_findings.start);
        let len = retained(self.settlement_findings.clone());
        self.settlement_findings = start..start + len;
        self.invalid.retain(keep);
    }

    #[cfg(test)]
    pub(crate) fn heads(&mut self) -> Vec<EventId> {
        self.settle();
        self.frontier()
    }

    pub(crate) fn frontier(&self) -> Vec<EventId> {
        let mut referenced = vec![false; self.events.len()];
        for event in self.events.values() {
            for at in event
                .deps()
                .iter()
                .filter_map(|dep| self.events.get_index_of(dep))
            {
                if let Some(flag) = referenced.get_mut(at) {
                    *flag = true;
                }
            }
        }
        let mut heads: Vec<EventId> = (self.events.keys().zip(referenced))
            .filter(|(_, referenced)| !referenced)
            .map(|(id, _)| *id)
            .collect();
        heads.sort_unstable();
        heads
    }

    pub(crate) fn events(&self) -> &IndexMap<EventId, Event> {
        &self.events
    }

    pub(crate) fn event(&self, id: EventId) -> Option<&Event> {
        self.events.get(&id)
    }

    pub(crate) fn order(&self) -> &IndexMap<String, Vec<EventId>> {
        &self.order
    }

    pub(crate) fn quarantined(&self) -> &IndexMap<EventId, Vec<Event>> {
        &self.quarantined
    }

    pub(crate) fn raw(&self) -> &[Event] {
        &self.raw
    }

    #[cfg(test)]
    pub(crate) fn is_settled(&self) -> bool {
        self.settled
    }
}

#[cfg(test)]
pub(crate) fn canonical(event: &Value) -> String {
    crate::json::write(event, crate::json::Format::CANONICAL)
        .unwrap_or_else(|_| format!("{event:?}"))
}
