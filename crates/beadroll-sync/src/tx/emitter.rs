use std::collections::HashMap;

use beadroll_core::configuration::WhereCapture;
use beadroll_core::event::{FORMAT, MAX_NESTING, event_problem, payload_problem, write_problem};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::projection::Record;
use beadroll_core::state::State;
use beadroll_core::time::MAX_MILLIS;
use beadroll_store::{Workspace, encode_events};

use super::heads::Heads;
use super::materialized::Materialized;
use super::{Minted, OWNERSHIP, OwnershipAttempt};
use crate::AttemptEvent;
use crate::error::Error;
use crate::receipts::attempt_dep;

#[derive(Debug)]
pub struct Emitter<'t> {
    pub(super) ws: &'t Workspace,
    pub(super) actor: &'t Value,
    pub(super) replica: ReplicaId,
    pub(super) heads: &'t mut Heads,
    pub(super) emitted: &'t mut Vec<Record>,
    pub(super) created: &'t mut HashMap<EventId, usize>,
    pub(super) waits: &'t mut bool,
    pub(super) predecessor: &'t mut Option<EventId>,
    pub(super) predecessor_waits: bool,
    pub(super) broken: bool,
    pub(super) place: &'t Option<Value>,
    pub(super) ownership: &'t mut OwnershipAttempt,
    pub(super) order: JournalOrder,
    pub(super) writable: bool,
    pub(super) materialized: &'t Materialized,
}

pub(super) fn named_parent(op: OpName, data: &Object) -> Option<&Value> {
    if op == OpName::Create {
        data.get("parent")
    } else {
        None
    }
}

pub(super) fn checked_parent(
    parent: &Value,
    state: Option<&State>,
    applied: usize,
    created: &HashMap<EventId, usize>,
) -> Result<EventId, Error> {
    if let Some(issue) = parent.as_str().and_then(EventId::parse)
        && (state.is_some_and(|st| st.issue(issue).is_some())
            || created.get(&issue).is_some_and(|at| *at >= applied))
    {
        return Ok(issue);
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
        issue: Option<EventId>,
        data: Object,
        event_id: Option<Minted>,
    ) -> Result<EventId, Error> {
        self.emit_at(op, issue, data, event_id, self.place.clone())
    }

    pub fn emit_at(
        &mut self,
        op: OpName,
        issue: Option<EventId>,
        data: Object,
        event_id: Option<Minted>,
        place: Option<Value>,
    ) -> Result<EventId, Error> {
        let parent = named_parent(op, &data)
            .map(|parent| {
                checked_parent(
                    parent,
                    self.materialized.state().ok(),
                    self.materialized.applied(),
                    self.created,
                )
            })
            .transpose()?;
        let order = if OWNERSHIP.contains(&op) {
            JournalOrder::Attempt
        } else {
            self.order
        };
        if !self.heads.admits(order) {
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
        let emitted = event_id.unwrap_or_else(|| self.mint()).into_id();
        if emitted.millis() > MAX_MILLIS {
            return Err(Error::Validation(
                "the clock is beyond the year 2100; fix it before writing".to_owned(),
            ));
        }
        let deps: Vec<Value> = (heads.iter().chain(&predecessor).chain(&parent))
            .copied()
            .map(Value::from)
            .collect();
        let issue = issue.unwrap_or(emitted);
        let place =
            place.filter(|_| self.ws.config.where_capture() != Some(WhereCapture::Disabled));
        let event = Fields::new()
            .with("v", FORMAT)
            .with("id", emitted)
            .with("replica", self.replica)
            .with("deps", Value::Array(deps))
            .with("actor", self.actor.clone())
            .with("op", op.as_str())
            .with("issue", issue)
            .with("data", data)
            .with_some("where", place)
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
            let dep = attempt_dep(op, event.get("data"));
            self.ownership.push(
                AttemptEvent {
                    id: emitted,
                    op,
                    issue,
                    dep,
                },
                event.clone(),
            );
        }
        self.heads.emitted(emitted, order);
        self.emitted.push(Record {
            value: event,
            replica: self.replica.to_string(),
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
