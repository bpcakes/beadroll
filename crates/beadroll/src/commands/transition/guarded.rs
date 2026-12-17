use std::collections::HashSet;

use beadroll_core::op::OpName;
use beadroll_core::state::State;
use beadroll_store::view_after_write;
use beadroll_sync::{Coordinated, coordinated_until_answered_with_state};

use super::{
    Context, Failure, IssueRef, Plan, Reply, RowState, Transition, TransitionArgs,
    WrittenTransition, apply_close_feedback, encodable, items_of, need_tracker, plan,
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
    owner: &str,
) -> Result<WrittenTransition, Failure> {
    need_tracker(st)?;
    let mut plan = plan(st, targets, args)?;
    if let Some(error) = plan.unknown.take() {
        return Err(error);
    }
    check_owners(st, &plan, owner)?;
    // Every target is held, so only repeated IDs can be unchanged.
    let mut seen = HashSet::new();
    let mut changed = Vec::new();
    let mut rows = Vec::with_capacity(plan.issues.len());
    for &uid in &plan.issues {
        if seen.insert(uid) {
            changed.push(uid);
            rows.push(RowState::Changed);
        } else {
            rows.push(RowState::Already);
        }
    }
    let before_close = (op == Transition::Close).then(|| st.before_close(&changed));
    Ok(WrittenTransition {
        items: Vec::new(),
        ended: true,
        tracked: Vec::new(),
        changed,
        rows,
        plan,
        before_close,
        unblocked: Vec::new(),
        epic_progress: Vec::new(),
    })
}

pub(super) fn transition(
    ctx: &Context<'_>,
    op: Transition,
    args: &TransitionArgs,
    targets: &[IssueRef],
    owner: &str,
) -> Result<Reply, Failure> {
    let signature = command_signature(ctx.actor, &args.asked, None);
    let (done, written) = coordinated_until_answered_with_state(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, _| -> Result<_, Failure> {
            let me = ctx.actor.label(tx.replica());
            let mut attempt = tx.attempt();
            let (st, mut emitter) = attempt.lend()?;
            let prepared = prepare(st, op, args, targets, owner)?;
            if !args.force {
                refuse_claimed(st, &prepared.changed, &me)?;
                refuse_claimed(st, &prepared.plan.left, &me)?;
                if let Some(link) = &prepared.plan.link {
                    super::refuse_foreign_claim(resolve_uid(st, link.other)?, &me)?;
                }
            }
            if let Some(link) = &prepared.plan.link {
                emitter.emit(OpName::DepAdd, Some(link.from), link.data(), None)?;
            }
            for &uid in &prepared.changed {
                let claim = op.claim_id(resolve_uid(st, uid)?, &me);
                let data = prepared.plan.ending(args, claim);
                encodable(data.valid)?;
                emitter.emit(op.op(), Some(uid), data.values, None)?;
            }
            Ok(prepared)
        },
    )?;
    let (mut result, accepted) = match done {
        Coordinated::Built { answer, .. } => (answer, None),
        Coordinated::Confirmed { answer, accepted } => (answer, Some(accepted)),
        Coordinated::Recognized(accepted) => {
            let events = accepted.events();
            let first = events.first().ok_or_else(unresolved_attempt_targets)?;
            let past =
                state_before_attempt(ctx.ws, first.id)?.ok_or_else(unresolved_attempt_targets)?;
            let prepared = prepare(&past, op, args, targets, owner)
                .map_err(|_| unresolved_attempt_targets())?;
            let link = prepared
                .plan
                .link
                .as_ref()
                .map(|link| (link.from, OpName::DepAdd));
            let expected = link
                .into_iter()
                .chain(prepared.changed.iter().map(|&uid| (uid, op.op())));
            if !events
                .iter()
                .map(|event| (event.issue, event.op))
                .eq(expected)
            {
                return Err(unresolved_attempt_targets());
            }
            (prepared, Some(accepted))
        }
    };
    let st = view_after_write(ctx.ws, written, &[])?;
    result.items = items_of(&st, &result.plan)?;
    apply_close_feedback(&st, &mut result, &HashSet::new());
    Ok(render(op, args, result, Vec::new())
        .answered_from(st)
        .retire_on_delivery(accepted))
}
