use crate::event::status;
use crate::id::EventId;
use crate::json::Value;

use super::small::IdMap;

#[derive(Clone, Debug, PartialEq)]
pub struct StatusEntry {
    pub status: Value,
    pub closed_at: Option<Value>,
    pub close_reason: Option<Value>,
}

impl StatusEntry {
    pub(crate) fn conflict_reason(&self) -> Option<&Value> {
        (self.status.as_str() == Some(status::CLOSED))
            .then_some(self.close_reason.as_ref())
            .flatten()
            .filter(|reason| reason.truthy())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Register {
    Value(IdMap<Value>),
    Status(IdMap<StatusEntry>),
}

impl Register {
    pub fn len(&self) -> usize {
        match self {
            Register::Value(tags) => tags.len(),
            Register::Status(tags) => tags.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_values(&self) -> Option<&IdMap<Value>> {
        match self {
            Register::Value(tags) => Some(tags),
            Register::Status(_) => None,
        }
    }

    pub fn as_status(&self) -> Option<&IdMap<StatusEntry>> {
        match self {
            Register::Status(tags) => Some(tags),
            Register::Value(_) => None,
        }
    }

    pub fn ids(&self) -> RegisterIds<'_> {
        match self {
            Register::Value(tags) => RegisterIds::Value(tags.slice().iter()),
            Register::Status(tags) => RegisterIds::Status(tags.slice().iter()),
        }
    }
}

pub enum RegisterIds<'a> {
    Value(std::slice::Iter<'a, (EventId, Value)>),
    Status(std::slice::Iter<'a, (EventId, StatusEntry)>),
}

impl Iterator for RegisterIds<'_> {
    type Item = EventId;

    fn next(&mut self) -> Option<EventId> {
        match self {
            RegisterIds::Value(iter) => iter.next().map(|(id, _)| *id),
            RegisterIds::Status(iter) => iter.next().map(|(id, _)| *id),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            RegisterIds::Value(iter) => iter.size_hint(),
            RegisterIds::Status(iter) => iter.size_hint(),
        }
    }
}

impl ExactSizeIterator for RegisterIds<'_> {}
