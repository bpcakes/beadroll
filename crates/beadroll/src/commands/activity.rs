use std::collections::HashMap;

use beadroll_core::code::Code;
use beadroll_core::event::BLOCKS;
use beadroll_core::id::EventId;
use beadroll_core::journal::Event;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::op::{DepRemoval, Op};
use beadroll_core::recap::decode_cursor;
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::State;
use beadroll_core::text::str_of;
use beadroll_store::{ViewError, Workspace, load_journal};

use super::Failure;

pub(super) fn load_snapshot(ws: &Workspace) -> Result<Snapshot, Failure> {
    Ok(Snapshot::from_journal(load_journal(ws)?).map_err(ViewError::KeySpace)?)
}

pub(super) fn parse_cursor(text: &str) -> Result<Vec<EventId>, Failure> {
    decode_cursor(text).map_err(|error| Failure::new(Code::Validation, error.to_string()))
}

pub(super) fn check_cursor_known(frontier: &[EventId], placed: &[EventId]) -> Result<(), Failure> {
    let unknown: Vec<EventId> = frontier
        .iter()
        .copied()
        .filter(|id| placed.binary_search(id).is_err())
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let sample: Vec<String> = unknown.iter().take(3).map(EventId::to_string).collect();
    let suffix = if unknown.len() > sample.len() {
        format!(", +{} more", unknown.len() - sample.len())
    } else {
        String::new()
    };
    Err(Failure::new(
        Code::Validation,
        format!(
            "cursor names {} event(s) not present in this local tracker ({}{suffix})",
            unknown.len(),
            sample.join(", "),
        ),
    )
    .with_hint("run `bead sync` (or pass `--sync` to `bead diff`) before using this cursor")
    .with_details(
        Fields::new()
            .with(
                "unknown_events",
                unknown
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
            )
            .into_value(),
    ))
}

pub(super) struct EventSummaries<'a> {
    state: &'a State,
    integrity: HashMap<EventId, &'a str>,
}

pub(super) struct EventSummary {
    pub(super) text: String,
    pub(super) commit: Value,
    pub(super) ignored: bool,
}

impl<'a> EventSummaries<'a> {
    pub(super) fn new(state: &'a State) -> Self {
        let integrity = state
            .integrity()
            .iter()
            .filter_map(|entry| Some((entry.event?, entry.problem.as_str())))
            .collect();
        Self { state, integrity }
    }

    pub(super) fn describe(&self, event: &Event) -> EventSummary {
        let reason = self.ignored_reason(event);
        EventSummary {
            ignored: reason.is_some(),
            text: reason.unwrap_or_else(|| summary(event.op(), self.state)),
            commit: event_commit(event),
        }
    }

    fn ignored_reason(&self, event: &Event) -> Option<String> {
        if let Some(problem) = self.integrity.get(&event.id()).copied() {
            return Some(format!("ignored ({problem})"));
        }
        let hydrated = event
            .issue()
            .and_then(|target| self.state.target(target))
            .and_then(|issue| issue.hydrated().ok())?;
        if hydrated.is_stale(event.id()) {
            return Some(format!(
                "ignored (stale {}: claim was superseded)",
                event.op().name()
            ));
        }
        if let Some(lost) = hydrated
            .lost_claims()
            .iter()
            .find(|lost| lost.event == event.id())
        {
            return Some(format!("ignored (claim lost to {})", lost.held_by));
        }
        None
    }
}

pub(super) fn event_commit(event: &Event) -> Value {
    event
        .place()
        .and_then(|place| place.get("commit"))
        .cloned()
        .unwrap_or(Value::Null)
}

pub(super) fn summary(op: &Op, st: &State) -> String {
    let why = |what: &str, reason: Option<&str>| match reason.filter(|r| !r.is_empty()) {
        Some(reason) => format!("{what}: {reason}"),
        None => what.to_owned(),
    };
    match op {
        Op::Create(create) if create.imported => "create (imported)".to_owned(),
        Op::Set(fields) => {
            let fields: Vec<String> = (fields.iter())
                .map(|(field, value)| {
                    let value =
                        json::write(value, Format::SPACED).unwrap_or_else(|_| str_of(value));
                    format!("{}={value}", field.name())
                })
                .collect();
            format!("set {}", fields.join(", "))
        }
        Op::Comment { text, .. } => format!("comment: {text}"),
        Op::Claim(claim) => {
            let what = if claim.provisional() {
                "claim (provisional)"
            } else if claim.takeover_of().is_some() {
                "takeover"
            } else {
                "claim"
            };
            why(what, claim.reason.as_deref())
        }
        Op::Release(ending) | Op::Close(ending) | Op::Delete(ending) => {
            why(op.name(), ending.reason.as_deref())
        }
        Op::Reopen { reason } => why(op.name(), reason.as_deref()),
        Op::DepAdd { to, kind, .. } => {
            let kind = kind.as_deref().filter(|k| !k.is_empty()).unwrap_or(BLOCKS);
            format!("dep_add {kind} {}", st.target_key(to))
        }
        Op::DepRemove { target, kind } => {
            let shown = match target {
                DepRemoval::Key(key) => key.as_str().into(),
                DepRemoval::To(to) => st.target_key(to),
                DepRemoval::MissingTarget => "?".into(),
            };
            let kind = kind.as_deref().unwrap_or("every type");
            format!("dep_remove {kind} {shown}")
        }
        Op::LabelAdd(labels) | Op::LabelRemove(labels) | Op::LabelSet(labels) => {
            format!("{} {}", op.name(), labels.join(", "))
        }
        _ => op.name().to_owned(),
    }
}
