use std::collections::{BTreeMap, BTreeSet};

use super::{BoardOp, ParsedLine, ParsedPayload, normal_content_digest, parse_board_line};
use crate::id::{EventId, ReplicaId};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Canonical,
    Archive,
}

type Digest = [u8; 32];

enum Variants {
    Single(Digest),
    Canonical(BTreeSet<Digest>),
    AmbiguousArchive,
}

impl Variants {
    fn include(&mut self, digest: Digest, source: Source) {
        match self {
            Self::Single(prior) if *prior != digest => {
                *self = match source {
                    Source::Canonical => Self::Canonical(BTreeSet::from([*prior, digest])),
                    Source::Archive => Self::AmbiguousArchive,
                };
            }
            Self::Canonical(digests) => {
                digests.insert(digest);
            }
            _ => {}
        }
    }

    fn accepts(&self, digest: Digest) -> bool {
        match self {
            Self::Single(prior) => *prior == digest,
            Self::Canonical(digests) => digests.contains(&digest),
            Self::AmbiguousArchive => false,
        }
    }
}

struct PriorEvent {
    replica: ReplicaId,
    source: Source,
    variants: Variants,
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
                variants: Variants::Single(digest),
                deps: Vec::new(),
            });
            if existing.source == source {
                existing.variants.include(digest, source);
                if replica != self.own {
                    existing.replica = replica;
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
                    observed.insert(id, record.variants);
                }
            }
        }
        ForeignPast(observed)
    }
}

pub struct ForeignPast(BTreeMap<EventId, Variants>);

impl ForeignPast {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn canonical_conflict(&self) -> Option<EventId> {
        self.0
            .iter()
            .find_map(|(&id, entry)| matches!(entry, Variants::Canonical(_)).then_some(id))
    }

    pub fn conflict(&self, data: &[u8], replica: ReplicaId) -> Option<EventId> {
        data.split(|b| *b == b'\n').find_map(|line| {
            let ParsedLine::Home(record) = parse_board_line(line, replica) else {
                return None;
            };
            let variants = self.0.get(&record.id)?;
            (!variants.accepts(normal_content_digest(line))).then_some(record.id)
        })
    }

    /// Dropping one distinct copy can turn a quarantined stand-in into a live target.
    pub fn displaced_variant(
        &self,
        replica: ReplicaId,
        prior: &[u8],
        replacement: &[u8],
    ) -> Option<EventId> {
        let mut removed = BTreeMap::new();
        for line in prior.split(|b| *b == b'\n') {
            if let ParsedLine::Home(record) = parse_board_line(line, replica)
                && matches!(self.0.get(&record.id), Some(Variants::Canonical(_)))
            {
                removed.insert(normal_content_digest(line), record.id);
            }
        }
        for line in replacement.split(|b| *b == b'\n') {
            if removed.is_empty() {
                break;
            }
            removed.remove(&normal_content_digest(line));
        }
        removed.into_values().next()
    }
}
