mod helpers;

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::op::OpName;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::printed_text;
use beadroll_store::view_outline;
use beadroll_sync::{
    Coordinated, Mode, NetworkMode, coordinated_for_answer, coordinated_until_answered,
};

pub(crate) use self::helpers::{
    ClaimStep, blocked_notes, claim_note, command_signature, map_details, map_details_of,
    retire_on_delivery, still_held_or_retire, still_holds,
};
use super::bundle::{GitContext, build_context, context_uids};
use super::next::{ClaimNextArgs, ContextBundle};
use super::show::ShownItem;
use super::{
    AnswerPolicy, AnswerTargets, Context, Failure, Line, Lookup, Outcome, Payload, ProjectTarget,
    Tone, encodable, issue_line, need_tracker, parse_fields,
};

pub(crate) struct OwnershipArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) asked: String,
    pub(crate) lookup: Lookup,
}

fn claim_targets(done: &Coordinated<helpers::Claimed>) -> AnswerTargets<'_> {
    match done {
        Coordinated::Built { answer, .. } | Coordinated::Confirmed { answer, .. } => {
            AnswerTargets::Built(&answer.issues)
        }
        Coordinated::Recognized(accepted) => AnswerTargets::Recognized(accepted.events()),
    }
}

pub(crate) fn claim(ctx: &Context<'_>, args: &ClaimNextArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.filters.fields, args.bundle.fields())?;
    let own = &args.ownership;
    if args.bundle == ContextBundle::WithContext && own.ids.len() > 1 {
        return Err(Failure::new(
            Code::Usage,
            "--context takes one issue ID at most",
        ));
    }
    let targets = own.lookup.parse_all(&own.ids)?;
    let step = ClaimStep {
        actor: ctx.actor,
        targets: &targets,
        takeover: None,
    };
    let signature = command_signature(ctx.actor, &own.asked, None);
    let done = coordinated_for_answer(
        ctx.ws,
        ctx.actor,
        own.network,
        own.remote.as_deref(),
        &signature,
        |tx, mode| step.run_claiming(tx, mode),
    )?;
    let (after, st) =
        claim_targets(&done).view(ctx.ws, &targets, AnswerPolicy::Claim, |outline, uids| {
            if args.bundle == ContextBundle::WithContext {
                uids.first()
                    .map(|&uid| context_uids(outline, uid))
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        })?;
    let mode = done.mode();
    let (prior_commits, mut accepted) = match done {
        Coordinated::Built { answer, .. } => (answer.prior_commits, None),
        Coordinated::Confirmed { answer, accepted } => (answer.prior_commits, Some(accepted)),
        Coordinated::Recognized(accepted) => (Vec::new(), Some(accepted)),
    };
    if mode != Mode::Offline {
        still_held_or_retire(ctx, &st, &after, &mut accepted)?;
    }
    let note = claim_note(mode);
    if args.bundle == ContextBundle::WithContext
        && let Some(first) = after.first()
    {
        let (value, lines) = render_claim_context(ctx, &st, first, &prior_commits, note)?;
        let outcome = Outcome::new(value, lines)
            .projected(projected, ProjectTarget::Root)
            .answered_from(st);
        return Ok(outcome.once_delivered(retire_on_delivery(accepted)));
    }
    let issues = (after.iter())
        .map(|target| target.resolve(&st))
        .collect::<Result<Vec<_>, Failure>>()?;
    let details = st.details_of(issues.iter().copied());
    let mut lines = Vec::with_capacity(issues.len());
    let mut blocked = Vec::new();
    let mut result = Vec::with_capacity(issues.len());
    for issue in issues {
        let hydrated = issue.hydrated()?;
        let item = details.of(hydrated);
        lines.push(
            format!(
                "{} ({note})",
                issue_line("Claimed", &item.id, &item.title_text())
            )
            .into(),
        );
        if ctx.output == super::OutputMode::Human && item.blocked {
            blocked.push(item.id.clone());
        }
        result.push(ShownItem::from_hydrated(item, hydrated).into_value());
    }
    if !blocked.is_empty() {
        let notes = blocked_notes(&st, &blocked).into_iter();
        lines.extend(notes.map(|note| Line::toned(Tone::Warning, note)));
    }
    let outcome = Outcome::new(Value::Array(result), lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st);
    Ok(outcome.once_delivered(retire_on_delivery(accepted)))
}

fn render_claim_context(
    ctx: &Context<'_>,
    st: &State,
    target: &super::IssueRef,
    prior_commits: &[(EventId, Option<String>)],
    note: &str,
) -> Result<(Value, Vec<Line>), Failure> {
    let issue = target.resolve(st)?;
    let git_context = match prior_commits.iter().find(|(uid, _)| *uid == issue.uid()) {
        Some((_, commit)) => GitContext::Commit(commit.as_deref()),
        None => GitContext::FromIssue,
    };
    let built = build_context(ctx, st, issue, git_context)?;
    let mut lines: Vec<Line> = vec![
        format!(
            "{} ({note})",
            issue_line("Claimed", issue.key(), issue.title())
        )
        .into(),
    ];
    lines.extend(built.lines);
    Ok((built.value, lines))
}

pub(crate) fn takeover(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Outcome, Failure> {
    if args.network == NetworkMode::Offline {
        return Err(Failure::new(
            Code::Validation,
            "a takeover has to be coordinated online",
        ));
    }
    let Some(reason) = args.reason.as_deref().filter(|r| !r.is_empty()) else {
        return Err(Failure::new(Code::Validation, "a takeover needs --reason"));
    };
    let targets = args.lookup.parse_all(&args.ids)?;
    let step = ClaimStep {
        actor: ctx.actor,
        targets: &targets,
        takeover: Some(reason),
    };
    let signature = command_signature(ctx.actor, &args.asked, None);
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, mode| step.run_claiming(tx, mode),
    )?;
    let (after, st) =
        claim_targets(&done).view(ctx.ws, &targets, AnswerPolicy::Claim, |_, _| Vec::new())?;
    let (written, mut accepted) = match done {
        Coordinated::Built { answer, .. } => (answer.claims, None),
        Coordinated::Confirmed { accepted, .. } | Coordinated::Recognized(accepted) => (
            accepted.events().iter().map(|event| event.id).collect(),
            Some(accepted),
        ),
    };
    still_held_or_retire(ctx, &st, &after, &mut accepted)?;
    let issues = (after.iter())
        .map(|target| target.resolve(&st))
        .collect::<Result<Vec<_>, Failure>>()?;
    let (result, lines) = taken_over(&st, &issues, &written, &printed_text(reason.as_bytes()))?;
    let outcome = Outcome::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.once_delivered(retire_on_delivery(accepted)))
}

struct TakenOverItem {
    shown: ShownItem,
    unchanged: Option<&'static str>,
}

impl From<TakenOverItem> for Value {
    fn from(item: TakenOverItem) -> Value {
        item.shown
            .into_fields()
            .with_some("unchanged", item.unchanged)
            .into_value()
    }
}

fn taken_over(
    st: &State,
    issues: &[&Issue],
    written: &[EventId],
    reason: &str,
) -> Result<(Vec<Value>, Vec<Line>), Failure> {
    let mut lines: Vec<Line> = Vec::with_capacity(issues.len());
    let mut notes = Vec::new();
    let result = map_details_of(st, issues, |shown| {
        let generation = shown
            .detail
            .claim
            .as_ref()
            .map(|claim| claim.generation.to_string())
            .unwrap_or_default();
        let id = shown.detail.id.as_str();
        let taken = shown
            .detail
            .claim
            .as_ref()
            .is_some_and(|held| written.contains(&held.id));
        let unchanged = if taken {
            lines.push(format!("Took over {id} (generation {generation}): {reason}").into());
            None
        } else {
            notes.push(format!(
                "{id} was already yours: the reason given is not recorded"
            ));
            lines.push(format!("Already yours: {id} (generation {generation})").into());
            Some("already yours")
        };
        Value::from(TakenOverItem { shown, unchanged })
    })?;
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    Ok((result, lines))
}

pub(crate) fn release(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Outcome, Failure> {
    let targets = args.lookup.parse_all(&args.ids)?;
    let signature = command_signature(ctx.actor, &args.asked, None);
    let done = coordinated_for_answer(
        ctx.ws,
        ctx.actor,
        args.network,
        args.remote.as_deref(),
        &signature,
        |tx, _| -> Result<_, Failure> {
            let me = ctx.actor.label(tx.replica());
            let (st, mut tx) = tx.lend()?;
            need_tracker(st)?;
            let mut round = Vec::with_capacity(targets.len());
            let mut seen = HashSet::new();
            for target in &targets {
                let issue = target.resolve(st)?;
                round.push(issue.uid());
                if !seen.insert(issue.uid()) {
                    continue;
                }
                let uid = issue.uid();
                let held = issue.claim();
                let mut data = Payload::new();
                if let Some(reason) = args.reason.as_deref().filter(|r| !r.is_empty()) {
                    data.set_text("reason", reason);
                }
                if let Some(held) = held.filter(|held| me.is(&held.owner)) {
                    data.set("claim", held.id.to_string());
                    tx.emit(OpName::Release, Some(uid), data.values, None)?;
                    encodable(data.valid)?;
                } else if issue.provisional_claims().iter().any(|p| me.is(&p.owner)) {
                    tx.emit(OpName::Release, Some(uid), data.values, None)?;
                    encodable(data.valid)?;
                } else {
                    let mut message = format!("{} is not claimed by ", issue.key()).into_bytes();
                    message.extend_from_slice(me.as_bytes());
                    if let Some(held) = held {
                        message.extend_from_slice(
                            format!("; it is held by {}", held.owner).as_bytes(),
                        );
                    }
                    return Err(Failure::bytes(Code::NotOwner, message));
                }
            }
            Ok(round)
        },
    )?;
    let st = view_outline(ctx.ws)?;
    let resolved = match &done {
        Coordinated::Built { answer, .. } | Coordinated::Confirmed { answer, .. } => {
            AnswerTargets::Built(answer)
        }
        Coordinated::Recognized(accepted) => AnswerTargets::Recognized(accepted.events()),
    };
    let uids = resolved.resolve(ctx.ws, &st, &targets, AnswerPolicy::Release)?;
    let after = super::IssueRef::from_uids(&uids);
    let accepted = done.into_accepted();
    let mut result = Vec::with_capacity(after.len());
    let mut lines = Vec::with_capacity(after.len());
    for target in &after {
        let item = st.brief(target.resolve(&st)?);
        lines.push(issue_line("Released", &item.id, &item.title_text()));
        result.push(Value::from(item));
    }
    let outcome = Outcome::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.once_delivered(retire_on_delivery(accepted)))
}
