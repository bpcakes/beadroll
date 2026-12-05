use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{DONE, PARENT_CHILD, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::{GraphChange, OtherParents};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_store::Label;
use beadroll_sync::{Emitter, Mode, NetworkMode, coordinated, writing_state};

use super::ownership::{
    ClaimStep, blocked_notes, claim_note, command_signature, details, still_held,
};
use super::publish::{Published, publish_first};
use super::{
    ContentArgs, Context, Failure, Line, Outcome, Payload, StatusOf, Tone, arg_texts, edge_data,
    encodable, ended_by, field_args, holds_nothing, issue_line, need_tracker, refuse_foreign_claim,
    remove_edge, resolve_arg, split_args, view_of, view_of_written,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateKind {
    Changed,
    Empty,
}

pub(crate) struct UpdateArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) title: Option<OsString>,
    pub(crate) fields: ContentArgs,
    pub(crate) claim: bool,
    pub(crate) force: bool,
    pub(crate) add_label: Vec<OsString>,
    pub(crate) remove_label: Vec<OsString>,
    pub(crate) set_labels: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) asked: String,
}

pub(crate) fn update(ctx: &Context<'_>, args: &UpdateArgs) -> Result<Outcome, Failure> {
    if args.title.as_deref().is_some_and(holds_nothing) {
        return Err(Failure::new(Code::Validation, "a title cannot be empty"));
    }
    let mut fields = field_args(args.title.as_deref(), &args.fields, StatusOf::Update)?;
    let status = fields.values.shift_remove("status").map(|s| str_of(&s));
    if status.as_deref() == Some(status::TOMBSTONE) {
        return Err(Failure::new(
            Code::Validation,
            "use `bead delete` to tombstone an issue; it ends the claim as well",
        ));
    }
    let wants_claim = args.claim || status.as_deref() == Some(status::IN_PROGRESS);
    let status = status.filter(|named| named != status::IN_PROGRESS);
    refuse_undoing_itself(args, status.as_deref())?;
    let kind = if fields.values.is_empty()
        && status.is_none()
        && !wants_claim
        && split_args(&args.add_label).is_empty()
        && split_args(&args.remove_label).is_empty()
        && args.set_labels.is_none()
        && args.fields.parent.as_deref().is_none_or(OsStr::is_empty)
    {
        UpdateKind::Empty
    } else {
        UpdateKind::Changed
    };
    let mut notes = Vec::new();
    let mut written = None;
    let mut check_held = false;
    let ended = if wants_claim {
        let step = ClaimStep {
            actor: ctx.actor,
            keys: &args.ids,
            takeover: None,
        };
        let mut request = Object::new();
        request.insert("fields".into(), Value::from(fields.values.clone()));
        request.insert("status".into(), Value::from(status.clone()));
        let request = Value::from(request);
        let signature = command_signature(ctx.actor, &args.asked, Some(&request));
        let mut ended = Vec::new();
        let mode = coordinated(
            ctx.ws,
            ctx.actor,
            args.network,
            args.remote.as_deref(),
            &signature,
            |tx, mode| -> Result<Mode, Failure> {
                let mode = step.run(tx, mode)?;
                let me = ctx.actor.label(tx.replica());
                let mut attempt = tx.attempt();
                ended.extend(edits(
                    attempt.lend()?,
                    &me,
                    args,
                    &fields,
                    status.as_deref(),
                )?);
                Ok(mode)
            },
        )?;
        if mode == Mode::Offline {
            notes.push(format!("claim is {}", claim_note(Mode::Offline)));
        }
        check_held = mode != Mode::Offline && status.as_deref() != Some(status::CLOSED);
        ended
    } else {
        let (ended, state) = writing_state(ctx.ws, ctx.actor, |tx| {
            let me = ctx.actor.label(tx.replica());
            edits(tx.lend()?, &me, args, &fields, status.as_deref())
        })?;
        written = state;
        ended
    };
    let (written, warning) = if ended.is_empty() {
        (written, None)
    } else {
        match publish_first(ctx.ws, args.network, args.remote.as_deref(), written) {
            Published::Unsent { held, warning } => (held, warning),
            Published::Exchanged { warning } => (None, warning),
        }
    };
    let st = match written {
        Some(written) => view_of_written(ctx.ws, written, &args.ids)?,
        None => view_of(ctx.ws, &args.ids)?,
    };
    if check_held {
        still_held(ctx, &st, &args.ids)?;
    }
    let mut result = details(&st, &args.ids)?;
    if wants_claim && ctx.output == super::OutputMode::Human {
        notes.extend(blocked_notes(&st, &result));
    }
    let lines = answer(&mut result, kind, notes, warning.clone());
    let result = Value::from(result);
    let outcome = Outcome::new(result, lines).answered_from(st);
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

fn refuse_undoing_itself(args: &UpdateArgs, status: Option<&str>) -> Result<(), Failure> {
    if args.claim && status == Some(status::OPEN) {
        return Err(Failure::new(
            Code::Validation,
            "--claim with --status open would end the claim it takes: claim the issue, or reopen it",
        ));
    }
    if args.set_labels.is_some() && !(args.add_label.is_empty() && args.remove_label.is_empty()) {
        return Err(Failure::new(
            Code::Usage,
            "--set-labels replaces the labels: give it alone, or --add-label and --remove-label",
        ));
    }
    Ok(())
}

fn answer(
    result: &mut [Object],
    kind: UpdateKind,
    mut notes: Vec<String>,
    warning: Option<String>,
) -> Vec<Line> {
    if kind == UpdateKind::Empty {
        for item in result.iter_mut() {
            item.insert(
                "unchanged".into(),
                Value::from("nothing to update was given"),
            );
        }
        notes.push(
            "nothing to update was given: name a field, --status, a label or --parent \
             (bead update --help)"
                .to_owned(),
        );
    }
    let done = match kind {
        UpdateKind::Empty => "Unchanged",
        UpdateKind::Changed => "Updated",
    };
    let mut lines: Vec<Line> = result
        .iter()
        .map(|item| Line::from(issue_line(done, item)))
        .collect();
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    if let Some(warning) = warning {
        for item in result.iter_mut() {
            item.insert("unpublished".into(), Value::from(warning.as_str()));
        }
        lines.push(Line::toned(Tone::Warning, warning));
    }
    lines
}

fn edits(
    (st, mut tx): (&State, Emitter<'_>),
    me: &Label,
    args: &UpdateArgs,
    fields: &Payload,
    status: Option<&str>,
) -> Result<Vec<String>, Failure> {
    need_tracker(st)?;
    let targets = args
        .ids
        .iter()
        .map(|key| resolve_arg(st, key))
        .collect::<Result<Vec<_>, Failure>>()?;
    let new_parent: Option<EventId> = match args.fields.parent.as_deref().filter(|p| !p.is_empty())
    {
        Some(key) => Some(resolve_arg(st, key)?.uid()),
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
    for issue in &targets {
        check(st, issue, &change)?;
        let ends = match status {
            Some(status::CLOSED) => issue.claim().is_some() || ended_by(issue, me),
            Some(status::OPEN) => issue.claim().is_some(),
            _ => false,
        };
        if ends {
            ended.push(issue.key().to_owned());
        }
    }
    for issue in &targets {
        edit(&mut tx, st, issue, &change)?;
    }
    Ok(ended)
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
    if let Some(parent) = new_parent
        && st.would_wait_for_itself(GraphChange::Parent {
            child: issue.uid(),
            parent,
            others: OtherParents::Replaced,
        })
    {
        return Err(Failure::new(
            Code::Cycle,
            format!(
                "{} cannot become a child of {}: it would wait for itself",
                issue.key(),
                st.key_of(&parent.to_string())
            ),
        ));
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
) -> Result<(), Failure> {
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
    match status {
        Some(status::CLOSED) => {
            let mut data = Object::new();
            if let Some(held) = issue.claim().filter(|held| me.is(&held.owner)) {
                data.insert("claim".into(), Value::from(held.id.to_string()));
            }
            tx.emit(OpName::Close, Some(&uid), data, None)?;
        }
        Some(status::OPEN) if DONE.contains(&issue.status()) || issue.claim().is_some() => {
            tx.emit(OpName::Reopen, Some(&uid), Object::new(), None)?;
        }
        Some(status) => {
            let mut changed = Object::new();
            changed.insert("status".into(), Value::from(status));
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
    Ok(())
}

fn with(name: &str, value: Object) -> Object {
    let mut out = Object::new();
    out.insert(name.into(), Value::from(value));
    out
}

fn labels(tx: &mut Emitter<'_>, op: OpName, uid: &str, items: &[OsString]) -> Result<(), Failure> {
    let (items, valid) = arg_texts(items);
    let mut data = Object::new();
    data.insert("labels".into(), Value::from(items));
    tx.emit(op, Some(uid), data, None)?;
    encodable(valid)
}
