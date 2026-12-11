use std::sync::Arc;

use super::edges::Target;
use crate::id::EventId;
use crate::json::{Fields, Int, Object, Value};
use crate::op::OpName;
use crate::text::str_of;
use crate::time::event_time;

pub(crate) fn place_branch(where_: Option<&Value>) -> Option<String> {
    where_
        .and_then(|place| place.get("branch"))
        .filter(|branch| branch.truthy())
        .map(str_of)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimKind {
    Confirmed,
    Provisional,
}

#[derive(Clone, Copy, Debug)]
pub struct ActiveHolder<'a> {
    pub owner: &'a str,
    pub where_: Option<&'a Value>,
    pub kind: ClaimKind,
}

impl ActiveHolder<'_> {
    pub fn branch(&self) -> Option<String> {
        place_branch(self.where_)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Claim {
    pub id: EventId,
    pub owner: Arc<str>,
    pub machine: Arc<str>,
    pub agent: Option<Arc<str>>,
    pub thread: Option<Arc<str>>,
    pub generation: Int,
    pub mode: Arc<str>,
    pub where_: Option<Arc<Value>>,
    pub assignee_before: Value,
}

impl Claim {
    pub fn since(&self) -> String {
        event_time(self.id.millis())
    }

    pub fn branch(&self) -> Option<String> {
        place_branch(self.where_.as_deref())
    }

    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("id", self.id.to_string())
            .with("owner", &*self.owner)
            .with("machine", &*self.machine)
            .with("agent", self.agent.as_deref())
            .with("thread", self.thread.as_deref())
            .with("generation", self.generation.clone())
            .with("since", self.since())
            .with("mode", &*self.mode)
            .with_some("where", self.where_.as_deref().cloned())
            .into_object()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClaimEnding {
    Takeover,
    Release,
    Close,
    Reopen,
    Delete,
}

impl ClaimEnding {
    pub const ALL: [ClaimEnding; 5] = [
        ClaimEnding::Takeover,
        ClaimEnding::Release,
        ClaimEnding::Close,
        ClaimEnding::Reopen,
        ClaimEnding::Delete,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ClaimEnding::Takeover => "takeover",
            ClaimEnding::Release => "release",
            ClaimEnding::Close => "close",
            ClaimEnding::Reopen => "reopen",
            ClaimEnding::Delete => "delete",
        }
    }

    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

impl std::fmt::Display for ClaimEnding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EndedClaim {
    pub claim: Claim,
    pub ending: EventId,
    pub ended_by: Arc<str>,
    pub how: ClaimEnding,
    pub reason: Option<String>,
}

impl EndedClaim {
    pub(crate) fn ending(&self) -> Ended {
        Ended {
            by: Arc::clone(&self.ended_by),
            how: self.how,
        }
    }

    pub fn ended(&self) -> String {
        event_time(self.ending.millis())
    }

    pub fn to_value(&self) -> Object {
        Fields::from_object(self.claim.to_value())
            .with("ended", self.ended())
            .with("ended_by", &*self.ended_by)
            .with("how", self.how.as_str())
            .with_some("reason", self.reason.as_deref())
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReopenNote {
    pub event: EventId,
    pub by: Arc<str>,
    pub reason: String,
}

impl ReopenNote {
    pub fn at(&self) -> String {
        event_time(self.event.millis())
    }

    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("reason", self.reason.as_str())
            .with("by", &*self.by)
            .with("at", self.at())
            .with("event", self.event.to_string())
            .into_object()
    }

    pub fn into_value(self) -> Object {
        let at = self.at();
        Fields::new()
            .with("reason", self.reason)
            .with("by", &*self.by)
            .with("at", at)
            .with("event", self.event.to_string())
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub by: Arc<str>,
    pub how: ClaimEnding,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Provisional {
    pub id: EventId,
    pub owner: Arc<str>,
    pub machine: Arc<str>,
    pub agent: Option<Arc<str>>,
    pub thread: Option<Arc<str>>,
    pub where_: Option<Arc<Value>>,
}

impl Provisional {
    pub fn since(&self) -> String {
        event_time(self.id.millis())
    }

    pub fn branch(&self) -> Option<String> {
        place_branch(self.where_.as_deref())
    }

    pub fn into_value(self) -> Object {
        let since = self.since();
        Fields::new()
            .with("id", self.id.to_string())
            .with("owner", &*self.owner)
            .with("since", since)
            .with_some("where", self.where_.map(Arc::unwrap_or_clone))
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReleasedOffline {
    pub claim: Provisional,
    pub ending: EventId,
    pub ended_by: Arc<str>,
    pub reason: Option<String>,
}

impl ReleasedOffline {
    pub fn ended(&self) -> String {
        event_time(self.ending.millis())
    }

    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("id", self.claim.id.to_string())
            .with("owner", &*self.claim.owner)
            .with("machine", &*self.claim.machine)
            .with("agent", self.claim.agent.as_deref())
            .with("thread", self.claim.thread.as_deref())
            .with("since", self.claim.since())
            .with("mode", "offline")
            .with_some("where", self.claim.where_.as_deref().cloned())
            .with("ended", self.ended())
            .with("ended_by", &*self.ended_by)
            .with("how", ClaimEnding::Release.as_str())
            .with_some("reason", self.reason.as_deref())
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LostClaim {
    pub by: Arc<str>,
    pub held_by: Arc<str>,
    pub event: EventId,
}

impl LostClaim {
    pub fn at(&self) -> String {
        event_time(self.event.millis())
    }

    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("by", &*self.by)
            .with("at", self.at())
            .with("held_by", &*self.held_by)
            .with("event", self.event.to_string())
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stale {
    pub op: OpName,
    pub by: Arc<str>,
    pub event: EventId,
    pub claim: Option<Target>,
}

impl Stale {
    pub fn at(&self) -> String {
        event_time(self.event.millis())
    }

    #[cfg(test)]
    pub(crate) fn to_value(&self) -> Object {
        Fields::new()
            .with("op", self.op.as_str())
            .with("by", &*self.by)
            .with("at", self.at())
            .with("claim", self.claim.as_ref().map(Target::to_string))
            .into_object()
    }

    pub fn into_value(self) -> Object {
        let at = self.at();
        Fields::new()
            .with("op", self.op.as_str())
            .with("by", &*self.by)
            .with("at", at)
            .with("claim", self.claim.map(|claim| claim.to_string()))
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unconfirmed {
    pub event: EventId,
    pub op: OpName,
    pub by: String,
    pub where_: Option<Value>,
}

impl Unconfirmed {
    pub fn at(&self) -> String {
        event_time(self.event.millis())
    }

    pub fn into_value(self) -> Object {
        let at = self.at();
        Fields::new()
            .with("event", self.event.to_string())
            .with("op", self.op.as_str())
            .with("by", self.by)
            .with("at", at)
            .with_some("where", self.where_)
            .into_object()
    }
}

impl From<&EndedClaim> for Value {
    fn from(ended: &EndedClaim) -> Value {
        Value::from(ended.to_value())
    }
}

impl From<EndedClaim> for Value {
    fn from(ended: EndedClaim) -> Value {
        Value::from(ended.to_value())
    }
}

impl From<&ReopenNote> for Value {
    fn from(note: &ReopenNote) -> Value {
        Value::from(note.to_value())
    }
}

impl From<ReopenNote> for Value {
    fn from(note: ReopenNote) -> Value {
        Value::from(note.into_value())
    }
}
impl From<Provisional> for Value {
    fn from(provisional: Provisional) -> Value {
        Value::from(provisional.into_value())
    }
}

impl From<&ReleasedOffline> for Value {
    fn from(released: &ReleasedOffline) -> Value {
        Value::from(released.to_value())
    }
}

impl From<ReleasedOffline> for Value {
    fn from(released: ReleasedOffline) -> Value {
        Value::from(released.to_value())
    }
}

impl From<LostClaim> for Value {
    fn from(lost: LostClaim) -> Value {
        Value::from(lost.to_value())
    }
}

impl From<Stale> for Value {
    fn from(stale: Stale) -> Value {
        Value::from(stale.into_value())
    }
}

impl From<Unconfirmed> for Value {
    fn from(unconfirmed: Unconfirmed) -> Value {
        Value::from(unconfirmed.into_value())
    }
}
