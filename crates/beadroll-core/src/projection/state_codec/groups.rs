use std::ops::Range;
use std::sync::OnceLock;

use super::super::codec::GroupTable;
use super::{Issue, Knowledge, Reader, State, Unreadable, Writer, read_issue, restore};
use crate::id::EventId;
use crate::journal::Event;

const MIN_ISSUES: usize = 1024;
const FULL_GROUPS: usize = 4096;
const PARALLEL_KEYS: usize = 8192;
const PARTS: usize = 4;
const INVALID: Unreadable = Unreadable("an issue group");

fn range(n: usize, part: usize) -> Range<usize> {
    let edge = |i: usize| n / PARTS * i + (n % PARTS).min(i);
    edge(part)..edge(part + 1)
}

pub(super) fn write(w: &mut Writer, n: usize, mut emit: impl FnMut(&mut Writer, Range<usize>)) {
    if n < MIN_ISSUES {
        emit(w, 0..n);
        return;
    }
    w.sections(PARTS, |w, part| emit(w, range(n, part)));
}

pub(super) struct Keys {
    pub(super) bytes: usize,
    pub(super) entries: indexmap::IndexMap<String, EventId>,
}

impl Keys {
    pub(super) fn read(r: &mut Reader<'_>, count: usize) -> Result<Self, Unreadable> {
        let start = r.at();
        // Each entry needs at least a one-byte length and a 16-byte ID.
        if count > r.remaining()?.len() / 17 {
            return Err(Unreadable("the key count"));
        }
        let mut entries = indexmap::IndexMap::new();
        entries.reserve_exact(count);
        for _ in 0..count {
            let key = r.text()?;
            entries.insert(key, r.id()?);
        }
        Ok(Self {
            bytes: r.at() - start,
            entries,
        })
    }
}

pub struct IssueKeys<'a> {
    bytes: &'a [u8],
    ready: OnceLock<Result<Keys, Unreadable>>,
}

impl IssueKeys<'_> {
    pub fn decode(&self) {
        let _ = self.ready.get_or_init(|| {
            let mut reader = Reader::new(self.bytes);
            let count = reader.count()?;
            Keys::read(&mut reader, count)
        });
    }

    fn finish(self) -> Result<Keys, Unreadable> {
        self.decode();
        self.ready.into_inner().ok_or(INVALID)?
    }
}

struct Decoded {
    issues: Box<[Box<Issue>]>,
    events: Vec<(EventId, Event)>,
}

pub struct IssueGroup<'a> {
    count: usize,
    bytes: &'a [u8],
    table: GroupTable<'a>,
    ready: OnceLock<Result<Decoded, Unreadable>>,
}

impl IssueGroup<'_> {
    fn parse(&self) -> Result<Decoded, Unreadable> {
        let mut r = Reader::fixed(self.bytes, self.table);
        let mut events = Vec::new();
        let issues = (0..self.count)
            .map(|_| read_issue(&mut r, |id, event| events.push((id, event))).map(Box::new))
            .collect::<Result<_, _>>()?;
        r.done()?;
        Ok(Decoded { issues, events })
    }

    pub fn decode(&self) {
        let _ = self.ready.get_or_init(|| self.parse());
    }

    fn finish(self) -> Result<Decoded, Unreadable> {
        self.decode();
        self.ready.into_inner().ok_or(INVALID)?
    }
}

fn serial(r: &mut Reader<'_>, knowledge: &mut Knowledge) -> Result<Box<Issue>, Unreadable> {
    read_issue(r, |id, event| {
        knowledge.events.insert(id, event);
    })
    .map(Box::new)
}

pub(super) fn read(
    r: &mut Reader<'_>,
    st: &mut State,
    starts: &mut Option<&mut Vec<u32>>,
    n: usize,
    spare: usize,
    prepare: impl FnOnce(std::slice::Chunks<'_, IssueGroup<'_>>, Option<&IssueKeys<'_>>),
) -> Result<Option<Keys>, Unreadable> {
    if n < MIN_ISSUES {
        return restore(r, st, starts, n, serial).map(|()| None);
    }
    let mut lengths = [0; PARTS];
    for len in &mut lengths {
        let bytes = r.take(8)?.try_into().map_err(|_| INVALID)?;
        *len = usize::try_from(u64::from_le_bytes(bytes)).map_err(|_| INVALID)?;
    }
    if spare == 0 || starts.is_some() {
        for (i, len) in lengths.into_iter().enumerate() {
            let start = r.at();
            restore(r, st, starts, range(n, i).len(), serial)?;
            if r.at() - start != len {
                return Err(INVALID);
            }
        }
        return Ok(None);
    }

    let mut regions = Vec::with_capacity(PARTS);
    for (i, len) in lengths.into_iter().enumerate() {
        let count = range(n, i).len();
        if count > len {
            return Err(INVALID);
        }
        regions.push((count, r.take(len)?));
    }
    let table = r.table()?;
    let groups: Vec<_> = regions
        .into_iter()
        .map(|(count, bytes)| IssueGroup {
            count,
            bytes,
            table,
            ready: OnceLock::new(),
        })
        .collect();
    let keys = if spare >= PARTS && n >= PARALLEL_KEYS {
        Some(IssueKeys {
            bytes: r.remaining()?,
            ready: OnceLock::new(),
        })
    } else {
        None
    };
    let helpers = if n < FULL_GROUPS { spare.min(1) } else { spare };
    let width = PARTS.div_ceil(helpers.saturating_add(1));
    prepare(groups.chunks(width), keys.as_ref());
    let decoded = groups
        .into_iter()
        .map(IssueGroup::finish)
        .collect::<Result<Vec<_>, _>>()?;
    for part in decoded {
        st.knowledge.events.extend(part.events);
        let mut issues = part.issues.into_iter();
        restore(r, st, starts, issues.len(), |_, _| {
            issues.next().ok_or(INVALID)
        })?;
    }
    keys.map(IssueKeys::finish).transpose()
}
