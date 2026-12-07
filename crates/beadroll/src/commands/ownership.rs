use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Format, Value, write};
use beadroll_core::op::OpName;
use beadroll_core::state::{Claim, Issue, State};
use beadroll_core::text::printed_text;
use beadroll_store::{Actor, Holder, Label, ensure_replica_id, view_outline};
use beadroll_sync::{
    Accepted, Mode, NetworkMode, Tx, coordinated_for_answer, coordinated_until_answered,
};

use super::bundle::{GitContextMode, build_context, context_uids};
use super::next::{ClaimNextArgs, ContextBundle};
use super::show::ShownItem;
use super::{
    AnswerPolicy, Context, Delivered, Failure, IssueRef, Line, Lookup, Outcome, Payload,
    Retryability, Tone, UncontestedMode, coordinated_targets, coordinated_view, encodable,
    issue_line, need_tracker, parse_fields, project_value, texts_in,
};

const BLOCKERS_NAMED: usize = 5;

pub(crate) struct OwnershipArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) asked: String,
    pub(crate) lookup: Lookup,
}

pub(crate) fn claim_note(mode: Mode) -> &'static str {
    match mode {
        Mode::Online => "confirmed",
        Mode::Local => "local tracker, no remote",
        Mode::Offline => "PROVISIONAL: not exclusive until claimed online",
    }
}

pub(crate) fn command_signature(actor: &Actor, asked: &str, request: Option<&Value>) -> String {
    let json = |value: &Value| write(value, Format::SORTED_ASCII).unwrap_or_default();
    let request = request.map_or_else(|| "null".to_owned(), json);
    format!(
        "{{\"actor\": {}, \"args\": {asked}, \"request\": {request}}}",
        json(&actor.value)
    )
}

pub(crate) struct ClaimStep<'a> {
    pub(crate) actor: &'a Actor,
    pub(crate) targets: &'a [IssueRef],
    pub(crate) takeover: Option<&'a OsStr>,
}

pub(crate) struct Claimed {
    pub(crate) mode: Mode,
    pub(crate) claims: Vec<EventId>,
    pub(crate) issues: Vec<EventId>,
}

impl ClaimStep<'_> {
    pub(crate) fn run(&self, tx: &mut Tx<'_>, mode: Mode) -> Result<Mode, Failure> {
        self.run_claiming(tx, mode).map(|claimed| claimed.mode)
    }

    pub(crate) fn run_claiming(&self, tx: &mut Tx<'_>, mode: Mode) -> Result<Claimed, Failure> {
        let replica = tx.replica().to_owned();
        let me = self.actor.label(&replica);
        let (st, mut tx) = tx.lend()?;
        need_tracker(st)?;
        let mut issues = Vec::with_capacity(self.targets.len());
        let mut claims = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for target in self.targets {
            let issue = target.resolve(st)?;
            issues.push(issue.uid());
            if !seen.insert(issue.uid()) {
                continue;
            }
            let held = issue.claim();
            if st.is_done(issue) {
                return Err(Failure::new(
                    Code::Validation,
                    format!("{} is {}", issue.key(), issue.status()),
                ));
            }
            if st.disputed(issue, Field::Status) {
                return Err(status_conflict_failure(st, issue));
            }
            if held.is_some_and(|held| me.is(&held.owner)) {
                continue;
            }
            if let Some(held) = held
                && self.takeover.is_none()
            {
                return Err(already_claimed_failure(self.actor, &replica, issue, held));
            }
            let mut data = Payload::new();
            data.set("mode", mode.as_str());
            let generation = issue.claim_generation().plus_one().ok_or_else(|| {
                Failure::new(
                    Code::Validation,
                    format!(
                        "{}: claim generation is beyond what bead counts",
                        issue.key()
                    ),
                )
            })?;
            data.set("generation", generation);
            if let Some(reason) = self.takeover {
                if let Some(held) = held {
                    data.set("takeover", held.id.to_string());
                }
                data.set_text("reason", reason);
            }
            let claim = tx.emit(
                OpName::Claim,
                Some(&issue.uid().to_string()),
                data.values,
                None,
            )?;
            encodable(data.valid)?;
            claims.push(claim);
        }
        Ok(Claimed {
            mode,
            claims,
            issues,
        })
    }
}

fn status_conflict_failure(st: &State, issue: &Issue) -> Failure {
    let alternatives: Vec<Value> = st
        .status_conflicts(issue)
        .into_iter()
        .map(Value::from)
        .collect();
    let details = Fields::new()
        .with("issue", issue.key())
        .with("uid", issue.uid().to_string())
        .with("field", "status")
        .with_non_empty("alternatives", alternatives)
        .into_value();
    Failure::new(
        Code::StatusConflict,
        format!(
            "{} has a disputed status; settle it before claiming",
            issue.key()
        ),
    )
    .with_details(details)
    .with_retryable(Retryability::NotRetryable)
    .with_hint(format!(
        "inspect with `bead show {}` and settle with `bead resolve {}`",
        issue.key(),
        issue.key()
    ))
}

fn already_claimed_failure(actor: &Actor, replica: &str, issue: &Issue, held: &Claim) -> Failure {
    let same_agent = actor.other_threads(replica).is_some_and(|others| {
        others
            .thread_of(&Holder {
                owner: &held.owner,
                machine: &held.machine,
                agent: held.agent.as_deref(),
                thread: held.thread.as_deref(),
            })
            .is_some()
    });
    let branch = held
        .where_
        .as_deref()
        .and_then(|place| place.get("branch"))
        .filter(|b| b.truthy())
        .cloned();
    let details = Fields::new()
        .with("issue", issue.key())
        .with("uid", issue.uid().to_string())
        .with("owner", &*held.owner)
        .with("generation", held.generation.clone())
        .with("since", held.since())
        .with_some("branch", branch)
        .with("same_agent_other_thread", same_agent)
        .into_value();
    let hint = if same_agent {
        format!(
            "if continuing your earlier session: bead takeover {} -r \"same task, new session\"",
            issue.key()
        )
    } else {
        "pick another ready issue with `bead claim --next`".to_owned()
    };
    Failure::new(
        Code::AlreadyClaimed,
        format!(
            "{} is claimed by {} (generation {}, since {})",
            issue.key(),
            held.owner,
            held.generation,
            held.since()
        ),
    )
    .with_details(details)
    .with_retryable(Retryability::NotRetryable)
    .with_hint(hint)
}

pub(crate) fn still_held_or_retire(
    ctx: &Context<'_>,
    st: &State,
    targets: &[IssueRef],
    accepted: &mut Option<Accepted>,
) -> Result<(), Failure> {
    let me = ctx.actor.label(&ensure_replica_id(&ctx.ws.settings)?);
    let check = targets
        .iter()
        .try_for_each(|target| holds(&me, target.resolve(st)?));
    if let Err(gone) = check {
        if let Some(accepted) = accepted.take() {
            accepted.retire()?;
        }
        return Err(gone);
    }
    Ok(())
}

pub(crate) fn still_holds(ctx: &Context<'_>, issue: &Issue) -> Result<(), Failure> {
    let me = ctx.actor.label(&ensure_replica_id(&ctx.ws.settings)?);
    holds(&me, issue)
}

fn holds(me: &Label, issue: &Issue) -> Result<(), Failure> {
    match issue.claim() {
        Some(held) if me.is(&held.owner) => Ok(()),
        Some(held) => Err(Failure::new(
            Code::AlreadyClaimed,
            format!(
                "{}: your claim was accepted but is now held by {}",
                issue.key(),
                held.owner
            ),
        )),
        None => Err(Failure::new(
            Code::NotOwner,
            format!(
                "{}: your claim was accepted but has since ended ({})",
                issue.key(),
                issue.status()
            ),
        )),
    }
}

pub(crate) fn map_details<T>(
    st: &State,
    targets: &[IssueRef],
    mut map: impl FnMut(ShownItem) -> T,
) -> Result<Vec<T>, Failure> {
    let issues = (targets.iter())
        .map(|target| target.resolve(st))
        .collect::<Result<Vec<_>, Failure>>()?;
    map_details_of(st, &issues, &mut map)
}

pub(crate) fn map_details_of<T>(
    st: &State,
    issues: &[&Issue],
    mut map: impl FnMut(ShownItem) -> T,
) -> Result<Vec<T>, Failure> {
    let details = st.details_of(issues.iter().copied());
    let mut out = Vec::with_capacity(issues.len());
    for issue in issues {
        let hydrated = issue.hydrated()?;
        out.push(map(ShownItem::from_hydrated(
            details.of(hydrated),
            hydrated,
        )));
    }
    Ok(out)
}

fn named_blocker(blocker: &Issue) -> String {
    let mut claims = Vec::new();
    if let Some(held) = blocker.claim() {
        claims.push(format!("held by {}", held.owner));
    }
    let provisional = blocker.provisional_claims();
    if !provisional.is_empty() {
        let owners: Vec<&str> = provisional.iter().map(|p| p.owner.as_ref()).collect();
        claims.push(format!("provisional claim by {}", owners.join(", ")));
    }
    if claims.is_empty() {
        claims.push(blocker.status().to_owned());
    }
    format!("{} ({})", blocker.key(), claims.join(", "))
}

pub(crate) fn blocked_notes(st: &State, blocked_ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let targets: Vec<_> = blocked_ids
        .iter()
        .map(String::as_str)
        .filter(|key| seen.insert(*key))
        .filter_map(|key| st.resolve(key))
        .collect();
    let shared = (targets.len() > 2).then(|| st.blocker_lists_for(&targets));
    let mut notes = Vec::new();
    for issue in targets {
        let key = issue.key();
        let blockers = match &shared {
            Some(lists) => lists.of(issue),
            None => st.open_blockers(issue),
        };
        if blockers.is_empty() {
            continue;
        }
        let count = blockers.len();
        let shown: Vec<String> = blockers
            .into_iter()
            .take(BLOCKERS_NAMED)
            .map(named_blocker)
            .collect();
        let more = match count.saturating_sub(BLOCKERS_NAMED) {
            0 => String::new(),
            more => format!(" and {more} more (bead blocked)"),
        };
        notes.push(format!("{key} is blocked by {}{more}", shown.join(", ")));
    }
    notes
}

pub(crate) fn retire_on_delivery(accepted: Option<Accepted>) -> Option<Delivered> {
    accepted.map(|accepted| Delivered::new(move || Ok(accepted.retire()?)))
}

pub(crate) fn claim(ctx: &Context<'_>, args: &ClaimNextArgs) -> Result<Outcome, Failure> {
    reject_next_only_flags(args)?;
    let projected = parse_fields(&args.filters.fields)?;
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
    let mut resolved = Vec::new();
    let mut done = coordinated_for_answer(
        ctx.ws,
        ctx.actor,
        own.network,
        own.remote.as_deref(),
        &signature,
        |tx, mode| {
            let claimed = step.run_claiming(tx, mode)?;
            resolved = claimed.issues;
            Ok::<_, Failure>(claimed.mode)
        },
    )?;
    let (events, policy) = (done.accepted_events(), AnswerPolicy::Claim);
    let (after, mut st) =
        coordinated_view(ctx.ws, done.origin, &resolved, events, &targets, policy)?;
    if args.bundle == ContextBundle::WithContext
        && let Some(first) = after.first()
    {
        let uid = first.resolve(&st)?.uid();
        let needed = context_uids(&st, uid);
        st = texts_in(ctx.ws, st, needed)?;
    }
    if done.mode != Mode::Offline {
        still_held_or_retire(ctx, &st, &after, &mut done.accepted)?;
    }
    let note = claim_note(done.mode);
    if args.bundle == ContextBundle::WithContext
        && let Some(first) = after.first()
    {
        let issue = first.resolve(&st)?;
        let built = build_context(ctx, &st, issue, GitContextMode::Include)?;
        let mut lines: Vec<Line> = vec![
            format!(
                "{} ({note})",
                issue_line("Claimed", issue.key(), issue.title())
            )
            .into(),
        ];
        lines.extend(built.lines);
        let value = match projected.as_deref() {
            Some(fields) => project_value(built.value, fields),
            None => built.value,
        };
        let outcome = Outcome::new(value, lines).answered_from(st);
        return Ok(outcome.once_delivered(retire_on_delivery(done.accepted)));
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
    let value = match projected.as_deref() {
        Some(fields) => project_value(Value::Array(result), fields),
        None => Value::Array(result),
    };
    let outcome = Outcome::new(value, lines).answered_from(st);
    Ok(outcome.once_delivered(retire_on_delivery(done.accepted)))
}

fn reject_next_only_flags(args: &ClaimNextArgs) -> Result<(), Failure> {
    let f = &args.filters;
    let bad = if !f.issue_type.is_empty() {
        Some("--type")
    } else if !f.label.is_empty() {
        Some("--label")
    } else if !f.exclude_label.is_empty() {
        Some("--exclude-label")
    } else if f.priority.is_some() {
        Some("--priority")
    } else if f.max_priority.is_some() {
        Some("--max-priority")
    } else if f.assignee.is_some() {
        Some("--assignee")
    } else if args.parent.is_some() {
        Some("--parent")
    } else if f.sort.is_some() {
        Some("--sort")
    } else if f.uncontested == UncontestedMode::Uncontested {
        Some("--uncontested")
    } else {
        None
    };
    if let Some(flag) = bad {
        return Err(Failure::usage(
            format!("{flag} is only used with `claim --next`"),
            "",
        ));
    }
    Ok(())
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
    let mut local = Vec::new();
    let mut resolved = Vec::new();
    let mut done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, mode| {
            let claimed = step.run_claiming(tx, mode)?;
            resolved = claimed.issues;
            if claimed.mode == Mode::Local {
                local = claimed.claims;
            }
            Ok::<_, Failure>(claimed.mode)
        },
    )?;
    // Answer from the accepted attempt, not from what a round saw: a rejected round can be
    // followed by one that recognises an earlier run's attempt by its receipt.
    let accepted_events = done.accepted_events();
    let written = done
        .accepted
        .as_ref()
        .map_or(local, |_| accepted_events.iter().map(|e| e.id).collect());
    let policy = AnswerPolicy::Claim;
    let (after, st) = coordinated_view(
        ctx.ws,
        done.origin,
        &resolved,
        accepted_events,
        &targets,
        policy,
    )?;
    still_held_or_retire(ctx, &st, &after, &mut done.accepted)?;
    let issues = (after.iter())
        .map(|target| target.resolve(&st))
        .collect::<Result<Vec<_>, Failure>>()?;
    let (result, lines) = taken_over(&st, &issues, &written, &printed_text(reason.as_bytes()))?;
    let outcome = Outcome::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.once_delivered(retire_on_delivery(done.accepted)))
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
    let mut resolved = Vec::new();
    let done = coordinated_for_answer(
        ctx.ws,
        ctx.actor,
        args.network,
        args.remote.as_deref(),
        &signature,
        |tx, mode| -> Result<Mode, Failure> {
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
                let uid = issue.uid().to_string();
                let held = issue.claim();
                let mut data = Payload::new();
                if let Some(reason) = args.reason.as_deref().filter(|r| !r.is_empty()) {
                    data.set_text("reason", reason);
                }
                if let Some(held) = held.filter(|held| me.is(&held.owner)) {
                    data.set("claim", held.id.to_string());
                    tx.emit(OpName::Release, Some(&uid), data.values, None)?;
                    encodable(data.valid)?;
                } else if issue.provisional_claims().iter().any(|p| me.is(&p.owner)) {
                    tx.emit(OpName::Release, Some(&uid), data.values, None)?;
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
            resolved = round;
            Ok(mode)
        },
    )?;
    let st = view_outline(ctx.ws)?;
    let policy = AnswerPolicy::Release;
    let after = coordinated_targets(ctx.ws, &st, &done, &resolved, &targets, policy)?;
    let mut result = Vec::with_capacity(after.len());
    let mut lines = Vec::with_capacity(after.len());
    for target in &after {
        let item = st.brief(target.resolve(&st)?);
        lines.push(issue_line("Released", &item.id, &item.title_text()));
        result.push(Value::from(item));
    }
    let outcome = Outcome::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.once_delivered(retire_on_delivery(done.accepted)))
}
