mod edit;
mod write;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::op::OpName;
use beadroll_core::state::State;
use beadroll_core::text::str_of;
use beadroll_store::{view_selecting, view_written_selecting};
use beadroll_sync::{Accepted, CoordinatedOrigin, NetworkMode};

use self::edit::edits;
use super::ownership::{blocked_notes, map_details, retire_on_delivery, still_held_or_retire};
use super::publish::{
    DisputedCheck, SupersededBy, TrackedEmit, VerifySpec, classify_superseded, publish_and_verify,
};
use super::show::ShownItem;
use super::{
    AnswerPolicy, ContentArgs, Context, Failure, IssueRef, Line, Lookup, Outcome, Payload,
    StatusOf, Tone, coordinated_view, field_args, holds_nothing, issue_line, split_args,
};
use write::{ClaimIntent, CoordinatedSync, WrittenTargets, write_update};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateKind {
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
    pub(crate) lookup: Lookup,
}

struct UpdatedItem<'a> {
    shown: ShownItem,
    unchanged: Option<&'static str>,
    superseded: Option<String>,
    unpublished: Option<&'a str>,
}

impl From<UpdatedItem<'_>> for Value {
    fn from(item: UpdatedItem<'_>) -> Value {
        item.shown
            .into_fields()
            .with_some("unchanged", item.unchanged)
            .with_some("superseded", item.superseded)
            .with_some("unpublished", item.unpublished)
            .into_value()
    }
}

pub(super) struct WrittenEdits {
    pub(super) ended: Vec<String>,
    pub(super) resolved: Vec<EventId>,
    pub(super) tracked: Vec<TrackedEmit>,
    pub(super) status_changed: Vec<EventId>,
}

fn mandatory_update_ops(
    args: &UpdateArgs,
    fields: &Payload,
    status: Option<&str>,
    parent: Option<&IssueRef>,
) -> Vec<OpName> {
    let mut ops = Vec::new();
    if !fields.values.is_empty() {
        ops.push(OpName::Set);
    }
    match status {
        Some(status::CLOSED) => ops.push(OpName::Close),
        Some(status::OPEN) | None => {}
        Some(_) => ops.push(OpName::Set),
    }
    if !split_args(&args.add_label).is_empty() {
        ops.push(OpName::LabelAdd);
    }
    if args.set_labels.is_some() {
        ops.push(OpName::LabelSet);
    }
    if parent.is_some() {
        ops.push(OpName::DepAdd);
    }
    ops
}

fn update_kind(
    args: &UpdateArgs,
    fields: &Payload,
    status: Option<&str>,
    intent: ClaimIntent,
) -> UpdateKind {
    if fields.values.is_empty()
        && status.is_none()
        && intent == ClaimIntent::Plain
        && split_args(&args.add_label).is_empty()
        && split_args(&args.remove_label).is_empty()
        && args.set_labels.is_none()
        && args.fields.parent.as_deref().is_none_or(OsStr::is_empty)
    {
        UpdateKind::Empty
    } else {
        UpdateKind::Changed
    }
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
    let intent = if args.claim || status.as_deref() == Some(status::IN_PROGRESS) {
        ClaimIntent::Claiming
    } else {
        ClaimIntent::Plain
    };
    let status = status.filter(|named| named != status::IN_PROGRESS);
    refuse_undoing_itself(args, status.as_deref())?;
    let targets = args.lookup.parse_all(&args.ids)?;
    let parent = args.lookup.parse_non_empty(args.fields.parent.as_deref())?;
    let kind = update_kind(args, &fields, status.as_deref(), intent);
    let mut wrote = write_update(
        ctx,
        args,
        &targets,
        parent.as_ref(),
        &fields,
        status.as_deref(),
        intent,
    )?;
    let mut verified = publish_written(ctx, args, intent, &mut wrote)?;
    let required = mandatory_update_ops(args, &fields, status.as_deref(), parent.as_ref());
    let (after, st, mut accepted) =
        load_after_state(ctx, &targets, &required, wrote.targets, &mut verified)?;
    if wrote.check_held {
        still_held_or_retire(ctx, &st, &after, &mut accepted)?;
    }
    if wrote.coordinated == CoordinatedSync::Synced {
        verify_coordinated_state(
            &st,
            &after,
            accepted.as_ref(),
            status.as_deref(),
            &mut verified.superseded,
            &mut verified.disputed,
        )?;
    }
    append_verify_notes(
        &st,
        &after,
        &verified.superseded,
        &verified.disputed,
        &mut wrote.notes,
    );
    let show_blocked = match (intent, ctx.output) {
        (ClaimIntent::Claiming, super::OutputMode::Human) => BlockedNotes::Show,
        _ => BlockedNotes::Hide,
    };
    let outcome = answer(
        &st,
        &after,
        Answer {
            kind,
            show_blocked,
            notes: wrote.notes,
            superseded: &verified.superseded,
            warning: verified.warning.as_deref(),
        },
    )?;
    outcome
        .answered_from(st)
        .once_delivered(retire_on_delivery(accepted))
        .after_its_publish(ctx.ws, verified.warning.as_deref())
}

fn load_after_state(
    ctx: &Context<'_>,
    targets: &[IssueRef],
    required: &[OpName],
    written_targets: WrittenTargets,
    verified: &mut VerifiedUpdate,
) -> Result<(Vec<IssueRef>, State, Option<Accepted>), Failure> {
    match written_targets {
        WrittenTargets::Built(resolved) => {
            let after = IssueRef::from_uids(&resolved);
            let st = match (verified.reloaded.take(), verified.written.take()) {
                (Some(st), _) => st,
                (None, Some(written)) => {
                    view_written_selecting(ctx.ws, written, |_| {
                        Ok::<_, Failure>(((), resolved.clone()))
                    })?
                    .0
                }
                (None, None) => {
                    view_selecting(ctx.ws, |_| Ok::<_, Failure>(((), resolved.clone())))?.0
                }
            };
            Ok((after, st, None))
        }
        WrittenTargets::Recognized(accepted) => {
            let events = accepted.as_ref().map_or(&[][..], Accepted::events);
            let (after, st) = coordinated_view(
                ctx.ws,
                CoordinatedOrigin::Recognized,
                &[],
                events,
                targets,
                AnswerPolicy::Update(required),
                |_, _| Vec::new(),
            )?;
            Ok((after, st, accepted))
        }
    }
}

struct VerifiedUpdate {
    reloaded: Option<State>,
    written: Option<State>,
    warning: Option<String>,
    superseded: HashMap<EventId, SupersededBy>,
    disputed: HashSet<(EventId, Field)>,
}

fn verify_coordinated_state(
    st: &State,
    after: &[IssueRef],
    accepted: Option<&Accepted>,
    status: Option<&str>,
    superseded: &mut HashMap<EventId, SupersededBy>,
    disputed: &mut HashSet<(EventId, Field)>,
) -> Result<(), Failure> {
    if let Some(accepted) = accepted {
        for event in accepted.events() {
            if event.op == OpName::Close
                && let Some(issue) = st.issue(event.issue)
                && let Some(by) = classify_superseded(issue.hydrated()?, event.id)
            {
                superseded.insert(event.issue, by);
            }
        }
    }
    if status.is_some() {
        for target in after {
            if let Ok(issue) = target.resolve(st)
                && !superseded.contains_key(&issue.uid())
                && st.disputed(issue, Field::Status)
            {
                disputed.insert((issue.uid(), Field::Status));
            }
        }
    }
    Ok(())
}

fn publish_written(
    ctx: &Context<'_>,
    args: &UpdateArgs,
    intent: ClaimIntent,
    wrote: &mut write::WrittenUpdate,
) -> Result<VerifiedUpdate, Failure> {
    let should_publish = !wrote.ended.is_empty()
        || (intent == ClaimIntent::Plain && !wrote.status_changed.is_empty());
    if !should_publish {
        return Ok(VerifiedUpdate {
            reloaded: None,
            written: wrote.written.take(),
            warning: None,
            superseded: HashMap::new(),
            disputed: HashSet::new(),
        });
    }
    let hydrate = match &wrote.targets {
        WrittenTargets::Built(resolved) => resolved.clone(),
        WrittenTargets::Recognized(_) => Vec::new(),
    };
    let spec = VerifySpec {
        tracked: wrote.tracked.clone(),
        check_disputed: wrote
            .status_changed
            .iter()
            .map(|&issue| DisputedCheck {
                issue,
                field: Field::Status,
            })
            .collect(),
        hydrate,
    };
    let verified = publish_and_verify(
        ctx.ws,
        args.network,
        args.remote.as_deref(),
        wrote.written.take(),
        &spec,
    )?;
    let warning = verified.warning().map(str::to_owned);
    Ok(VerifiedUpdate {
        reloaded: verified.reloaded,
        written: verified.held.flatten(),
        warning,
        superseded: verified.superseded,
        disputed: verified.disputed,
    })
}

fn append_verify_notes(
    st: &State,
    after: &[IssueRef],
    superseded: &HashMap<EventId, SupersededBy>,
    disputed: &HashSet<(EventId, Field)>,
    notes: &mut Vec<String>,
) {
    let mut noted = HashSet::new();
    for target in after {
        if let Ok(issue) = target.resolve(st) {
            let uid = issue.uid();
            if !noted.insert(uid) {
                continue;
            }
            if let Some(&by) = superseded.get(&uid) {
                notes.push(format!(
                    "! {}: {} (see `bead show`, under stale)",
                    issue.key(),
                    by.message(OpName::Close)
                ));
            } else if disputed.contains(&(uid, Field::Status)) {
                notes.push(format!(
                    "! {}: status has a concurrent conflict after sync; run `bead conflicts`",
                    issue.key()
                ));
            }
        }
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockedNotes {
    Show,
    Hide,
}

struct Answer<'a> {
    kind: UpdateKind,
    show_blocked: BlockedNotes,
    notes: Vec<String>,
    superseded: &'a HashMap<EventId, SupersededBy>,
    warning: Option<&'a str>,
}

fn answer(st: &State, targets: &[IssueRef], mut options: Answer<'_>) -> Result<Outcome, Failure> {
    let done = match options.kind {
        UpdateKind::Empty => "Unchanged",
        UpdateKind::Changed => "Updated",
    };
    let unchanged = (options.kind == UpdateKind::Empty).then_some("nothing to update was given");
    let mut lines = Vec::with_capacity(targets.len());
    let mut blocked = Vec::new();
    let result = map_details(st, targets, |shown| {
        lines.push(Line::from(issue_line(
            done,
            &shown.detail.id,
            &shown.detail.title_text(),
        )));
        if options.show_blocked == BlockedNotes::Show && shown.detail.blocked {
            blocked.push(shown.detail.id.clone());
        }
        let superseded = options
            .superseded
            .get(&shown.detail.uid)
            .map(|by| by.message(OpName::Close));
        Value::from(UpdatedItem {
            shown,
            unchanged,
            superseded,
            unpublished: options.warning,
        })
    })?;
    if !blocked.is_empty() {
        options.notes.extend(blocked_notes(st, &blocked));
    }
    if options.kind == UpdateKind::Empty {
        options.notes.push(
            "nothing to update was given: name a field, --status, a label or --parent \
             (bead update --help)"
                .to_owned(),
        );
    }
    lines.extend(
        options
            .notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    if let Some(warning) = options.warning {
        lines.push(Line::toned(Tone::Warning, warning));
    }
    Ok(Outcome::new(Value::Array(result), lines))
}
