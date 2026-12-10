use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::Issue;
use beadroll_store::{view_outline, view_selecting};
use beadroll_sync::{AttemptEvent, CoordinatedOrigin, NetworkMode, Tx, coordinated_until_answered};

use super::list::{FilterArgs, ReadyScope, ready_in};
use super::ownership::{ClaimStep, claim_note, command_signature, map_details_of, still_holds};
use super::show::lines_of;
use super::{
    Context, DETAIL_FIELDS, Delivered, Failure, IssueRef, Line, Outcome, OwnershipArgs,
    ProjectTarget, Retryability, UnresolvedKind, issue_line, listed, need_tracker, parse_fields,
};

const NEXT_ATTEMPTS: usize = 5;

enum Choice {
    Unasked,
    Nothing(String),
    Issue(EventId, String),
}

pub(crate) fn claim_next(
    ctx: &Context<'_>,
    args: &OwnershipArgs,
    fields: &[OsString],
) -> Result<Outcome, Failure> {
    let projected = parse_fields(fields, DETAIL_FIELDS)?;
    let root = match args.ids.as_slice() {
        [] => None,
        [root] => Some(root.as_os_str()),
        _ => {
            return Err(Failure::new(
                Code::Usage,
                "claim --next takes one ID at most: the issue whose subtree it takes from",
            ));
        }
    };
    if args.network == NetworkMode::Offline {
        return Err(Failure::new(
            Code::Validation,
            "claim --next takes what the remote says is free, so it cannot be --offline; to claim \
             provisionally, name the issue: bead claim ID --offline",
        ));
    }
    let scope = ReadyScope::beneath(args.lookup.parse_optional(root)?);
    let filters = FilterArgs::default();
    let signature = command_signature(ctx.actor, &args.asked, None);
    let mut choice = Choice::Unasked;
    let mut lost = Vec::new();
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, mode| match choose(ctx, tx, &scope, &filters, &mut choice, &mut lost)? {
            Some(uid) => {
                let target = [IssueRef::Uid(uid)];
                let step = ClaimStep {
                    actor: ctx.actor,
                    targets: &target,
                    takeover: None,
                };
                step.run(tx, mode)
            }
            None => Ok(mode),
        },
    )?;
    if done.origin == CoordinatedOrigin::Built
        && let Choice::Nothing(nothing) = choice
    {
        let st = view_outline(ctx.ws)?;
        let listed = listed(&st, &[], &nothing);
        return Ok(Outcome::new(listed.issues, listed.lines)
            .projected(projected, ProjectTarget::Root)
            .answered_from(st));
    }
    let chosen = match choice {
        Choice::Issue(uid, _) => Some(uid),
        Choice::Nothing(_) | Choice::Unasked => None,
    };
    let uid = match done.origin {
        CoordinatedOrigin::Recognized => claimed_in(done.accepted_events()),
        CoordinatedOrigin::Built => claimed_in(done.accepted_events()).or(chosen),
    }
    .ok_or_else(|| {
        Failure::unresolved(
            UnresolvedKind::TargetsMismatch,
            "claim --next went through, but which issue it claimed cannot be read here; \
             bead claims lists what you hold",
        )
        .with_hint("run `bead claims` to see which issue you hold")
    })?;
    let (st, ()) = view_selecting(ctx.ws, |_| Ok::<_, Failure>(((), vec![uid])))?;
    let issue = st.issue(uid).ok_or_else(|| {
        Failure::new(
            Code::IssueNotFound,
            format!("{uid}: the issue claim --next claimed is not in this store"),
        )
    })?;
    if let Err(gone) = still_holds(ctx, issue) {
        if let Some(accepted) = done.accepted {
            accepted.retire()?;
        }
        return Err(gone);
    }
    let note = claim_note(done.mode);
    let mut lines: Vec<Line> = Vec::new();
    let result = map_details_of(&st, &[issue], |item| {
        lines.push(
            format!(
                "{} ({note})",
                issue_line("Claimed", &item.id, &item.title_text())
            )
            .into(),
        );
        lines.extend(lines_of(&item));
        Value::from(item)
    })?;
    let retire = (done.accepted).map(|accepted| Delivered::new(move || Ok(accepted.retire()?)));
    let outcome = Outcome::new(Value::Array(result), lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st);
    Ok(outcome.once_delivered(retire))
}

fn choose(
    ctx: &Context<'_>,
    tx: &mut Tx<'_>,
    scope: &ReadyScope,
    filters: &FilterArgs,
    choice: &mut Choice,
    lost: &mut Vec<String>,
) -> Result<Option<EventId>, Failure> {
    let me = ctx.actor.label(tx.replica());
    let st = tx.state()?;
    need_tracker(st)?;
    if let Choice::Issue(uid, key) = &*choice
        && (st.issue(*uid).and_then(Issue::claim)).is_some_and(|held| !me.is(&held.owner))
    {
        lost.push(key.clone());
    }
    if lost.len() >= NEXT_ATTEMPTS {
        return Err(Failure::new(
            Code::AlreadyClaimed,
            format!(
                "claim --next stopped after {NEXT_ATTEMPTS} attempts: each issue it went for was \
                 claimed by someone else first ({}); run it again",
                lost.join(", ")
            ),
        )
        .with_retryable(Retryability::Retryable)
        .with_hint("retry the same claim --next command to pick the next ready issue"));
    }
    let ready = ready_in(st, scope, filters)?;
    match ready.items.first() {
        Some(issue) => {
            let uid = issue.uid();
            *choice = Choice::Issue(uid, issue.key().to_owned());
            Ok(Some(uid))
        }
        None => {
            *choice = Choice::Nothing(ready.otherwise.line(ctx.output)?);
            Ok(None)
        }
    }
}

fn claimed_in(events: &[AttemptEvent]) -> Option<EventId> {
    events.first().map(|event| event.issue)
}
