use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_core::state::State;
use beadroll_sync::{Accepted, CoordinatedOrigin, Mode, coordinated_for_answer, writing_state};

use super::super::ownership::{ClaimStep, claim_note, command_signature};
use super::super::publish::TrackedEmit;
use super::super::{Context, Failure, IssueRef, Payload};
use super::{UpdateArgs, edits};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaimIntent {
    Claiming,
    Plain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CoordinatedSync {
    None,
    Synced,
}

pub(super) enum WrittenTargets {
    Built(Vec<EventId>),
    Recognized(Option<Accepted>),
}

pub(super) struct WrittenUpdate {
    pub(super) ended: Vec<String>,
    pub(super) tracked: Vec<TrackedEmit>,
    pub(super) status_changed: Vec<EventId>,
    pub(super) targets: WrittenTargets,
    pub(super) written: Option<State>,
    pub(super) notes: Vec<String>,
    pub(super) check_held: bool,
    pub(super) coordinated: CoordinatedSync,
}

pub(super) fn write_update(
    ctx: &Context<'_>,
    args: &UpdateArgs,
    targets: &[IssueRef],
    parent: Option<&IssueRef>,
    fields: &Payload,
    status: Option<&str>,
    intent: ClaimIntent,
) -> Result<WrittenUpdate, Failure> {
    let mut resolved = Vec::new();
    let mut tracked = Vec::new();
    let mut status_changed = Vec::new();
    if intent == ClaimIntent::Claiming {
        let mut notes = Vec::new();
        let step = ClaimStep {
            actor: ctx.actor,
            targets,
            takeover: None,
        };
        let request = Fields::new()
            .with("fields", fields.values.clone())
            .with("status", status.map(str::to_owned))
            .into_value();
        let signature = command_signature(ctx.actor, &args.asked, Some(&request));
        let mut ended = Vec::new();
        let done = coordinated_for_answer(
            ctx.ws,
            ctx.actor,
            args.network,
            args.remote.as_deref(),
            &signature,
            |tx, mode| -> Result<Mode, Failure> {
                let claimed = step.run_claiming(tx, mode)?;
                let claimed_refs = IssueRef::from_uids(&claimed.issues);
                let me = ctx.actor.label(tx.replica());
                let mut attempt = tx.attempt();
                let round = edits(
                    attempt.lend()?,
                    &me,
                    args,
                    &claimed_refs,
                    parent,
                    fields,
                    status,
                )?;
                ended = round.ended;
                resolved = round.resolved;
                tracked = round.tracked;
                status_changed = round.status_changed;
                Ok(claimed.mode)
            },
        )?;
        if done.mode == Mode::Offline {
            notes.push(format!("claim is {}", claim_note(Mode::Offline)));
        }
        let check_held = done.mode != Mode::Offline && status != Some(status::CLOSED);
        let coordinated = if done.mode == Mode::Offline {
            CoordinatedSync::None
        } else {
            CoordinatedSync::Synced
        };
        let (ended, targets) = match done.origin {
            CoordinatedOrigin::Built => (ended, WrittenTargets::Built(resolved)),
            CoordinatedOrigin::Recognized => {
                tracked.clear();
                status_changed.clear();
                (Vec::new(), WrittenTargets::Recognized(done.accepted))
            }
        };
        return Ok(WrittenUpdate {
            ended,
            tracked,
            status_changed,
            targets,
            written: None,
            notes,
            check_held,
            coordinated,
        });
    }
    let (done, written) = writing_state(ctx.ws, ctx.actor, |tx| {
        let me = ctx.actor.label(tx.replica());
        edits(tx.lend()?, &me, args, targets, parent, fields, status)
    })?;
    Ok(WrittenUpdate {
        ended: done.ended,
        tracked: done.tracked,
        status_changed: done.status_changed,
        targets: WrittenTargets::Built(done.resolved),
        written,
        notes: Vec::new(),
        check_held: false,
        coordinated: CoordinatedSync::None,
    })
}
