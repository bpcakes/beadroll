use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{DONE, PARENT_CHILD, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Object};
use beadroll_core::op::OpName;
use beadroll_core::query::{GraphChange, OtherParents};
use beadroll_core::state::{Issue, State, Target};
use beadroll_store::Label;
use beadroll_sync::Emitter;

use super::super::publish::TrackedEmit;
use super::super::{
    Failure, IssueRef, Payload, Retryability, arg_texts, edge_data, encodable, ended_by,
    need_tracker, refuse_foreign_claim, remove_edge, split_args,
};
use super::{UpdateArgs, WrittenEdits};

pub(super) fn edits(
    (st, mut tx): (&State, Emitter<'_>),
    me: &Label,
    args: &UpdateArgs,
    targets: &[IssueRef],
    parent: Option<&IssueRef>,
    fields: &Payload,
    status: Option<&str>,
) -> Result<WrittenEdits, Failure> {
    need_tracker(st)?;
    let issues = targets
        .iter()
        .map(|target| target.resolve(st))
        .collect::<Result<Vec<_>, Failure>>()?;
    let new_parent: Option<EventId> = match parent {
        Some(parent) => Some(parent.resolve(st)?.uid()),
        None => None,
    };
    let change = Change {
        args,
        fields,
        status,
        new_parent,
        me,
    };
    let mut ended = Vec::new();
    let mut status_changed = Vec::new();
    let mut checked = HashSet::new();
    for issue in &issues {
        if !checked.insert(issue.uid()) {
            continue;
        }
        check(st, issue, &change)?;
        let ends = match status {
            Some(status::CLOSED) => issue.claim().is_some() || ended_by(issue, me),
            Some(status::OPEN) => issue.claim().is_some(),
            _ => false,
        };
        if ends {
            ended.push(issue.key().to_owned());
        }
        if status.is_some() {
            status_changed.push(issue.uid());
        }
    }
    let resolved: Vec<EventId> = issues.iter().map(|issue| issue.uid()).collect();
    let mut tracked = Vec::new();
    let mut edited = HashSet::new();
    for issue in &issues {
        if !edited.insert(issue.uid()) {
            continue;
        }
        if let Some(emitted) = edit(&mut tx, st, issue, &change)? {
            tracked.push(TrackedEmit {
                issue: issue.uid(),
                emitted,
            });
        }
    }
    Ok(WrittenEdits {
        ended,
        resolved,
        tracked,
        status_changed,
    })
}

struct Change<'a> {
    args: &'a UpdateArgs,
    fields: &'a Payload,
    status: Option<&'a str>,
    new_parent: Option<EventId>,
    me: &'a Label,
}

fn check(st: &State, issue: &Issue, change: &Change<'_>) -> Result<(), Failure> {
    let Change {
        args,
        status,
        new_parent,
        me,
        ..
    } = *change;
    if let Some(parent) = new_parent {
        let planned = GraphChange::Parent {
            child: issue.uid(),
            parent,
            others: OtherParents::Replaced,
        };
        if st.would_wait_for_itself(planned) {
            let mut failure = Failure::new(
                Code::Cycle,
                format!(
                    "{} cannot become a child of {}: it would wait for itself",
                    issue.key(),
                    st.target_key(&Target::Id(parent))
                ),
            )
            .with_retryable(Retryability::NotRetryable);
            if let Some(cycle) = st.cycle_witness(planned) {
                failure = failure
                    .with_details(Fields::new().with("cycle", cycle).into_value())
                    .with_hint("inspect the cycle path in `details.cycle` and adjust dependencies");
            }
            return Err(failure);
        }
    }
    if status.is_some() && !args.force {
        refuse_foreign_claim(issue, me)?;
    }
    Ok(())
}

fn edit(
    tx: &mut Emitter<'_>,
    st: &State,
    issue: &Issue,
    change: &Change<'_>,
) -> Result<Option<EventId>, Failure> {
    let Change {
        args,
        fields,
        status,
        new_parent,
        me,
    } = *change;
    let uid = issue.uid().to_string();
    if !fields.values.is_empty() {
        tx.emit(
            OpName::Set,
            Some(&uid),
            with("fields", fields.values.clone()),
            None,
        )?;
        encodable(fields.valid)?;
    }
    let mut tracked_close = None;
    match status {
        Some(status::CLOSED) => {
            let claim = issue
                .claim()
                .filter(|held| me.is(&held.owner))
                .map(|held| held.id.to_string());
            let named = claim.is_some();
            let data = Fields::new().with_some("claim", claim).into_object();
            let emitted = tx.emit(OpName::Close, Some(&uid), data, None)?;
            if named {
                tracked_close = Some(emitted);
            }
        }
        Some(status::OPEN) if DONE.contains(&issue.status()) || issue.claim().is_some() => {
            tx.emit(OpName::Reopen, Some(&uid), Object::new(), None)?;
        }
        Some(status) => {
            let changed = Fields::new().with("status", status).into_object();
            tx.emit(OpName::Set, Some(&uid), with("fields", changed), None)?;
        }
        None => {}
    }
    for (op, given) in [
        (OpName::LabelAdd, &args.add_label),
        (OpName::LabelRemove, &args.remove_label),
    ] {
        if !given.is_empty() {
            let mut named = split_args(given);
            if op == OpName::LabelRemove {
                let has = issue.labels();
                named.retain(|label| has.iter().any(|held| OsStr::new(held.as_str()) == label));
            }
            if !named.is_empty() {
                labels(tx, op, &uid, &named)?;
            }
        }
    }
    if let Some(set) = &args.set_labels {
        labels(
            tx,
            OpName::LabelSet,
            &uid,
            &split_args(std::slice::from_ref(set)),
        )?;
    }
    if let Some(parent) = new_parent {
        for edge in issue.deps().keys() {
            if edge.kind() == PARENT_CHILD {
                remove_edge(tx, st, issue, edge.to(), Some(edge.kind()))?;
            }
        }
        let edge = edge_data(&parent.to_string(), PARENT_CHILD);
        tx.emit(OpName::DepAdd, Some(&uid), edge, None)?;
    }
    Ok(tracked_close)
}

fn with(name: &str, value: Object) -> Object {
    Fields::new().with(name, value).into_object()
}

fn labels(tx: &mut Emitter<'_>, op: OpName, uid: &str, items: &[OsString]) -> Result<(), Failure> {
    let (items, valid) = arg_texts(items);
    let data = Fields::new().with("labels", items).into_object();
    tx.emit(op, Some(uid), data, None)?;
    encodable(valid)
}
