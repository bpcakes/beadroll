use std::sync::Arc;

use crate::id::EventId;
use crate::json::{Fields, Int, Object, Value};
use crate::time::event_time;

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

    pub fn into_value(self) -> Object {
        let since = self.since();
        Fields::new()
            .with("id", self.id.to_string())
            .with("owner", &*self.owner)
            .with("machine", &*self.machine)
            .with("agent", self.agent.as_deref())
            .with("thread", self.thread.as_deref())
            .with("generation", self.generation)
            .with("since", since)
            .with("mode", &*self.mode)
            .with_some("where", self.where_.map(Arc::unwrap_or_clone))
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EndedClaim {
    pub claim: Claim,
    pub ending: EventId,
    pub ended_by: Arc<str>,
    pub how: &'static str,
    pub reason: Option<String>,
}

impl EndedClaim {
    pub fn ending(&self) -> Ended {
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
            .with("how", self.how)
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
    pub how: &'static str,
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

    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("id", self.id.to_string())
            .with("owner", &*self.owner)
            .with("since", self.since())
            .with_some("where", self.where_.as_deref().cloned())
            .into_object()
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

#[derive(Clone, Debug, PartialEq)]
pub struct Stale {
    pub event: EventId,
    pub op: String,
    pub by: Arc<str>,
    pub at: String,
    pub claim: Option<String>,
}

impl Stale {
    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("op", self.op.as_str())
            .with("by", &*self.by)
            .with("at", self.at.as_str())
            .with("claim", self.claim.clone())
            .into_object()
    }

    pub fn into_value(self) -> Object {
        Fields::new()
            .with("op", self.op)
            .with("by", &*self.by)
            .with("at", self.at)
            .with("claim", self.claim)
            .into_object()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unconfirmed {
    pub event: String,
    pub op: Value,
    pub by: String,
    pub at: String,
    pub where_: Option<Value>,
}

impl Unconfirmed {
    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("event", self.event.as_str())
            .with("op", self.op.clone())
            .with("by", self.by.as_str())
            .with("at", self.at.as_str())
            .with_some("where", self.where_.clone())
            .into_object()
    }

    pub fn into_value(self) -> Object {
        Fields::new()
            .with("event", self.event)
            .with("op", self.op)
            .with("by", self.by)
            .with("at", self.at)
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

impl From<&Claim> for Value {
    fn from(claim: &Claim) -> Value {
        Value::from(claim.to_value())
    }
}

impl From<Claim> for Value {
    fn from(claim: Claim) -> Value {
        Value::from(claim.into_value())
    }
}

impl From<&Provisional> for Value {
    fn from(provisional: &Provisional) -> Value {
        Value::from(provisional.to_value())
    }
}

impl From<Provisional> for Value {
    fn from(provisional: Provisional) -> Value {
        Value::from(provisional.into_value())
    }
}

impl From<&LostClaim> for Value {
    fn from(lost: &LostClaim) -> Value {
        Value::from(lost.to_value())
    }
}

impl From<LostClaim> for Value {
    fn from(lost: LostClaim) -> Value {
        Value::from(lost.to_value())
    }
}

impl From<&Stale> for Value {
    fn from(stale: &Stale) -> Value {
        Value::from(stale.to_value())
    }
}

impl From<Stale> for Value {
    fn from(stale: Stale) -> Value {
        Value::from(stale.into_value())
    }
}

impl From<&Unconfirmed> for Value {
    fn from(unconfirmed: &Unconfirmed) -> Value {
        Value::from(unconfirmed.to_value())
    }
}

impl From<Unconfirmed> for Value {
    fn from(unconfirmed: Unconfirmed) -> Value {
        Value::from(unconfirmed.into_value())
    }
}
