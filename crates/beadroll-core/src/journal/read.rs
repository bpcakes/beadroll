use super::content::Digest;
use super::{Admitted, Journal, Problem};
use crate::event::{Envelope, checked_attempt};
use crate::id::EventId;
use crate::journal::JournalOrder;
use crate::json::{self, ParseError, Value};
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

fn attempt_lines<T>(
    data: &[u8],
    mut read: impl FnMut(&[u8]) -> Result<T, String>,
) -> Result<Vec<T>, BadAttempt> {
    let mut out = Vec::new();
    for (number, line) in data.split(|b| *b == b'\n').enumerate() {
        if strip_bytes(line).is_empty() {
            continue;
        }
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

pub fn attempt_envelopes(data: &[u8]) -> AttemptEnvelopes {
    let mut out = AttemptEnvelopes::default();
    for line in data.split(|b| *b == b'\n') {
        let trimmed = strip_bytes(line);
        if trimmed.is_empty() || !trimmed.starts_with(b"{") {
            continue;
        }
        let Ok(envelope) = json::deserialize::<Envelope>(line) else {
            continue;
        };
        if let Some(id) = envelope.id {
            out.ids.push(id);
            out.deps.extend(envelope.deps);
        }
    }
    out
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

impl Journal {
    fn read_line(&self, line: &[u8]) -> Result<Line, ParseError> {
        crate::work::tally(crate::work::Work::JournalLine, 1);
        let envelope = json::deserialize(line)?;
        Ok((envelope, self.shared.digester.digest(line)))
    }

    pub fn add_segment(&mut self, data: &[u8], replica: &str, origin: &str) {
        let mut problems = Vec::new();
        let lines = segment_lines(data, origin, Some(&mut problems), |line| {
            self.read_line(line)
        });
        self.invalid.append(&mut problems);
        for (envelope, digest) in lines {
            self.add_for_replay(envelope, digest, replica, origin, JournalOrder::Sequenced);
        }
    }

    pub(crate) fn try_add_segment(&mut self, data: &[u8], replica: &str, origin: &str) -> bool {
        if data.last().is_some_and(|last| *last != b'\n') {
            return false;
        }
        for line in data.split(|b| *b == b'\n') {
            if strip_bytes(line).is_empty() {
                continue;
            }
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
            self.invalid.push(problem.at(origin));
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
                self.invalid.push(problem.at(origin));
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
