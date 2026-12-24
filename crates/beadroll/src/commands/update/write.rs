use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_core::state::State;
use beadroll_sync::{Accepted, Coordinated, Mode, coordinated_with_state, writing_state};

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
    Built(Vec<EventId>, Option<Accepted>),
    Recognized(Accepted),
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
        let (done, written) = coordinated_with_state(
            ctx.ws,
            ctx.actor,
            args.network,
            args.remote.as_deref(),
            &signature,
            |tx, mode| {
                let claimed = step.run_claiming(tx, mode)?;
                let claimed_refs = IssueRef::from_uids(&claimed.issues);
                let me = ctx.actor.label(tx.replica());
                let mut attempt = tx.attempt();
                edits(
                    attempt.lend()?,
                    &me,
                    args,
                    &claimed_refs,
                    parent,
                    fields,
                    status,
                )
            },
        )?;
        let mode = done.mode();
        if mode == Mode::Offline {
            notes.push(format!("claim is {}", claim_note(Mode::Offline)));
        }
        let check_held = mode != Mode::Offline && status != Some(status::CLOSED);
        let coordinated = if mode == Mode::Offline {
            CoordinatedSync::None
        } else {
            CoordinatedSync::Synced
        };
        let (answer, accepted) = match done {
            Coordinated::Built { answer, .. } => (answer, None),
            Coordinated::Confirmed { answer, accepted } => (answer, Some(accepted)),
            Coordinated::Recognized(accepted) => {
                return Ok(WrittenUpdate {
                    ended: Vec::new(),
                    tracked: Vec::new(),
                    status_changed: Vec::new(),
                    targets: WrittenTargets::Recognized(accepted),
                    written,
                    notes,
                    check_held,
                    coordinated,
                });
            }
        };
        return Ok(WrittenUpdate {
            ended: answer.ended,
            tracked: answer.tracked,
            status_changed: answer.status_changed,
            targets: WrittenTargets::Built(answer.resolved, accepted),
            written,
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
        targets: WrittenTargets::Built(done.resolved, None),
        written,
        notes: Vec::new(),
        check_held: false,
        coordinated: CoordinatedSync::None,
    })
}
