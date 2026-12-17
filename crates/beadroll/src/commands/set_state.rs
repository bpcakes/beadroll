use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::label::{StateAssignment, belongs_to_dimension};
use beadroll_core::op::OpName;
use beadroll_core::text::strip;
use beadroll_store::view_after_write;
use beadroll_sync::writing_state;

use super::show::ShownItem;
use super::{Context, Failure, Line, Lookup, Reply, need_tracker, resolve_uid, text};

pub(crate) struct SetStateArgs {
    pub(crate) id: OsString,
    pub(crate) state: OsString,
    pub(crate) reason: Option<OsString>,
    pub(crate) lookup: Lookup,
}

struct AppliedState {
    uid: EventId,
    removed: Vec<String>,
    added: Option<String>,
    commented: bool,
}

struct SetStateResult {
    shown: ShownItem,
    dimension: String,
    value: Option<String>,
    removed: Vec<String>,
    added: Option<String>,
    unchanged: Option<&'static str>,
}

impl From<SetStateResult> for Value {
    fn from(result: SetStateResult) -> Value {
        result
            .shown
            .into_fields()
            .with("dimension", result.dimension)
            .with("value", result.value)
            .with("removed", result.removed)
            .with_some("added", result.added)
            .with_some("unchanged", result.unchanged)
            .into_value()
    }
}

pub(crate) fn set_state(ctx: &Context<'_>, args: &SetStateArgs) -> Result<Reply, Failure> {
    let target = args.lookup.parse(&args.id)?;
    let raw_state = text(&args.state)?;
    let assignment = StateAssignment::parse(&raw_state)
        .map_err(|error| Failure::new(Code::Validation, error.to_string()))?;
    let reason = match &args.reason {
        Some(raw) => {
            let message = text(raw)?;
            if strip(&message).is_empty() {
                return Err(Failure::new(Code::Validation, "--reason cannot be empty"));
            }
            Some(message)
        }
        None => None,
    };
    let target_label = assignment.target_label();
    let (applied, written) = writing_state(ctx.ws, ctx.actor, |tx| {
        let (uid, existing) = {
            let st = tx.state()?;
            need_tracker(st)?;
            let issue = target.resolve(st)?;
            let existing: Vec<String> = issue
                .labels()
                .iter()
                .filter(|label| belongs_to_dimension(label, &assignment.dimension))
                .cloned()
                .collect();
            (issue.uid(), existing)
        };
        let (to_remove, to_add) = match &target_label {
            Some(wanted) => {
                let removed: Vec<String> = existing
                    .iter()
                    .filter(|label| *label != wanted)
                    .cloned()
                    .collect();
                let added = (!existing.iter().any(|label| label == wanted)).then(|| wanted.clone());
                (removed, added)
            }
            None => (existing, None),
        };
        if !to_remove.is_empty() {
            let data = Fields::new()
                .with("labels", to_remove.clone())
                .into_object();
            tx.emit(OpName::LabelRemove, Some(uid), data, None)?;
        }
        if let Some(label) = &to_add {
            let data = Fields::new()
                .with("labels", vec![label.clone()])
                .into_object();
            tx.emit(OpName::LabelAdd, Some(uid), data, None)?;
        }
        let commented = if let Some(message) = &reason {
            let data = Fields::new().with("text", message.as_str()).into_object();
            tx.emit(OpName::Comment, Some(uid), data, None)?;
            true
        } else {
            false
        };
        Ok::<_, Failure>(AppliedState {
            uid,
            removed: to_remove,
            added: to_add,
            commented,
        })
    })?;
    let st = view_after_write(ctx.ws, written, &[applied.uid])?;
    let issue = resolve_uid(&st, applied.uid)?;
    let hydrated = issue.hydrated()?;
    let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
    let key = shown.detail.id.clone();
    let title = shown.detail.title_text();
    let changed = !applied.removed.is_empty() || applied.added.is_some();
    let unchanged = (!changed && !applied.commented).then_some(match &assignment.value {
        Some(_) => "dimension already set to this value",
        None => "dimension is not set",
    });
    let line = human_line(&key, &title, &assignment, &applied);
    let result = SetStateResult {
        shown,
        dimension: assignment.dimension,
        value: assignment.value,
        removed: applied.removed,
        added: applied.added,
        unchanged,
    };
    Ok(Reply::new(result, vec![Line::from(line)]).answered_from(st))
}

fn human_line(
    key: &str,
    title: &str,
    assignment: &StateAssignment,
    applied: &AppliedState,
) -> String {
    let dim = &assignment.dimension;
    match &assignment.value {
        Some(value) => {
            if !applied.removed.is_empty() {
                format!(
                    "Set {dim}={value} on {key}: {title} (replaced {})",
                    applied.removed.join(", ")
                )
            } else if applied.added.is_some() {
                format!("Set {dim}={value} on {key}: {title}")
            } else if applied.commented {
                format!("Set {dim}={value} on {key}: {title} (already set; comment recorded)")
            } else {
                format!("Unchanged {key}: {dim} is already {value}")
            }
        }
        None => {
            if !applied.removed.is_empty() {
                format!(
                    "Cleared {dim} on {key}: {title} (removed {})",
                    applied.removed.join(", ")
                )
            } else if applied.commented {
                format!("Cleared {dim} on {key}: {title} (not set; comment recorded)")
            } else {
                format!("Unchanged {key}: {dim} is not set")
            }
        }
    }
}
