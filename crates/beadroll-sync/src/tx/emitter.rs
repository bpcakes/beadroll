use std::collections::HashMap;

use beadroll_core::event::{FORMAT, MAX_NESTING, event_problem, payload_problem, write_problem};
use beadroll_core::id::EventId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::projection::Record;
use beadroll_core::state::State;
use beadroll_core::time::MAX_MILLIS;
use beadroll_store::{Workspace, encode_events};

use super::attempt::Route;
use super::heads::Heads;
use super::{Minted, OWNERSHIP};
use crate::error::Error;

#[derive(Debug)]
pub struct Emitter<'t> {
    pub(super) ws: &'t Workspace,
    pub(super) actor: &'t Value,
    pub(super) replica: &'t str,
    pub(super) heads: &'t mut Heads,
    pub(super) emitted: &'t mut Vec<Record>,
    pub(super) created: &'t mut HashMap<EventId, usize>,
    pub(super) waits: &'t mut bool,
    pub(super) predecessor: &'t mut Option<EventId>,
    pub(super) predecessor_waits: bool,
    pub(super) broken: bool,
    pub(super) place: &'t Option<Value>,
    pub(super) ownership: &'t mut Vec<Value>,
    pub(super) route: Route,
    pub(super) writable: bool,
    pub(super) known: Option<Made<'t>>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Made<'s> {
    pub(super) state: Option<&'s State>,
    pub(super) applied: usize,
}

pub(crate) fn names_parent(op: OpName, data: &Object) -> bool {
    op == OpName::Create && data.contains_key("parent")
}

pub(crate) fn parent_problem(
    made: Made<'_>,
    created: &HashMap<EventId, usize>,
    op: OpName,
    data: &Object,
) -> Result<(), Error> {
    if op != OpName::Create {
        return Ok(());
    }
    let Some(parent) = data.get("parent") else {
        return Ok(());
    };
    let issue = (parent.as_str()).and_then(EventId::parse);
    let held = issue.is_some_and(|issue| {
        (made.state).is_some_and(|st| st.issue(issue).is_some())
            || created.get(&issue).is_some_and(|at| *at >= made.applied)
    });
    if held {
        return Ok(());
    }
    let named = parent.as_str().unwrap_or("a value that is no id");
    Err(Error::Validation(format!(
        "a create's parent must be an issue of this tracker, not {named}"
    )))
}

impl Emitter<'_> {
    pub fn mint(&self) -> Minted {
        Minted::new(self.ws)
    }

    pub fn emit(
        &mut self,
        op: OpName,
        issue: Option<&str>,
        data: Object,
        event_id: Option<Minted>,
    ) -> Result<EventId, Error> {
        if let Some(known) = self.known
            && names_parent(op, &data)
        {
            parent_problem(known, self.created, op, &data)?;
        }
        let (order, lane) = if !OWNERSHIP.contains(&op) && self.route == Route::Journal {
            (JournalOrder::Sequenced, Route::Journal)
        } else {
            (JournalOrder::Attempt, Route::Attempt)
        };
        let parent = (names_parent(op, &data))
            .then(|| {
                data.get("parent")
                    .and_then(Value::as_str)
                    .and_then(EventId::parse)
            })
            .flatten();
        if !self.heads.admits(lane) {
            return Err(Error::Validation(
                "a record of the journal must come before this command's ownership attempt: \
                 emit it through the attempt, or before it"
                    .to_owned(),
            ));
        }
        let heads = self.heads.ids();
        let parent = parent.filter(|parent| !heads.contains(parent));
        let predecessor = (*self.predecessor)
            .filter(|predecessor| order == JournalOrder::Sequenced && parent != Some(*predecessor));
        let id = event_id.unwrap_or_else(|| self.mint()).into_id();
        let emitted =
            EventId::parse(&id).ok_or_else(|| Error::Validation("id is not a UUID".to_owned()))?;
        if emitted.millis() > MAX_MILLIS {
            return Err(Error::Validation(
                "the clock is beyond the year 2100; fix it before writing".to_owned(),
            ));
        }
        let deps: Vec<Value> = (heads.iter().chain(&predecessor).chain(&parent))
            .map(|id| Value::from(id.to_string()))
            .collect();
        let issue = issue.filter(|issue| !issue.is_empty()).unwrap_or(&id);
        let event = Fields::new()
            .with("v", FORMAT)
            .with("id", id.as_str())
            .with("replica", self.replica)
            .with("deps", Value::Array(deps))
            .with("actor", self.actor.clone())
            .with("op", op.as_str())
            .with("issue", issue)
            .with("data", data)
            .with_some("where", self.place.clone())
            .into_value();
        if let Some(problem) = event_problem(&event)
            .or_else(|| payload_problem(&event))
            .or_else(|| write_problem(&event))
        {
            return Err(Error::Validation(problem));
        }
        if event.deeper_than(MAX_NESTING) {
            return Err(Error::Validation(format!(
                "data nests more than {MAX_NESTING} levels deep"
            )));
        }
        encode_events(std::slice::from_ref(&event))?;
        if !self.writable {
            return Err(Error::Validation("text is not valid UTF-8".to_owned()));
        }
        if order == JournalOrder::Attempt {
            self.ownership.push(event.clone());
        }
        self.heads.emitted(emitted, lane);
        self.emitted.push(Record {
            value: event,
            replica: self.replica.to_owned(),
            origin: String::new(),
            order,
        });
        if order == JournalOrder::Sequenced && self.predecessor.take().is_some() {
            *self.waits |= self.predecessor_waits;
        }
        if op == OpName::Create
            && !*self.waits
            && !(self.broken && order == JournalOrder::Sequenced)
        {
            self.created.insert(emitted, self.emitted.len() - 1);
        }
        Ok(emitted)
    }
}
