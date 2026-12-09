use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_core::state::State;
use beadroll_sync::{Accepted, CoordinatedOrigin, Mode, coordinated_for_answer, writing_state};

use super::super::ownership::{ClaimStep, claim_note, command_signature};
use super::super::{Context, Failure, IssueRef, Payload};
use super::{UpdateArgs, edits};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaimIntent {
    Claiming,
    Plain,
}

pub(super) enum WrittenTargets {
    Built(Vec<EventId>),
    Recognized(Option<Accepted>),
}

pub(super) struct WrittenUpdate {
    pub(super) ended_claims: bool,
    pub(super) targets: WrittenTargets,
    pub(super) written: Option<State>,
    pub(super) notes: Vec<String>,
    pub(super) check_held: bool,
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
        let mut ended_claims = false;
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
                let (round_ended, round_resolved) = edits(
                    attempt.lend()?,
                    &me,
                    args,
                    &claimed_refs,
                    parent,
                    fields,
                    status,
                )?;
                ended_claims = round_ended;
                resolved = round_resolved;
                Ok(claimed.mode)
            },
        )?;
        if done.mode == Mode::Offline {
            notes.push(format!("claim is {}", claim_note(Mode::Offline)));
        }
        let check_held = done.mode != Mode::Offline && status != Some(status::CLOSED);
        let (ended_claims, targets) = match done.origin {
            CoordinatedOrigin::Built => (ended_claims, WrittenTargets::Built(resolved)),
            CoordinatedOrigin::Recognized => (false, WrittenTargets::Recognized(done.accepted)),
        };
        return Ok(WrittenUpdate {
            ended_claims,
            targets,
            written: None,
            notes,
            check_held,
        });
    }
    let ((ended_claims, resolved), written) = writing_state(ctx.ws, ctx.actor, |tx| {
        let me = ctx.actor.label(tx.replica());
        edits(tx.lend()?, &me, args, targets, parent, fields, status)
    })?;
    Ok(WrittenUpdate {
        ended_claims,
        targets: WrittenTargets::Built(resolved),
        written,
        notes: Vec::new(),
        check_held: false,
    })
}
