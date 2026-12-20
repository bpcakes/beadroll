use std::collections::{BTreeMap, BTreeSet};

use super::{BoardOp, ParsedLine, ParsedPayload, normal_content_digest, parse_board_line};
use crate::id::{EventId, ReplicaId};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Canonical,
    Archive,
}

struct PriorEvent {
    replica: ReplicaId,
    source: Source,
    digest: Option<[u8; 32]>,
    deps: Vec<EventId>,
}

/// Original foreign records in the causal past of this store's edits. An event ID
/// alone cannot identify the record an edit observed when a journal forks.
pub struct ForeignHistory {
    own: ReplicaId,
    records: BTreeMap<EventId, PriorEvent>,
    roots: BTreeSet<EventId>,
}

impl ForeignHistory {
    pub fn new(own: ReplicaId) -> Self {
        Self {
            own,
            records: BTreeMap::new(),
            roots: BTreeSet::new(),
        }
    }

    pub fn add_canonical(&mut self, data: &[u8], replica: ReplicaId) {
        self.add(data, replica, Source::Canonical);
    }

    /// Supply prior archives after all canonical segments. They can fill holes
    /// in a dependency chain, but never override the version an edit saw locally.
    pub fn add_archive(&mut self, data: &[u8], replica: ReplicaId) {
        self.add(data, replica, Source::Archive);
    }

    fn add(&mut self, data: &[u8], replica: ReplicaId, source: Source) {
        for line in data.split(|b| *b == b'\n') {
            let ParsedLine::Home(record) = parse_board_line(line, replica) else {
                continue;
            };
            if source == Source::Canonical
                && replica == self.own
                && !matches!(
                    record.payload,
                    ParsedPayload::Op {
                        op: BoardOp::ThreadOpen { .. } | BoardOp::Checkpoint,
                        ..
                    }
                )
            {
                self.roots.extend(record.deps.iter().copied());
            }
            let digest = normal_content_digest(line);
            let existing = self.records.entry(record.id).or_insert_with(|| PriorEvent {
                replica,
                source,
                digest: Some(digest),
                deps: Vec::new(),
            });
            if existing.source == source {
                if existing.digest != Some(digest) {
                    existing.digest = None;
                    if replica != self.own {
                        existing.replica = replica;
                    }
                }
                existing.deps.extend(record.deps);
            }
        }
    }

    pub fn has_missing_dependencies(&self) -> bool {
        !self.roots.is_empty()
            && self
                .records
                .values()
                .flat_map(|event| &event.deps)
                .any(|id| !self.records.contains_key(id))
    }

    pub fn into_past(mut self) -> ForeignPast {
        let mut observed = BTreeMap::new();
        while let Some(id) = self.roots.pop_first() {
            if let Some(record) = self.records.remove(&id) {
                self.roots.extend(record.deps);
                if record.replica != self.own {
                    observed.insert(id, record.digest);
                }
            }
        }
        ForeignPast(observed)
    }
}

pub struct ForeignPast(BTreeMap<EventId, Option<[u8; 32]>>);

impl ForeignPast {
    pub fn conflict(&self, data: &[u8], replica: ReplicaId) -> Option<EventId> {
        if self.0.is_empty() {
            return None;
        }
        data.split(|b| *b == b'\n').find_map(|line| {
            let ParsedLine::Home(record) = parse_board_line(line, replica) else {
                return None;
            };
            let digest = self.0.get(&record.id)?;
            (*digest != Some(normal_content_digest(line))).then_some(record.id)
        })
    }
}
