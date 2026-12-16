mod helpers;

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::op::OpName;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::printed_text;
use beadroll_store::view_after_write;
use beadroll_sync::{
    Coordinated, Mode, NetworkMode, coordinated_for_answer_with_state,
    coordinated_until_answered_with_state,
};

pub(crate) use self::helpers::{
    ClaimStep, blocked_notes, claim_note, claim_payload, command_signature, expect_owner,
    map_details, map_details_of, status_conflict_failure, still_held_or_retire, still_holds,
};
use self::helpers::{Claimed, write_each_issue};
use super::next::{ClaimNextArgs, ContextBundle, render_claimed};
use super::show::ShownItem;
use super::{
    AnswerPolicy, AnswerTargets, Context, Failure, IssueRef, Line, Lookup, Payload, Reply, Tone,
    encodable, issue_line, need_tracker, parse_fields, text,
};

pub(crate) struct OwnershipArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) expect_owner: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) asked: String,
    pub(crate) lookup: Lookup,
}

impl ClaimStep<'_> {
    fn answer_view(
        &self,
        ctx: &Context<'_>,
        done: &Coordinated<Claimed>,
        written: Option<State>,
        bundle: ContextBundle,
    ) -> Result<(Vec<IssueRef>, State), Failure> {
        AnswerTargets::from_coordinated(done, |answer| &answer.issues).view(
            ctx.ws,
            written,
            self.targets,
            AnswerPolicy::Claim,
            bundle,
        )
    }
}

pub(super) fn claimed_line(id: &str, title: &str, note: &str) -> Line {
    format!("{} ({note})", issue_line("Claimed", id, title)).into()
}

pub(crate) fn claim(ctx: &Context<'_>, args: &ClaimNextArgs) -> Result<Reply, Failure> {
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
    let (done, written) = coordinated_for_answer_with_state(
        ctx.ws,
        ctx.actor,
        own.network,
        own.remote.as_deref(),
        &signature,
        |tx, mode| step.run_claiming(tx, mode),
    )?;
    let (after, st) = step.answer_view(ctx, &done, written, args.bundle)?;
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
        let issue = first.resolve(&st)?;
        let prior = prior_commits
            .iter()
            .find(|(uid, _)| *uid == issue.uid())
            .map(|(_, commit)| commit);
        let outcome = render_claimed(ctx, &st, issue, note, args.bundle, prior)?
            .projected_from(st, projected);
        return Ok(outcome.retire_on_delivery(accepted));
    }
    let mut lines = Vec::with_capacity(after.len());
    let mut blocked = Vec::new();
    let result = map_details(&st, &after, |shown| {
        let item = &shown.detail;
        lines.push(claimed_line(&item.id, &item.title_text(), note));
        if ctx.output == super::OutputMode::Human && item.blocked {
            blocked.push(item.id.clone());
        }
        shown.into_value()
    })?;
    if !blocked.is_empty() {
        let notes = blocked_notes(&st, &blocked).into_iter();
        lines.extend(notes.map(|note| Line::toned(Tone::Warning, note)));
    }
    let outcome = Reply::new(Value::Array(result), lines).projected_from(st, projected);
    Ok(outcome.retire_on_delivery(accepted))
}

pub(crate) fn takeover(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Reply, Failure> {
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
    let expected = args.expect_owner.as_deref().map(text).transpose()?;
    let step = ClaimStep {
        actor: ctx.actor,
        targets: &targets,
        takeover: Some(reason),
    };
    let signature = command_signature(ctx.actor, &args.asked, None);
    let (done, written) = coordinated_until_answered_with_state(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, mode| {
            if let Some(owner) = expected.as_deref() {
                let st = tx.state()?;
                need_tracker(st)?;
                for target in &targets {
                    expect_owner(target.resolve(st)?, owner)?;
                }
            }
            step.run_claiming(tx, mode)
        },
    )?;
    let (after, st) = step.answer_view(ctx, &done, written, ContextBundle::IssueOnly)?;
    let (written, mut accepted) = match done {
        Coordinated::Built { answer, .. } => (answer.claims, None),
        Coordinated::Confirmed { accepted, .. } | Coordinated::Recognized(accepted) => (
            accepted.events().iter().map(|event| event.id).collect(),
            Some(accepted),
        ),
    };
    still_held_or_retire(ctx, &st, &after, &mut accepted)?;
    let issues = IssueRef::resolve_all(&after, &st)?;
    let (result, lines) = taken_over(&st, &issues, &written, &printed_text(reason.as_bytes()))?;
    let outcome = Reply::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.retire_on_delivery(accepted))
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

pub(crate) fn release(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Reply, Failure> {
    let targets = args.lookup.parse_all(&args.ids)?;
    let signature = command_signature(ctx.actor, &args.asked, None);
    let (done, written) = coordinated_for_answer_with_state(
        ctx.ws,
        ctx.actor,
        args.network,
        args.remote.as_deref(),
        &signature,
        |tx, _| -> Result<_, Failure> {
            let me = ctx.actor.label(tx.replica());
            let (st, mut tx) = tx.lend()?;
            write_each_issue(st, &targets, |issue| {
                let uid = issue.uid();
                let claim = me.claim_id_on(issue);
                if claim.is_none() && !me.holds_provisionally(issue) {
                    let mut message = format!("{} is not claimed by ", issue.key()).into_bytes();
                    message.extend_from_slice(me.as_bytes());
                    if let Some(held) = issue.claim() {
                        message.extend_from_slice(
                            format!("; it is held by {}", held.owner).as_bytes(),
                        );
                    }
                    return Err(Failure::bytes(Code::NotOwner, message));
                }
                let data = Payload::ending(args.reason.as_deref(), claim);
                tx.emit(OpName::Release, Some(uid), data.values, None)?;
                encodable(data.valid)
            })
        },
    )?;
    let st = view_after_write(ctx.ws, written, &[])?;
    let resolved = AnswerTargets::from_coordinated(&done, Vec::as_slice);
    let uids = resolved.resolve(ctx.ws, &st, &targets, AnswerPolicy::Release)?;
    let after = IssueRef::from_uids(&uids);
    let accepted = done.into_accepted();
    let mut result = Vec::with_capacity(after.len());
    let mut lines = Vec::with_capacity(after.len());
    for target in &after {
        let item = st.brief(target.resolve(&st)?);
        lines.push(issue_line("Released", &item.id, &item.title_text()));
        result.push(Value::from(item));
    }
    let outcome = Reply::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.retire_on_delivery(accepted))
}
