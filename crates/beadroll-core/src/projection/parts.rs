use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use super::codec::{Reader, Table, Tabled, TabledWriter, Unreadable, Writer};
use super::state_codec::{Records, read_state, write_state};
use super::text_codec::write_texts;
use super::{Encoded, Projection, names, retained, sum};
use crate::id::EventId;
use crate::order::position;
use crate::state::{Knowledge, State, TextPlace, Texts};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compaction {
    Keep,
    Compact,
}

pub(crate) struct Kept {
    state: Vec<u8>,
    index: Vec<u8>,
    issues: Vec<u32>,
    keys: (Range<usize>, usize),
    pub(super) state_table: Table,
    pub(super) fresh: usize,
    pub(super) index_table: Table,
    events: (Range<usize>, usize),
    places: Range<usize>,
    clocks: Range<usize>,
    sets: (Range<usize>, usize),
    positions: (Range<usize>, usize),
    ids: (Range<usize>, usize),
}

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Kept {{ state: {} bytes, index: {} bytes, {} issues, {} events }}",
            self.state.len(),
            self.index.len(),
            self.issues.len().saturating_sub(1),
            self.events.1
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Copying {
    Unchanged,
    #[cfg(test)]
    Nothing,
}

pub(super) const TABLE_SLACK: usize = 64;

const SPARE: usize = 64;

impl Projection {
    pub fn encode(&self, texts_at: u64) -> (Encoded, Vec<(EventId, TextPlace)>) {
        self.encode_with(
            texts_at,
            if self.compaction_due() {
                Compaction::Compact
            } else {
                Compaction::Keep
            },
        )
    }

    pub(crate) fn encode_with(
        &self,
        texts_at: u64,
        compaction: Compaction,
    ) -> (Encoded, Vec<(EventId, TextPlace)>) {
        self.encode_copying(texts_at, compaction, Copying::Unchanged)
    }

    pub(crate) fn encode_copying(
        &self,
        texts_at: u64,
        compact: Compaction,
        copying: Copying,
    ) -> (Encoded, Vec<(EventId, TextPlace)>) {
        let (mut texts, mut places) = (Vec::new(), Vec::new());
        for issue in self.state.issues.values() {
            if matches!(issue.texts, Texts::Here) {
                let bytes = write_texts(issue);
                places.push((
                    issue.uid,
                    TextPlace {
                        at: texts_at.saturating_add(texts.len() as u64),
                        len: position(bytes.len()),
                        sum: sum(&bytes),
                    },
                ));
                texts.extend_from_slice(&bytes);
            }
        }
        let given: HashMap<EventId, TextPlace> = places.iter().copied().collect();
        let kept = self.kept.as_deref();
        let state = match kept {
            Some(kept) => {
                let records = (copying == Copying::Unchanged).then_some(Records {
                    bytes: &kept.state,
                    starts: &kept.issues,
                    keys: (
                        kept.state.get(kept.keys.0.clone()).unwrap_or_default(),
                        kept.keys.1,
                    ),
                });
                let (bytes, entries) = self.state_part(&given, kept.state_table.clone(), records);
                let fresh = kept.fresh;
                if entries > fresh + fresh / 8 + TABLE_SLACK {
                    self.state_part(&given, Table::default(), None).0
                } else {
                    bytes
                }
            }
            None => self.state_part(&given, Table::default(), None).0,
        };
        let index = match kept {
            Some(kept) if compact == Compaction::Keep => {
                let knowledge = &self.state.knowledge;
                self.index_part(knowledge, self.compacted, Some(kept), copying)
            }
            _ => {
                let cut;
                let knowledge = if compact == Compaction::Compact {
                    let kept = retained(&self.state, &self.heads, &self.tails);
                    cut = self.state.knowledge.kept(&kept);
                    &cut
                } else {
                    &self.state.knowledge
                };
                let compacted = if compact == Compaction::Compact {
                    knowledge.events.len()
                } else {
                    self.compacted
                };
                self.index_part(knowledge, compacted, None, copying)
            }
        };
        let encoded = Encoded {
            state,
            index,
            texts,
        };
        (encoded, places)
    }

    fn state_part(
        &self,
        given: &HashMap<EventId, TextPlace>,
        table: Table,
        records: Option<Records<'_>>,
    ) -> (Vec<u8>, usize) {
        let anew = table == Table::default();
        let capacity = records.map_or(0, |records| {
            records.bytes.len() + records.bytes.len() / SPARE
        });
        let mut w = TabledWriter::new(table, capacity);
        write_state(w.records(), &self.state, given, records);
        let (mut after, table) = w.write_table();
        let entries = table.names.len() + table.values.len();
        let fresh = match self.kept.as_deref() {
            Some(kept) if !anew => kept.fresh,
            _ => entries,
        };
        after.number(fresh as u64);
        (after.finish(), entries)
    }

    fn index_part(
        &self,
        knowledge: &Knowledge,
        compacted: usize,
        kept: Option<&Kept>,
        copying: Copying,
    ) -> Vec<u8> {
        let table = kept.map_or_else(Table::default, |kept| kept.index_table.clone());
        let copied = kept.filter(|kept| {
            copying == Copying::Unchanged
                && knowledge.events.len() >= kept.events.1
                && knowledge.arena().0 >= kept.sets.1
                && knowledge.arena().1 >= kept.positions.1
        });
        let capacity = kept.map_or(0, |kept| kept.index.len() + kept.index.len() / SPARE);
        let mut tabled = TabledWriter::new(table, capacity);
        let w = tabled.records();
        w.count(knowledge.events.len());
        let stored = |range: &Range<usize>| copied.and_then(|kept| kept.index.get(range.clone()));
        let from = copied.map_or(0, |kept| kept.events.1);
        w.copy(copied.map_or(&[][..], |kept| stored(&kept.events.0).unwrap_or_default()));
        knowledge.write_records(w, from);
        w.copy(copied.map_or(&[][..], |kept| stored(&kept.places).unwrap_or_default()));
        knowledge.write_places(w, from);
        w.copy(copied.map_or(&[][..], |kept| stored(&kept.clocks).unwrap_or_default()));
        knowledge.write_clocks(w, from);
        knowledge.write_chains(w);
        w.count(compacted);
        w.ids(self.heads.iter());
        match copied.filter(|kept| self.ids.len() == kept.ids.1 + self.added.len()) {
            Some(kept) => self.merged_ids(w, kept),
            None => w.ids(self.ids.iter()),
        }
        write_by_machine(w, &self.lengths, |w, n| w.number(u64::from(n)));
        write_by_machine(w, &self.lasts, Writer::id);
        write_by_machine(w, &self.tails, Writer::id);
        let mut superseded: Vec<EventId> = self.superseded.iter().copied().collect();
        superseded.sort_unstable();
        w.ids(superseded.iter());
        w.byte(u8::from(self.open));
        let (mut after, _) = tabled.write_table();
        let arena = copied.map(|kept| crate::state::Arena {
            counts: (kept.sets.1, kept.positions.1),
            sets: kept.index.get(kept.sets.0.clone()).unwrap_or_default(),
            positions: kept.index.get(kept.positions.0.clone()).unwrap_or_default(),
        });
        knowledge.write_arena(&mut after, arena);
        after.finish()
    }

    fn merged_ids(&self, w: &mut Writer, kept: &Kept) {
        let stored = kept.index.get(kept.ids.0.clone()).unwrap_or_default();
        let id_at = |at: usize| {
            let bytes = stored.get(at * 16..at * 16 + 16).unwrap_or_default();
            u128::from_be_bytes(bytes.try_into().unwrap_or([0xff; 16]))
        };
        let mut added = self.added.clone();
        added.sort_unstable();
        w.count(kept.ids.1 + added.len());
        let mut from = 0;
        for id in added {
            let (mut low, mut high) = (from, kept.ids.1);
            while low < high {
                let middle = low + (high - low) / 2;
                if id_at(middle) < id.as_u128() {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            w.copy(stored.get(from * 16..low * 16).unwrap_or_default());
            w.id(id);
            from = low;
        }
        w.copy(stored.get(from * 16..).unwrap_or_default());
    }

    pub fn decode(encoded: Encoded) -> Result<Projection, Unreadable> {
        let Encoded { state, index, .. } = encoded;
        let mut starts = Vec::new();
        let (mut read, keys, state_table, fresh) =
            decode_state_part(&state, Some(&mut starts), |table| table)?;
        let keys = (keys, read.by_key.len());
        let mut tabled = Reader::tabled(&index)?;
        let index_table = tabled.table;
        let r = &mut tabled.records;
        let mut knowledge = Knowledge::default();
        let n = r.count()?;
        let from = r.at();
        knowledge.read_records(r, n)?;
        let events = (from..r.at(), n);
        let from = r.at();
        knowledge.read_places(r, n)?;
        let places = from..r.at();
        let from = r.at();
        knowledge.read_clocks(r, n)?;
        let clocks = from..r.at();
        let writers = std::mem::take(&mut read.knowledge);
        if !(writers.events.keys()).all(|writer| knowledge.events.contains_key(writer)) {
            return Err(Unreadable("the writers"));
        }
        knowledge.chain_breaks = writers.chain_breaks;
        knowledge.read_chains(r)?;
        let compacted = r.count()?;
        if compacted > knowledge.events.len() {
            return Err(Unreadable("the events last compacted"));
        }
        let heads = r.ids()?;
        if !(heads.iter()).all(|head| knowledge.events.contains_key(head)) {
            return Err(Unreadable("the frontier"));
        }
        let count = r.count()?;
        let from = r.at();
        let ids: Vec<EventId> = (0..count).map(|_| r.id()).collect::<Result<_, _>>()?;
        let id_bytes = (from..r.at(), count);
        if !ids.windows(2).all(|pair| matches!(pair, [a, b] if a < b)) {
            return Err(Unreadable("the ids"));
        }
        let lengths = by_machine(r, Reader::small)?;
        let lasts = by_machine(r, Reader::id)?;
        let tails = by_machine(r, Reader::id)?;
        let superseded: HashSet<EventId> = r.ids()?.into_iter().collect();
        held(&ids, &knowledge, &read, &lasts, &superseded)?;
        let open = r.flag()?;
        tabled.records.done()?;
        let (sets, positions) = knowledge.read_arena(&mut tabled.trailer)?;
        tabled.trailer.done()?;
        let arena = knowledge.arena();
        read.knowledge = knowledge;
        read.knowledge_scope = crate::state::KnowledgeScope::Retained;
        let kept = Kept {
            issues: starts,
            keys,
            state_table,
            fresh,
            index_table,
            events,
            places,
            clocks,
            sets: (sets, arena.0),
            positions: (positions, arena.1),
            ids: id_bytes,
            state,
            index,
        };
        if !read.knowledge.places_last(&tails) {
            return Err(Unreadable("the journals' last applicable events"));
        }
        Ok(Projection {
            state: read,
            heads,
            ids: ids.into_iter().collect(),
            lengths,
            lasts,
            tails,
            superseded,
            open,
            compacted,
            kept: Some(Arc::new(kept)),
            added: Vec::new(),
        })
    }

    pub fn let_go(&mut self) {
        self.kept = None;
        self.added = Vec::new();
    }
}

pub fn decode_state(bytes: &[u8]) -> Result<State, Unreadable> {
    let (state, _, (), _) = decode_state_part(bytes, None, drop)?;
    Ok(state)
}

pub fn decode_state_with(
    bytes: &[u8],
    spare: usize,
    prepare: impl FnOnce(std::slice::Chunks<'_, super::IssueGroup<'_>>, Option<&super::IssueKeys<'_>>),
) -> Result<State, Unreadable> {
    let (state, _, (), _) = decode_parts(bytes, None, drop, spare, prepare)?;
    Ok(state)
}

fn decode_state_part<T>(
    bytes: &[u8],
    starts: Option<&mut Vec<u32>>,
    keep: impl FnOnce(Table) -> T,
) -> Result<(State, Range<usize>, T, usize), Unreadable> {
    decode_parts(bytes, starts, keep, 0, |_, _| {})
}

fn decode_parts<T>(
    bytes: &[u8],
    starts: Option<&mut Vec<u32>>,
    keep: impl FnOnce(Table) -> T,
    spare: usize,
    prepare: impl FnOnce(std::slice::Chunks<'_, super::IssueGroup<'_>>, Option<&super::IssueKeys<'_>>),
) -> Result<(State, Range<usize>, T, usize), Unreadable> {
    let Tabled {
        mut records,
        mut trailer,
        table,
    } = Reader::tabled(bytes)?;
    let entries = table.names.len() + table.values.len();
    let kept = keep(table);
    let (state, keys) = read_state(&mut records, starts, spare, prepare)?;
    records.done()?;
    let fresh = usize::try_from(trailer.number()?).map_err(|_| Unreadable("a count"))?;
    trailer.done()?;
    if fresh > entries {
        return Err(Unreadable("the entries made anew"));
    }
    Ok((state, keys, kept, fresh))
}

fn write_by_machine<T: Copy>(
    w: &mut Writer,
    entries: &HashMap<String, T>,
    write: impl Fn(&mut Writer, T),
) {
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_unstable_by_key(|(machine, _)| *machine);
    w.count(sorted.len());
    for (machine, &value) in sorted {
        w.text(machine);
        write(w, value);
    }
}

fn by_machine<'a, T>(
    r: &mut Reader<'a>,
    read: impl Fn(&mut Reader<'a>) -> Result<T, Unreadable>,
) -> Result<HashMap<String, T>, Unreadable> {
    let mut entries = HashMap::new();
    for _ in 0..r.count()? {
        let machine = r.text()?;
        entries.insert(machine, read(r)?);
    }
    Ok(entries)
}

fn held(
    ids: &[EventId],
    knowledge: &Knowledge,
    state: &State,
    lasts: &HashMap<String, EventId>,
    superseded: &HashSet<EventId>,
) -> Result<(), Unreadable> {
    let applied = names(state).all(|id| knowledge.observed(id));
    let among = (ids.iter()).filter(|id| knowledge.events.contains_key(*id));
    let kept = among.count() == knowledge.events.len();
    let mut named = lasts
        .values()
        .chain(superseded)
        .chain(&state.placed_heads)
        .chain(state.orphans())
        .chain(&state.unapplied);
    if applied && kept && named.all(|id| ids.binary_search(id).is_ok()) {
        Ok(())
    } else {
        Err(Unreadable("the events the journal holds"))
    }
}
