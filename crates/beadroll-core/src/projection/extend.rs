use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use indexmap::IndexMap;

use super::Projection;
use super::appended::ReadableAppended;
use crate::event::Field;
use crate::id::EventId;
use crate::journal::{Event, Parts, Rest};
use crate::op::Op;
use crate::order::position;
use crate::replay::{Batch, Contents, Names, Room, observe_one};
use crate::state::{ChainPos, EventIndex, KeySpace, Target, Texts, is_text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextAccess {
    Read,
    Change,
}

#[derive(Debug)]
pub enum Extended {
    Applied(Box<Projection>),
    Replay,
}

impl Projection {
    pub(super) fn extend_readable(
        mut self,
        records: ReadableAppended,
    ) -> Result<Extended, KeySpace> {
        if records.records().is_empty() {
            return Ok(Extended::Applied(Box::new(self)));
        }
        if !self.open {
            return Ok(Extended::Replay);
        }
        let count = records.records().len();
        let mut journal = records.into_journal();
        let settled = journal.settled_view();
        let reported: HashSet<EventId> = (self.state.integrity.iter())
            .filter_map(|entry| entry.event)
            .collect();
        if !settled.invalid().is_empty()
            || !settled.quarantined().is_empty()
            || settled.events().len() != count
            || (settled.events().keys()).any(|id| self.ids.contains(id) || reported.contains(id))
        {
            return Ok(Extended::Replay);
        }
        let Parts {
            mut events, order, ..
        } = journal.into_parts();
        let mut numbers: HashMap<EventId, ChainPos> = HashMap::new();
        for (machine, added) in &order {
            let Some(length) = self.lengths.get(machine).copied() else {
                return Ok(Extended::Replay);
            };
            for (n, id) in added.iter().enumerate() {
                numbers.insert(*id, ChainPos::from_raw(length.saturating_add(position(n))));
            }
        }
        let mut doing = Vec::with_capacity(count);
        for event in events.values_mut() {
            let what = event.take_rest();
            if let Op::Claim(claiming) = &what.op
                && claiming.takeover_of().is_some()
            {
                return Ok(Extended::Replay);
            }
            doing.push(what);
        }
        if !self.texts_in(&doing) {
            return Ok(Extended::Replay);
        }
        let Some(ordered) = self.after_all(&events) else {
            return Ok(Extended::Replay);
        };
        let mut knowledge = std::mem::take(&mut self.state.knowledge);
        let mut placed = Vec::with_capacity(events.len());
        for (id, event) in &events {
            let Some(at) = knowledge.push(event.clone(), numbers.get(id).copied()) else {
                return Ok(Extended::Replay);
            };
            placed.push(at);
        }
        let (mut room, names) = (Room::default(), Names::default());
        let mut batch = Batch::new(self.state);
        for at in ordered {
            let (Some((_, event)), Some(what), Some(&placed)) =
                (events.get_index(at), doing.get(at), placed.get(at))
            else {
                return Ok(Extended::Replay);
            };
            let causes: Vec<EventIndex> = (event.deps().iter())
                .filter_map(|dep| knowledge.events.get_index_of(dep))
                .map(EventIndex::from_index)
                .collect();
            if observe_one(
                &mut knowledge,
                placed,
                &causes,
                what,
                Contents::Unique,
                &mut room,
            )
            .is_some()
            {
                return Ok(Extended::Replay);
            }
            batch.apply(&knowledge, placed, what, None, &self.superseded, &names)?;
        }
        self.state = batch.finish_some(knowledge, &doing);
        self.advance(&events, &order);
        Ok(Extended::Applied(Box::new(self)))
    }

    fn texts_in(&mut self, doing: &[Box<Rest>]) -> bool {
        for what in doing {
            let (needs, changes) = match &what.op {
                Op::Set(fields) => {
                    let texts = fields.iter().any(|(field, _)| is_text(*field));
                    let status = fields.iter().any(|(field, _)| *field == Field::Status);
                    (texts || status, texts)
                }
                Op::Comment { .. } | Op::Delete(_) | Op::DepAdd { .. } | Op::DepRemove { .. } => {
                    (true, true)
                }
                Op::Claim(_) | Op::Release(_) | Op::Close(_) | Op::Reopen { .. } => (true, false),
                Op::Create(making) if !self.state.by_key.contains_key(&making.key) => {
                    for uid in self.state.awaiting.waiting(&making.key) {
                        if !self.texts_here(uid, TextAccess::Read) {
                            return false;
                        }
                    }
                    (false, false)
                }
                _ => (false, false),
            };
            let issue = (what.issue.as_ref()).and_then(Target::id);
            if let Some(uid) = issue.filter(|_| needs)
                && !self.texts_here(
                    uid,
                    if changes {
                        TextAccess::Change
                    } else {
                        TextAccess::Read
                    },
                )
            {
                return false;
            }
        }
        true
    }

    fn texts_here(&mut self, uid: EventId, changes: TextAccess) -> bool {
        match self.state.issues.get(&uid).map(|issue| &issue.texts) {
            None | Some(Texts::Here) => true,
            Some(Texts::There(_)) => false,
            Some(Texts::Read(_)) => {
                if changes == TextAccess::Change
                    && let Some(issue) = self.state.issues.get_mut(&uid)
                {
                    issue.texts = Texts::Here;
                }
                true
            }
        }
    }

    fn after_all(&self, events: &IndexMap<EventId, Event>) -> Option<Vec<usize>> {
        let words = self.heads.len().div_ceil(64);
        let mut past = vec![vec![0u64; words]; events.len()];
        let mut waiting = vec![0usize; events.len()];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); events.len()];
        let mut ready = BinaryHeap::new();
        for (at, (id, event)) in events.iter().enumerate() {
            for dep in event.deps() {
                if let Ok(head) = self.heads.binary_search(dep) {
                    let word = past.get_mut(at)?.get_mut(head / 64)?;
                    *word |= 1 << (head % 64);
                } else if let Some(cause) = events.get_index_of(dep) {
                    *waiting.get_mut(at)? += 1;
                    dependents.get_mut(cause)?.push(at);
                } else if !self.ids.contains(dep) || !self.state.knowledge.observed(*dep) {
                    return None;
                }
            }
            if waiting.get(at) == Some(&0) {
                ready.push(Reverse((*id, at)));
            }
        }
        let every = |seen: &[u64]| {
            (0..self.heads.len()).all(|head| {
                (seen.get(head / 64)).is_some_and(|word| word & (1 << (head % 64)) != 0)
            })
        };
        let mut ordered = Vec::with_capacity(events.len());
        while let Some(Reverse((_, at))) = ready.pop() {
            let seen = past.get(at)?.clone();
            if !every(&seen) {
                return None;
            }
            ordered.push(at);
            for &child in dependents.get(at)? {
                for (word, bits) in past.get_mut(child)?.iter_mut().zip(&seen) {
                    *word |= bits;
                }
                let left = waiting.get_mut(child)?;
                *left -= 1;
                if *left == 0 {
                    ready.push(Reverse((*events.get_index(child)?.0, child)));
                }
            }
        }
        (ordered.len() == events.len()).then_some(ordered)
    }

    fn advance(
        &mut self,
        events: &IndexMap<EventId, Event>,
        order: &IndexMap<String, Vec<EventId>>,
    ) {
        let named: HashSet<EventId> = (events.values())
            .flat_map(|event| event.deps().iter().copied())
            .collect();
        self.heads = (events.keys())
            .filter(|id| !named.contains(id))
            .copied()
            .collect();
        self.heads.sort_unstable();
        self.state.placed_heads.retain(|id| !named.contains(id));
        self.state.placed_heads.extend(self.heads.iter().copied());
        self.state.placed_heads.sort_unstable();
        self.state.placed_heads.dedup();
        self.ids.extend(events.keys().copied());
        if self.kept.is_some() {
            self.added.extend(events.keys().copied());
        }
        for (machine, added) in order {
            if let Some(length) = self.lengths.get_mut(machine) {
                *length = length.saturating_add(position(added.len()));
            }
            if let Some(&latest) = added.iter().max() {
                let last = self.lasts.entry(machine.clone()).or_insert(latest);
                *last = (*last).max(latest);
            }
            if let Some(&tail) = added.last() {
                self.tails.insert(machine.clone(), tail);
            }
        }
    }
}
