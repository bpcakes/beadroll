use std::collections::HashSet;

use beadroll_core::id::EventId;
use beadroll_core::op::OpName;
use beadroll_core::state::State;
use beadroll_store::view_after_write;
use beadroll_sync::{
    AttemptDep, Coordinated, NetworkMode, coordinated_for_answer_with_state,
    coordinated_until_answered_with_state,
};

use super::plan::{LinkWrite, ParsedLink};
use super::render::LinkDisplay;
use super::{
    Context, Failure, IssueRef, Plan, Reply, RowState, Transition, TransitionArgs,
    WrittenTransition, already, apply_close_feedback, encodable, items_of, need_tracker, plan,
    refuse_claimed, render, resolve_uid,
};
use crate::commands::ownership::{command_signature, expect_owner};
use crate::commands::targets::{state_before_attempt, unresolved_attempt_targets};

pub(super) fn check_owners(st: &State, plan: &Plan, owner: &str) -> Result<(), Failure> {
    for &uid in &plan.issues {
        expect_owner(resolve_uid(st, uid)?, owner)?;
    }
    Ok(())
}

fn prepare(
    st: &State,
    op: Transition,
    args: &TransitionArgs,
    targets: &[IssueRef],
    link: Option<&ParsedLink>,
    owner: Option<&str>,
) -> Result<WrittenTransition, Failure> {
    need_tracker(st)?;
    let mut plan = plan(st, targets, link, args)?;
    if let Some(error) = plan.unknown.take() {
        return Err(error);
    }
    if let Some(owner) = owner {
        check_owners(st, &plan, owner)?;
    }
    let status = op.words().status;
    let mut seen = HashSet::new();
    let mut changed = Vec::new();
    let mut rows = Vec::with_capacity(plan.issues.len());
    for &uid in &plan.issues {
        let issue = resolve_uid(st, uid)?;
        if seen.insert(uid) && !already(st, issue, status) {
            changed.push(uid);
            rows.push(RowState::Changed);
        } else {
            rows.push(RowState::Already);
        }
    }
    let before_close =
        (op == Transition::Close && !changed.is_empty()).then(|| st.before_close(&changed));
    Ok(WrittenTransition {
        items: Vec::new(),
        ended: !changed.is_empty(),
        tracked: Vec::new(),
        emitted_events: Vec::new(),
        changed,
        rows,
        plan,
        before_close,
        unblocked: Vec::new(),
        epic_progress: Vec::new(),
    })
}

fn recognize(
    ctx: &Context<'_>,
    op: Transition,
    args: &TransitionArgs,
    targets: &[IssueRef],
    link: Option<&ParsedLink>,
    owner: Option<&str>,
    accepted: beadroll_sync::Accepted,
) -> Result<(WrittenTransition, Option<beadroll_sync::Accepted>), Failure> {
    let events = accepted.events();
    let first = events.first().ok_or_else(unresolved_attempt_targets)?;
    let past = state_before_attempt(ctx.ws, first.id)?.ok_or_else(unresolved_attempt_targets)?;
    let mut prepared =
        prepare(&past, op, args, targets, link, owner).map_err(|_| unresolved_attempt_targets())?;
    let expected: Vec<(EventId, OpName, Option<AttemptDep>)> = prepared
        .plan
        .link
        .as_ref()
        .filter(|link| link.emit == LinkWrite::Emit)
        .map(|link| {
            (
                link.from,
                OpName::DepAdd,
                Some(AttemptDep {
                    to: link.to,
                    kind: link.kind.to_owned(),
                }),
            )
        })
        .into_iter()
        .chain(prepared.changed.iter().map(|&uid| (uid, op.op(), None)))
        .collect();
    let matched = events.len() == expected.len()
        && events
            .iter()
            .zip(&expected)
            .all(|(event, (issue, op, dep))| {
                event.issue == *issue && event.op == *op && event.dep == *dep
            });
    if !matched {
        return Err(unresolved_attempt_targets());
    }
    prepared.emitted_events = events.iter().map(|event| event.id).collect();
    Ok((prepared, Some(accepted)))
}

pub(super) fn transition(
    ctx: &Context<'_>,
    op: Transition,
    args: &TransitionArgs,
    targets: &[IssueRef],
    link: Option<&ParsedLink>,
    owner: Option<&str>,
) -> Result<Reply, Failure> {
    let signature = command_signature(ctx.actor, &args.asked, None);
    let build = |tx: &mut beadroll_sync::Tx<'_>, _| -> Result<_, Failure> {
        let me = ctx.actor.label(tx.replica());
        let mut attempt = tx.attempt();
        let (st, mut emitter) = attempt.lend()?;
        let mut prepared = prepare(st, op, args, targets, link, owner)?;
        if !args.force {
            refuse_claimed(st, &prepared.changed, &me)?;
            refuse_claimed(st, &prepared.plan.left, &me)?;
        }
        if let Some(link) = &prepared.plan.link
            && link.emit == LinkWrite::Emit
        {
            let id = emitter.emit(OpName::DepAdd, Some(link.from), link.data(), None)?;
            prepared.emitted_events.push(id);
        }
        for &uid in &prepared.changed {
            let claim = op.claim_id(resolve_uid(st, uid)?, &me);
            let data = prepared.plan.ending(args, claim);
            encodable(data.valid)?;
            let id = emitter.emit(op.op(), Some(uid), data.values, None)?;
            prepared.emitted_events.push(id);
        }
        Ok(prepared)
    };
    let (done, written) = if owner.is_some() && args.network == NetworkMode::Online {
        coordinated_until_answered_with_state(
            ctx.ws,
            ctx.actor,
            args.remote.as_deref(),
            &signature,
            build,
        )?
    } else {
        coordinated_for_answer_with_state(
            ctx.ws,
            ctx.actor,
            args.network,
            args.remote.as_deref(),
            &signature,
            build,
        )?
    };
    let (mut result, accepted) = match done {
        Coordinated::Built { answer, .. } => (answer, None),
        Coordinated::Confirmed { answer, accepted } => (answer, Some(accepted)),
        Coordinated::Recognized(accepted) => {
            recognize(ctx, op, args, targets, link, owner, accepted)?
        }
    };
    let st = view_after_write(ctx.ws, written, &[])?;
    let waiting = result
        .emitted_events
        .iter()
        .any(|id| st.pending().contains(id));
    let display = if waiting {
        result.rows.fill(RowState::Waiting);
        LinkDisplay::Omit
    } else if !result.emitted_events.is_empty() {
        LinkDisplay::Include
    } else {
        LinkDisplay::Omit
    };
    result.items = items_of(&st, &result.plan, display)?;
    if !waiting {
        apply_close_feedback(&st, &mut result, &HashSet::new());
    }
    Ok(render(op, args, result, Vec::new())
        .answered_from(st)
        .retire_on_delivery(accepted))
}
