use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;

use crate::event::Field;
use crate::id::EventId;
use crate::journal::Event;
use crate::json::Value;
use crate::op::{Op, OpName};
use crate::projection::Unreadable;
use crate::projection::codec::{Reader, Writer};
use crate::state::Target;

/// ```compile_fail,E0423
/// let _ = beadroll_core::history::UnknownOp(Box::<str>::from("set"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnknownOp(Box<str>);

impl UnknownOp {
    pub fn new(name: &str) -> Option<UnknownOp> {
        OpName::from_name(name)
            .is_none()
            .then(|| UnknownOp(name.into()))
    }

    fn from_string(name: String) -> Option<UnknownOp> {
        OpName::from_name(&name)
            .is_none()
            .then(|| UnknownOp(name.into_boxed_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for UnknownOp {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for UnknownOp {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for UnknownOp {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UnknownOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HistoryOp {
    Known(OpName),
    Quarantined,
    Invalid,
    Other(UnknownOp),
}

impl HistoryOp {
    pub fn of(name: &str) -> HistoryOp {
        match OpName::from_name(name) {
            Some(op) => HistoryOp::Known(op),
            None => HistoryOp::Other(UnknownOp(name.into())),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            HistoryOp::Known(op) => op.as_str(),
            HistoryOp::Quarantined => "quarantined",
            HistoryOp::Invalid => "invalid",
            HistoryOp::Other(name) => name.as_str(),
        }
    }

    pub fn known(&self) -> Option<OpName> {
        match self {
            HistoryOp::Known(op) => Some(*op),
            HistoryOp::Quarantined | HistoryOp::Invalid | HistoryOp::Other(_) => None,
        }
    }

    const QUARANTINED_TAG: usize = OpName::ALL.len();
    const INVALID_TAG: usize = OpName::ALL.len() + 1;
    const OTHER_TAG: usize = OpName::ALL.len() + 2;

    fn write(&self, w: &mut Writer) {
        match self {
            HistoryOp::Known(op) => w.count(op.index()),
            HistoryOp::Quarantined => w.count(Self::QUARANTINED_TAG),
            HistoryOp::Invalid => w.count(Self::INVALID_TAG),
            HistoryOp::Other(name) => {
                w.count(Self::OTHER_TAG);
                w.text(name);
            }
        }
    }

    fn read(r: &mut Reader<'_>) -> Result<HistoryOp, Unreadable> {
        match r.index()? {
            at if at < OpName::ALL.len() => Ok(HistoryOp::Known(OpName::ALL[at])),
            Self::QUARANTINED_TAG => Ok(HistoryOp::Quarantined),
            Self::INVALID_TAG => Ok(HistoryOp::Invalid),
            Self::OTHER_TAG => UnknownOp::from_string(r.text()?)
                .map(HistoryOp::Other)
                .ok_or(Unreadable("an operation")),
            _ => Err(Unreadable("an operation")),
        }
    }
}

impl From<&Op> for HistoryOp {
    fn from(op: &Op) -> HistoryOp {
        if let Some(known) = op.kind() {
            return HistoryOp::Known(known);
        }
        match op {
            Op::Quarantined => HistoryOp::Quarantined,
            Op::Invalid => HistoryOp::Invalid,
            Op::Unknown(name) => HistoryOp::of(name),
            _ => HistoryOp::of(op.name()),
        }
    }
}

impl PartialEq<OpName> for HistoryOp {
    fn eq(&self, other: &OpName) -> bool {
        matches!(self, HistoryOp::Known(op) if op == other)
    }
}

impl fmt::Display for HistoryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: EventId,
    pub machine: String,
    pub agent: Option<String>,
    pub thread: Option<String>,
    pub name: Option<String>,
    pub operation: HistoryOp,
    pub issue: Option<Target>,
    pub branch: Option<String>,
    pub changed_fields: Vec<Field>,
    pub takeover_of: Option<Target>,
}

impl From<&Event> for HistoryEntry {
    fn from(event: &Event) -> Self {
        let actor = |key: &str| {
            event
                .actor()
                .and_then(|a| a.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Self {
            id: event.id(),
            machine: event.replica().to_owned(),
            agent: actor("agent"),
            thread: actor("thread"),
            name: actor("name"),
            operation: HistoryOp::from(event.op()),
            issue: event.issue().cloned(),
            branch: event
                .place()
                .and_then(|p| p.get("branch"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            changed_fields: match event.op() {
                Op::Set(fields) => fields.iter().map(|(field, _)| *field).collect(),
                _ => Vec::new(),
            },
            takeover_of: match event.op() {
                Op::Claim(claim) => claim.takeover_of().cloned(),
                _ => None,
            },
        }
    }
}

pub fn cached(entries: &[HistoryEntry]) -> Vec<u8> {
    let mut w = Writer::default();
    w.count(entries.len());
    for entry in entries {
        entry.write(&mut w);
    }
    w.finish()
}

const ENTRY_BYTES: usize = 16 + 9;

pub fn from_cached(bytes: &[u8]) -> Option<Vec<HistoryEntry>> {
    read_cache(bytes).ok()
}

fn read_cache(bytes: &[u8]) -> Result<Vec<HistoryEntry>, Unreadable> {
    let mut r = Reader::new(bytes);
    let count = r.count()?;
    if count > (bytes.len() - r.at()) / ENTRY_BYTES {
        return Err(Unreadable("a history entry count"));
    }
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| Unreadable("history entry allocation"))?;
    for _ in 0..count {
        entries.push(HistoryEntry::read(&mut r)?);
    }
    r.done()?;
    Ok(entries)
}

impl HistoryEntry {
    fn write(&self, w: &mut Writer) {
        w.id(self.id);
        w.text(&self.machine);
        w.optional_text(self.agent.as_deref());
        w.optional_text(self.thread.as_deref());
        w.optional_text(self.name.as_deref());
        self.operation.write(w);
        w.optional_target(self.issue.as_ref());
        w.optional_text(self.branch.as_deref());
        w.count(self.changed_fields.len());
        for field in &self.changed_fields {
            w.count(field.index());
        }
        w.optional_target(self.takeover_of.as_ref());
    }

    fn read(r: &mut Reader<'_>) -> Result<HistoryEntry, Unreadable> {
        Ok(HistoryEntry {
            id: r.id()?,
            machine: r.text()?,
            agent: r.optional_text()?,
            thread: r.optional_text()?,
            name: r.optional_text()?,
            operation: HistoryOp::read(r)?,
            issue: r.optional_target()?,
            branch: r.optional_text()?,
            changed_fields: (0..r.count()?)
                .map(|_| {
                    Field::ALL
                        .get(r.index()?)
                        .copied()
                        .ok_or(Unreadable("a field"))
                })
                .collect::<Result<_, _>>()?,
            takeover_of: r.optional_target()?,
        })
    }
}

#[cfg(test)]
mod tests;
