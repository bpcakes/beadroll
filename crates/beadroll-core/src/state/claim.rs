use std::sync::Arc;

use crate::id::EventId;
use crate::json::{Int, Object, Value};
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
        let mut out = Object::new();
        out.insert("id".into(), Value::from(self.id.to_string()));
        out.insert("owner".into(), Value::from(&*self.owner));
        out.insert("machine".into(), Value::from(&*self.machine));
        out.insert("agent".into(), Value::from(self.agent.as_deref()));
        out.insert("thread".into(), Value::from(self.thread.as_deref()));
        out.insert("generation".into(), Value::Int(self.generation.clone()));
        out.insert("since".into(), Value::from(self.since()));
        out.insert("mode".into(), Value::from(&*self.mode));
        if let Some(place) = &self.where_ {
            out.insert("where".into(), Value::clone(place));
        }
        out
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
        let mut out = self.claim.to_value();
        out.insert("ended".into(), Value::from(self.ended()));
        out.insert("ended_by".into(), Value::from(&*self.ended_by));
        out.insert("how".into(), Value::from(self.how));
        if let Some(reason) = &self.reason {
            out.insert("reason".into(), Value::from(reason.as_str()));
        }
        out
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
        let mut out = Object::new();
        out.insert("id".into(), Value::from(self.id.to_string()));
        out.insert("owner".into(), Value::from(&*self.owner));
        out.insert("since".into(), Value::from(self.since()));
        if let Some(place) = &self.where_ {
            out.insert("where".into(), Value::clone(place));
        }
        out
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
        let mut out = Object::new();
        out.insert("by".into(), Value::from(&*self.by));
        out.insert("at".into(), Value::from(self.at()));
        out.insert("held_by".into(), Value::from(&*self.held_by));
        out.insert("event".into(), Value::from(self.event.to_string()));
        out
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stale {
    pub op: String,
    pub by: Arc<str>,
    pub at: String,
    pub claim: Option<String>,
}

impl Stale {
    pub fn to_value(&self) -> Object {
        let mut out = Object::new();
        out.insert("op".into(), Value::from(self.op.as_str()));
        out.insert("by".into(), Value::from(&*self.by));
        out.insert("at".into(), Value::from(self.at.as_str()));
        out.insert("claim".into(), Value::from(self.claim.clone()));
        out
    }
}
