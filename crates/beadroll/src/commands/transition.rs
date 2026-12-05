use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_store::{Label, view_outline};
use beadroll_sync::{NetworkMode, writing_spent};

use super::publish::{Published, after_releasing, publish_first};
use super::{
    Context, Failure, Line, Outcome, Payload, Tone, encodable, ended_by, issue_line,
    issue_not_found, need_tracker, refuse_foreign_claim, resolve_arg, texts_in,
};

pub(crate) struct TransitionArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) recursive: bool,
    pub(crate) force: bool,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
}

struct Plan {
    issues: Vec<EventId>,
    left: Vec<EventId>,
    unknown: Option<Failure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    Close,
    Reopen,
    Delete,
}

impl Transition {
    fn op(self) -> OpName {
        match self {
            Transition::Close => OpName::Close,
            Transition::Reopen => OpName::Reopen,
            Transition::Delete => OpName::Delete,
        }
    }

    fn words(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Transition::Close => ("Closed", status::CLOSED, "closed"),
            Transition::Reopen => ("Reopened", status::OPEN, "open"),
            Transition::Delete => ("Deleted", status::TOMBSTONE, "deleted"),
        }
    }

    fn names_claim(self) -> bool {
        match self {
            Transition::Close | Transition::Delete => true,
            Transition::Reopen => false,
        }
    }
}

pub(crate) fn transition(
    ctx: &Context<'_>,
    op: Transition,
    args: &TransitionArgs,
) -> Result<Outcome, Failure> {
    let kind = op.op();
    let (verb, status, said) = op.words();
    let written = writing_spent(ctx.ws, ctx.actor, |tx| {
        let me = ctx.actor.label(tx.replica());
        let st = tx.state()?;
        need_tracker(st)?;
        let mut plan = plan(st, args)?;
        if args.recursive && !args.force {
            let subtree: Vec<EventId> = plan.issues.iter().chain(&plan.left).copied().collect();
            refuse_claimed(st, &subtree, &me)?;
        }
        let names_claim = op.names_claim();
        let mut decided = Decided {
            ended: names_claim
                && (plan.left.iter())
                    .filter_map(|uid| st.issue(*uid))
                    .any(|issue| ended_by(issue, &me)),
            ..Decided::default()
        };
        let mut events: Vec<(EventId, Object)> = Vec::new();
        let mut unwritten: HashSet<EventId> = HashSet::new();
        let mut failure = None;
        for &uid in &plan.issues {
            if unwritten.contains(&uid) {
                for (uid, data) in events.drain(..) {
                    tx.emit(kind, Some(&uid.to_string()), data, None)?;
                }
                unwritten.clear();
            }
            match decide(tx.state()?, uid, (op, status), args, &me, &mut decided) {
                Ok(Some(data)) => {
                    unwritten.insert(uid);
                    events.push((uid, data));
                }
                Ok(None) => {}
                Err(stop) => {
                    failure = Some(stop);
                    break;
                }
            }
        }
        for (uid, data) in events {
            tx.emit(kind, Some(&uid.to_string()), data, None)?;
        }
        if let Some(failure) = failure.or_else(|| plan.unknown.take()) {
            return Err(failure);
        }
        let result = briefs(tx.state()?, &plan.issues)?;
        let Decided {
            ended,
            named,
            unchanged,
        } = decided;
        Ok::<_, Failure>((result, ended, named, unchanged, plan))
    })?;
    let ((mut result, ended, named, unchanged, plan), spent) = written;
    let (spent, warning) = if ended {
        match publish_first(ctx.ws, args.network, args.remote.as_deref(), spent) {
            Published::Unsent { held, warning } => (Some(held), warning),
            Published::Exchanged { warning } => (None, warning),
        }
    } else {
        (Some(spent), None)
    };
    let mut notes = Vec::new();
    let spent = if let Some(warning) = &warning {
        notes.push(warning.clone());
        for item in &mut result {
            item.insert("unpublished".into(), Value::from(warning.as_str()));
        }
        spent
    } else if !named.is_empty() {
        after_releasing(spent, || {
            superseded(ctx, op, &plan.issues, &named, &mut result, &mut notes)
        })?;
        None
    } else {
        spent
    };
    let mut lines = answer(
        &mut result,
        &unchanged,
        (verb, said),
        args.reason.as_deref(),
        notes,
    );
    if !plan.left.is_empty() {
        lines.insert(result.len(), Line::from(left_as_they_are(plan.left.len())));
    }
    let result = Value::from(result);
    let outcome = Outcome::new(result, lines);
    let outcome = match spent {
        Some(spent) => outcome.wrote_in(spent),
        None => outcome,
    };
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

#[derive(Default)]
struct Decided {
    named: Vec<(EventId, EventId)>,
    ended: bool,
    unchanged: Vec<bool>,
}

fn decide(
    st: &State,
    uid: EventId,
    (op, status): (Transition, &str),
    args: &TransitionArgs,
    me: &Label,
    decided: &mut Decided,
) -> Result<Option<Object>, Failure> {
    let names_claim = op.names_claim();
    let issue = known(st, uid)?;
    let held = issue.claim();
    if !args.force {
        refuse_foreign_claim(issue, me)?;
    }
    let mut data = Payload::new();
    if let Some(reason) = args.reason.as_deref().filter(|r| !r.is_empty()) {
        data.set_text("reason", reason);
    }
    if names_claim && let Some(held) = held.filter(|held| me.is(&held.owner)) {
        (data.values).insert("claim".into(), Value::from(held.id.to_string()));
        match decided.named.iter_mut().find(|(issue, _)| *issue == uid) {
            Some(entry) => entry.1 = held.id,
            None => decided.named.push((uid, held.id)),
        }
    }
    decided.ended = decided.ended || held.is_some() || (names_claim && ended_by(issue, me));
    let settled = already(st, issue, status);
    decided.unchanged.push(settled);
    if settled {
        return Ok(None);
    }
    encodable(data.valid)?;
    Ok(Some(data.values))
}

fn plan(st: &State, args: &TransitionArgs) -> Result<Plan, Failure> {
    let mut plan = Plan {
        issues: Vec::new(),
        left: Vec::new(),
        unknown: None,
    };
    if !args.recursive {
        for key in &args.ids {
            match resolve_arg(st, key) {
                Ok(issue) => plan.issues.push(issue.uid()),
                Err(unknown) => {
                    plan.unknown = Some(unknown);
                    break;
                }
            }
        }
        return Ok(plan);
    }
    let named = args
        .ids
        .iter()
        .map(|key| resolve_arg(st, key).map(Issue::uid))
        .collect::<Result<Vec<EventId>, Failure>>()?;
    for uid in st.subtrees_leaf_up(&named) {
        let beneath = !named.contains(&uid);
        let done = st.issue(uid).is_none_or(|issue| {
            issue.status() == status::TOMBSTONE || already(st, issue, status::CLOSED)
        });
        if beneath && done {
            plan.left.push(uid);
        } else {
            plan.issues.push(uid);
        }
    }
    Ok(plan)
}

fn refuse_claimed(st: &State, issues: &[EventId], me: &Label) -> Result<(), Failure> {
    let claimed: Vec<String> = issues
        .iter()
        .filter_map(|uid| st.issue(*uid))
        .filter_map(|issue| {
            let held = issue.claim().filter(|held| !me.is(&held.owner))?;
            Some(format!("{} is claimed by {}", issue.key(), held.owner))
        })
        .collect();
    if claimed.is_empty() {
        return Ok(());
    }
    Err(Failure::new(
        Code::ClaimedByOther,
        format!(
            "{}: use `bead takeover` first, or --force",
            claimed.join("; ")
        ),
    ))
}

fn known(st: &State, uid: EventId) -> Result<&Issue, Failure> {
    st.issue(uid)
        .ok_or_else(|| issue_not_found(uid.to_string().as_bytes()))
}

fn briefs(st: &State, issues: &[EventId]) -> Result<Vec<Object>, Failure> {
    issues
        .iter()
        .map(|uid| Ok(st.brief(known(st, *uid)?)))
        .collect()
}

fn left_as_they_are(count: usize) -> String {
    match count {
        1 => "1 issue beneath was already closed or deleted: left as it is".to_owned(),
        n => format!("{n} issues beneath were already closed or deleted: left as they are"),
    }
}

fn already(st: &State, issue: &Issue, status: &str) -> bool {
    issue.status() == status
        && issue.claim().is_none()
        && issue.provisional_claims().is_empty()
        && !st.disputed_fields(issue).contains(&Field::Status)
}

fn answer(
    result: &mut [Object],
    unchanged: &[bool],
    (verb, said): (&str, &str),
    reason: Option<&OsStr>,
    mut notes: Vec<String>,
) -> Vec<Line> {
    for (item, _) in result.iter_mut().zip(unchanged).filter(|(_, u)| **u) {
        item.insert("unchanged".into(), Value::from(format!("already {said}")));
        if reason.is_some_and(|r| !r.is_empty()) {
            let key = item.get("id").map(str_of).unwrap_or_default();
            notes.push(format!(
                "{key} was already {said}: the reason given is not recorded"
            ));
        }
    }
    let mut lines: Vec<Line> = result
        .iter()
        .map(|item| {
            let done = match item.get("unchanged") {
                Some(_) => format!("Already {said}"),
                None => verb.to_owned(),
            };
            Line::from(format!("✓ {}", issue_line(&done, item)))
        })
        .collect();
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    lines
}

fn superseded(
    ctx: &Context<'_>,
    op: Transition,
    issues: &[EventId],
    named: &[(EventId, EventId)],
    result: &mut Vec<Object>,
    notes: &mut Vec<String>,
) -> Result<(), Failure> {
    let uids = named.iter().map(|(uid, _)| *uid);
    let st = texts_in(ctx.ws, view_outline(ctx.ws)?, uids)?;
    let mut lost = Vec::new();
    for (uid, claim) in named {
        if let Some(issue) = st.issue(*uid)
            && issue.hydrated()?.stale().iter().any(|stale| {
                stale.op == op.op().as_str() && stale.claim.as_deref() == Some(&claim.to_string())
            })
        {
            lost.push(*uid);
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    *result = briefs(&st, issues)?;
    for (item, uid) in result.iter_mut().zip(issues) {
        if lost.contains(uid) {
            let key = item.get("id").map(str_of).unwrap_or_default();
            let text = format!(
                "another owner took over before this {} reached the remote; it is ignored",
                op.op().as_str()
            );
            item.insert("superseded".into(), Value::from(text.as_str()));
            notes.push(format!("! {key}: {text} (see `bead show`, under stale)"));
        }
    }
    Ok(())
}
