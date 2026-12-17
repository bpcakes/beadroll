use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::label::{StateAssignment, belongs_to_dimension};
use beadroll_core::op::OpName;
use beadroll_core::text::strip;
use beadroll_store::view_after_write;
use beadroll_sync::{NetworkMode, writing_state};

use super::publish::{VerifySpec, publish_and_verify};
use super::show::ShownItem;
use super::{Context, Failure, Line, Lookup, Reply, Tone, need_tracker, resolve_uid, text};

pub(crate) struct SetStateArgs {
    pub(crate) id: OsString,
    pub(crate) state: OsString,
    pub(crate) reason: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) lookup: Lookup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Placed,
    Waiting,
}

enum PostSync {
    Matched,
    MultiValue(Vec<String>),
    StillSetAfterClear(Vec<String>),
    ChangedConcurrently(Vec<String>),
}

impl PostSync {
    fn assess(
        placement: Placement,
        assignment: &StateAssignment,
        current_dim: Vec<String>,
    ) -> Self {
        if placement == Placement::Waiting {
            return Self::Matched;
        }
        match assignment.target_label() {
            Some(wanted) => {
                if current_dim.len() > 1 {
                    Self::MultiValue(current_dim)
                } else if current_dim.as_slice() == [wanted] {
                    Self::Matched
                } else {
                    Self::ChangedConcurrently(current_dim)
                }
            }
            None => {
                if current_dim.is_empty() {
                    Self::Matched
                } else {
                    Self::StillSetAfterClear(current_dim)
                }
            }
        }
    }

    fn conflict_values(&self) -> Vec<String> {
        match self {
            Self::Matched => Vec::new(),
            Self::MultiValue(values)
            | Self::StillSetAfterClear(values)
            | Self::ChangedConcurrently(values) => values.clone(),
        }
    }

    fn diverged(&self) -> Option<bool> {
        (!matches!(self, Self::Matched)).then_some(true)
    }

    fn warning_line(&self, key: &str, assignment: &StateAssignment) -> Option<String> {
        let dim = &assignment.dimension;
        match self {
            Self::Matched => None,
            Self::MultiValue(values) => Some(format!(
                "! {key}: dimension '{dim}' has concurrent values after sync ({}); run `bead \
                 set-state {key} {dim}=VALUE` to settle",
                values.join(", "),
            )),
            Self::StillSetAfterClear(values) => Some(format!(
                "! {key}: dimension '{dim}' still has {} after sync ({}) from a concurrent \
                 update; run `bead set-state {key} {dim}=` to clear",
                if values.len() == 1 {
                    "a value"
                } else {
                    "values"
                },
                values.join(", "),
            )),
            Self::ChangedConcurrently(values) => {
                let wanted = assignment.value.as_deref().unwrap_or_default();
                if values.is_empty() {
                    Some(format!(
                        "! {key}: dimension '{dim}' was cleared concurrently during sync; run \
                         `bead set-state {key} {dim}={wanted}` to re-apply"
                    ))
                } else {
                    Some(format!(
                        "! {key}: dimension '{dim}' changed concurrently during sync ({}); run \
                         `bead set-state {key} {dim}={wanted}` to re-apply",
                        values.join(", "),
                    ))
                }
            }
        }
    }
}

struct AppliedState {
    uid: EventId,
    removed: Vec<String>,
    added: Option<String>,
    commented: bool,
    emitted: Vec<EventId>,
}

struct SetStateResult {
    shown: ShownItem,
    dimension: String,
    value: Option<String>,
    removed: Vec<String>,
    added: Option<String>,
    conflict_values: Vec<String>,
    diverged: Option<bool>,
    waiting: Option<bool>,
    unchanged: Option<&'static str>,
    publish_warning: Option<String>,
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
            .with_non_empty("conflict_values", result.conflict_values)
            .with_some("diverged", result.diverged)
            .with_some("waiting", result.waiting)
            .with_some("unchanged", result.unchanged)
            .with_some("publish_warning", result.publish_warning)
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
    let (applied, written) = write_state(ctx, &target, &assignment, reason.as_deref())?;
    let (st, warning, published_itself) = if applied.emitted.is_empty() {
        (
            view_after_write(ctx.ws, written, &[applied.uid])?,
            None,
            false,
        )
    } else {
        let spec = VerifySpec {
            hydrate: &[applied.uid],
            ..VerifySpec::default()
        };
        let mut verified = publish_and_verify(ctx.ws, args.network, None, written, &spec)?;
        let warning = verified.warning().map(str::to_owned);
        let st = verified.state_for(ctx.ws, &[applied.uid])?;
        (st, warning, true)
    };
    let outcome = build_reply(st, assignment, applied, warning)?;
    if published_itself {
        outcome.published_itself(ctx.ws)
    } else {
        Ok(outcome)
    }
}

fn write_state(
    ctx: &Context<'_>,
    target: &super::IssueRef,
    assignment: &StateAssignment,
    reason: Option<&str>,
) -> Result<(AppliedState, Option<beadroll_core::state::State>), Failure> {
    let target_label = assignment.target_label();
    writing_state(ctx.ws, ctx.actor, |tx| {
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
                // Emit a fresh LabelAdd whenever settling drift or switching values so
                // concurrent resolutions on another replica cannot retract both tags.
                let already_sole = removed.is_empty() && existing.iter().any(|l| l == wanted);
                let added = (!already_sole).then(|| wanted.clone());
                (removed, added)
            }
            None => (existing, None),
        };
        let mut emitted = Vec::new();
        // Emit LabelAdd before LabelRemove so an interrupted append retains a visible
        // multi-value conflict rather than silently clearing the dimension.
        if let Some(label) = &to_add {
            let data = Fields::new()
                .with("labels", vec![label.clone()])
                .into_object();
            emitted.push(tx.emit(OpName::LabelAdd, Some(uid), data, None)?);
        }
        if !to_remove.is_empty() {
            let data = Fields::new()
                .with("labels", to_remove.clone())
                .into_object();
            emitted.push(tx.emit(OpName::LabelRemove, Some(uid), data, None)?);
        }
        let commented = if let Some(message) = reason {
            let data = Fields::new().with("text", message).into_object();
            emitted.push(tx.emit(OpName::Comment, Some(uid), data, None)?);
            true
        } else {
            false
        };
        Ok::<_, Failure>(AppliedState {
            uid,
            removed: to_remove,
            added: to_add,
            commented,
            emitted,
        })
    })
}

fn build_reply(
    st: beadroll_core::state::State,
    assignment: StateAssignment,
    applied: AppliedState,
    warning: Option<String>,
) -> Result<Reply, Failure> {
    let issue = resolve_uid(&st, applied.uid)?;
    let hydrated = issue.hydrated()?;
    let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
    let key = shown.detail.id.clone();
    let title = shown.detail.title_text();
    let placement = if applied.emitted.iter().any(|id| st.pending().contains(id)) {
        Placement::Waiting
    } else {
        Placement::Placed
    };
    let current_dim: Vec<String> = issue
        .labels()
        .iter()
        .filter(|label| belongs_to_dimension(label, &assignment.dimension))
        .cloned()
        .collect();
    let post_sync = PostSync::assess(placement, &assignment, current_dim);
    let conflict_values = post_sync.conflict_values();
    let diverged = post_sync.diverged();
    let changed = !applied.removed.is_empty() || applied.added.is_some();
    let unchanged = (!changed && !applied.commented).then_some(match &assignment.value {
        Some(_) => "dimension already set to this value",
        None => "dimension is not set",
    });
    let mut lines = vec![Line::from(human_line(
        &key,
        &title,
        &assignment,
        &applied,
        placement,
        &post_sync,
    ))];
    if placement == Placement::Waiting {
        lines.push(Line::toned(
            Tone::Warning,
            format!(
                "! {key}: change recorded but waiting for missing causal dependencies (see `bead \
                 info`)"
            ),
        ));
    }
    if let Some(note) = post_sync.warning_line(&key, &assignment) {
        lines.push(Line::toned(Tone::Warning, note));
    }
    if let Some(warning) = &warning {
        lines.push(Line::toned(Tone::Warning, warning.clone()));
    }
    let result = SetStateResult {
        shown,
        dimension: assignment.dimension,
        value: assignment.value,
        removed: applied.removed,
        added: applied.added,
        conflict_values,
        diverged,
        waiting: (placement == Placement::Waiting).then_some(true),
        unchanged,
        publish_warning: warning,
    };
    Ok(Reply::new(result, lines).answered_from(st))
}

fn human_line(
    key: &str,
    title: &str,
    assignment: &StateAssignment,
    applied: &AppliedState,
    placement: Placement,
    post_sync: &PostSync,
) -> String {
    let dim = &assignment.dimension;
    if placement == Placement::Waiting {
        return match &assignment.value {
            Some(value) => format!("Recorded {dim}={value} on {key}: {title} (waiting)"),
            None => format!("Recorded clearing {dim} on {key}: {title} (waiting)"),
        };
    }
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
                match post_sync {
                    PostSync::Matched => {
                        format!(
                            "Set {dim}={value} on {key}: {title} (already set; comment recorded)"
                        )
                    }
                    PostSync::MultiValue(values) => format!(
                        "Recorded comment on {key}: {title} ({dim} has concurrent values after \
                         sync: {})",
                        values.join(", ")
                    ),
                    PostSync::ChangedConcurrently(values) if values.is_empty() => format!(
                        "Recorded comment on {key}: {title} ({dim} cleared concurrently during \
                         sync)"
                    ),
                    PostSync::ChangedConcurrently(values)
                    | PostSync::StillSetAfterClear(values) => {
                        format!(
                            "Recorded comment on {key}: {title} ({dim} changed concurrently to {})",
                            values.join(", ")
                        )
                    }
                }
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
                match post_sync {
                    PostSync::Matched => {
                        format!("Cleared {dim} on {key}: {title} (not set; comment recorded)")
                    }
                    PostSync::StillSetAfterClear(values)
                    | PostSync::MultiValue(values)
                    | PostSync::ChangedConcurrently(values) => {
                        format!(
                            "Recorded comment on {key}: {title} ({dim} set concurrently to {})",
                            values.join(", ")
                        )
                    }
                }
            } else {
                format!("Unchanged {key}: {dim} is not set")
            }
        }
    }
}
