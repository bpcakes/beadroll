mod prepared;

pub use prepared::{PreparedSegment, SegmentParser, SegmentReader};

use std::collections::{BTreeSet, HashMap, HashSet};

use super::content::{Digest, Digester};
use super::event::is_current_format;
use super::{Admitted, Journal, PreparedRecord, Problem};
use crate::event::{Envelope, checked_attempt};
use crate::id::{EventId, ReplicaId};
use crate::journal::JournalOrder;
use crate::json::{self, ParseError, Value};
use crate::op::OpName;
use crate::text::strip_bytes;

fn loads_line(line: &[u8]) -> Result<Value, ParseError> {
    json::parse(line).map(|parsed| parsed.value)
}

fn segment_lines<T>(
    data: &[u8],
    origin: &str,
    mut problems: Option<&mut Vec<Problem>>,
    mut read: impl FnMut(&[u8]) -> Result<T, ParseError>,
) -> Vec<T> {
    let lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    let mut out = Vec::new();
    for (number, line) in lines.iter().enumerate() {
        if strip_bytes(line).is_empty() {
            continue;
        }
        match read(line) {
            Ok(record) => out.push(record),
            Err(_) if number + 1 == lines.len() => break,
            Err(_) => {
                if let Some(problems) = problems.as_deref_mut() {
                    let origin = format!("{origin}:{}", number + 1);
                    problems.push(Problem::new(None, origin, "line is not valid JSON"));
                }
            }
        }
    }
    out
}

pub(crate) struct BadAttempt {
    line: usize,
    reason: String,
}

impl BadAttempt {
    fn at(self, origin: &str) -> Problem {
        Problem::new(
            None,
            format!("{origin}:{}", self.line),
            format!("{}; the whole attempt is ignored", self.reason),
        )
    }
}

fn nonblank_lines(data: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    data.split(|b| *b == b'\n')
        .enumerate()
        .filter(|(_, line)| !strip_bytes(line).is_empty())
}

fn attempt_lines<T>(
    data: &[u8],
    mut read: impl FnMut(&[u8]) -> Result<T, String>,
) -> Result<Vec<T>, BadAttempt> {
    let mut out = Vec::new();
    for (number, line) in nonblank_lines(data) {
        let record = read(line).map_err(|reason| BadAttempt {
            line: number + 1,
            reason,
        })?;
        out.push(record);
    }
    Ok(out)
}

fn invalid_json(_: ParseError) -> String {
    "line is not valid JSON".to_owned()
}

pub fn read_segment(data: &[u8], origin: &str, problems: Option<&mut Vec<Problem>>) -> Vec<Value> {
    segment_lines(data, origin, problems, loads_line)
}

pub fn is_retained_segment_line(line: &[u8]) -> bool {
    let trimmed = strip_bytes(line);
    if !trimmed.starts_with(b"{") {
        return false;
    }
    json::deserialize::<Envelope>(line).is_ok_and(|envelope| envelope.id.is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptLine {
    Empty,
    Valid,
    Damaged,
    Other,
}

pub fn classify_attempt_line(line: &[u8]) -> AttemptLine {
    let trimmed = strip_bytes(line);
    if trimmed.is_empty() {
        return AttemptLine::Empty;
    }
    if !trimmed.starts_with(b"{") {
        return AttemptLine::Other;
    }
    let Ok(envelope) = json::deserialize::<Envelope>(line) else {
        return AttemptLine::Other;
    };
    if envelope.attempt_id().is_err() {
        return if envelope.id.is_some() {
            AttemptLine::Damaged
        } else {
            AttemptLine::Other
        };
    }
    if envelope.replica.is_some() {
        AttemptLine::Valid
    } else {
        AttemptLine::Damaged
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttemptEnvelopes {
    pub ids: Vec<EventId>,
    pub deps: Vec<EventId>,
}

fn envelopes_with_id(data: &[u8]) -> impl Iterator<Item = (EventId, Vec<EventId>)> {
    data.split(|b| *b == b'\n')
        .filter(|line| strip_bytes(line).starts_with(b"{"))
        .filter_map(|line| {
            let envelope = json::deserialize::<Envelope>(line).ok()?;
            Some((envelope.id?, envelope.deps))
        })
}

pub fn attempt_envelopes(data: &[u8]) -> AttemptEnvelopes {
    let mut out = AttemptEnvelopes::default();
    for (id, deps) in envelopes_with_id(data) {
        out.ids.push(id);
        out.deps.extend(deps);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LegacyRecordKind {
    Valid { writer: String, digest: [u64; 2] },
    Invalid { writer: String, digest: [u64; 2] },
    Unadmitted,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LegacyRecordMatch {
    pub id: EventId,
    pub kind: LegacyRecordKind,
}

#[derive(Clone, Debug)]
pub struct LegacyDigester(Digester);

impl LegacyDigester {
    pub(super) fn new(digester: Digester) -> Self {
        Self(digester)
    }

    pub fn scan_segment(&self, data: &[u8], wanted: &BTreeSet<EventId>) -> Vec<LegacyRecordMatch> {
        self.scan(data, wanted, JournalOrder::Sequenced)
    }

    pub fn scan_attempt(&self, data: &[u8], wanted: &BTreeSet<EventId>) -> Vec<LegacyRecordMatch> {
        self.scan(data, wanted, JournalOrder::Attempt)
    }

    fn scan(
        &self,
        data: &[u8],
        wanted: &BTreeSet<EventId>,
        order: JournalOrder,
    ) -> Vec<LegacyRecordMatch> {
        let mut out = Vec::new();
        let mut seen = HashMap::new();
        for (_, line) in nonblank_lines(data) {
            let admitted = json::deserialize::<Envelope>(line)
                .ok()
                .and_then(|envelope| Admitted::for_batch(envelope, order).ok());
            let Some(record) = admitted else {
                match order {
                    JournalOrder::Sequenced => continue,
                    JournalOrder::Attempt => return scan_unadmitted_attempt(data, wanted),
                }
            };
            if wanted.contains(&record.id) {
                self.record_match(record, line, &mut seen, &mut out);
            }
        }
        out
    }

    fn record_match(
        &self,
        record: Admitted,
        line: &[u8],
        seen: &mut HashMap<EventId, SeenDigests>,
        out: &mut Vec<LegacyRecordMatch>,
    ) {
        let state = seen.entry(record.id).or_default();
        if state.full() {
            return;
        }
        let digest = self.0.digest(line);
        if !state.insert(digest) {
            return;
        }
        let kind = if record.is_invalid() {
            LegacyRecordKind::Invalid {
                writer: record.replica,
                digest,
            }
        } else {
            LegacyRecordKind::Valid {
                writer: record.replica,
                digest,
            }
        };
        out.push(LegacyRecordMatch {
            id: record.id,
            kind,
        });
    }
}

#[derive(Default)]
struct SeenDigests {
    first: Option<[u64; 2]>,
    conflicted: bool,
}

impl SeenDigests {
    fn full(&self) -> bool {
        self.conflicted
    }

    fn insert(&mut self, digest: [u64; 2]) -> bool {
        match self.first {
            None => {
                self.first = Some(digest);
                true
            }
            Some(first) if first == digest => false,
            Some(_) => {
                self.conflicted = true;
                true
            }
        }
    }
}

fn scan_unadmitted_attempt(data: &[u8], wanted: &BTreeSet<EventId>) -> Vec<LegacyRecordMatch> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (id, _) in envelopes_with_id(data) {
        if wanted.contains(&id) && seen.insert(id) {
            out.push(LegacyRecordMatch {
                id,
                kind: LegacyRecordKind::Unadmitted,
            });
        }
    }
    out
}

fn attempt_record(line: &[u8]) -> Option<Envelope> {
    let event = json::deserialize::<Envelope>(line).ok()?;
    event.problem().is_none().then_some(event)
}

/// The first record identifies a complete batch even when its operations are unfamiliar.
/// A torn batch can still be recovered from another copy.
pub fn attempt_identity(data: &[u8]) -> Option<(ReplicaId, EventId)> {
    let mut identity = None;
    for (_, line) in nonblank_lines(data) {
        let event = attempt_record(line)?;
        if identity.is_none() {
            identity = Some((ReplicaId::parse(event.replica.as_deref()?)?, event.id?));
        }
    }
    identity
}

/// A pending copy can establish a fork only if its records agree on a writer and
/// none of the payloads we understand are damaged.
pub fn pending_attempt_writer(data: &[u8]) -> Option<ReplicaId> {
    let mut writer = None;
    for (_, line) in nonblank_lines(data) {
        let event = attempt_record(line)?;
        let replica = ReplicaId::parse(event.replica.as_deref()?)?;
        if *writer.get_or_insert(replica) != replica {
            return None;
        }
        if event.v.as_ref().is_none_or(is_current_format)
            && OpName::from_name(event.op.as_deref()?).is_some()
            && event.payload_problem().is_some()
        {
            return None;
        }
    }
    writer
}

pub fn read_attempt(data: &[u8], origin: &str, problems: Option<&mut Vec<Problem>>) -> Vec<Value> {
    match attempt_lines(data, |line| {
        checked_attempt(loads_line(line).map_err(invalid_json)?)
    }) {
        Ok(records) => records,
        Err(problem) => {
            if let Some(problems) = problems {
                problems.push(problem.at(origin));
            }
            Vec::new()
        }
    }
}

type Line = (Envelope, Digest);

impl Digester {
    fn read_line(&self, line: &[u8]) -> Result<Line, ParseError> {
        crate::work::tally(crate::work::Work::JournalLine, 1);
        let envelope = json::deserialize(line)?;
        Ok((envelope, self.digest(line)))
    }
}

impl Journal {
    fn read_line(&self, line: &[u8]) -> Result<Line, ParseError> {
        self.shared.digester.read_line(line)
    }

    pub fn add_segment(&mut self, data: &[u8], replica: &str, origin: &str) {
        let mut problems = Vec::new();
        let lines = segment_lines(data, origin, Some(&mut problems), |line| {
            self.read_line(line)
        });
        for problem in problems {
            self.report(problem);
        }
        for (envelope, digest) in lines {
            self.add_for_replay(envelope, digest, replica, origin, JournalOrder::Sequenced);
        }
    }

    pub(crate) fn try_add_segment(&mut self, data: &[u8], replica: &str, origin: &str) -> bool {
        if data.last().is_some_and(|last| *last != b'\n') {
            return false;
        }
        for (_, line) in nonblank_lines(data) {
            let Ok((envelope, digest)) = self.read_line(line) else {
                return false;
            };
            let Ok(record) = Admitted::for_batch(envelope, JournalOrder::Sequenced) else {
                return false;
            };
            self.add_read(record, digest, replica, origin);
        }
        true
    }

    pub fn add_attempt(&mut self, data: &[u8], replica: &str, origin: &str) {
        if let Err(problem) = self.try_add_attempt(data, replica, origin) {
            self.report(problem.at(origin));
        }
    }

    pub fn add_attempt_collecting_unadmitted(
        &mut self,
        data: &[u8],
        replica: &str,
        origin: &str,
    ) -> Option<AttemptEnvelopes> {
        match self.try_add_attempt(data, replica, origin) {
            Ok(()) => None,
            Err(problem) => {
                self.report(problem.at(origin));
                Some(attempt_envelopes(data))
            }
        }
    }

    pub(crate) fn try_add_attempt(
        &mut self,
        data: &[u8],
        replica: &str,
        origin: &str,
    ) -> Result<(), BadAttempt> {
        let records = attempt_lines(data, |line| {
            let (envelope, digest) = self.read_line(line).map_err(invalid_json)?;
            Ok((
                Admitted::for_batch(envelope, JournalOrder::Attempt)?,
                digest,
            ))
        })?;
        for (record, digest) in records {
            self.add_read(record, digest, replica, origin);
        }
        Ok(())
    }

    pub(crate) fn try_add_record(
        &mut self,
        value: Value,
        replica: &str,
        origin: &str,
        order: JournalOrder,
    ) -> bool {
        let Some(digest) = self.shared.digester.readable_digest(&value) else {
            value.discard();
            return false;
        };
        let envelope = Envelope::from_value(value);
        let Ok(record) = Admitted::for_batch(envelope, order) else {
            return false;
        };
        self.add_read(record, digest, replica, origin);
        true
    }
}
