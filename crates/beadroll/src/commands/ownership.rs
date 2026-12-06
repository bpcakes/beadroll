use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Format, Value, write};
use beadroll_core::op::OpName;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::printed_text;
use beadroll_core::view::Detail;
use beadroll_store::{Actor, Label, ensure_replica_id, view_outline};
use beadroll_sync::{Accepted, Mode, NetworkMode, Tx, coordinated, coordinated_until_answered};

use super::{
    Context, Delivered, Failure, Line, Outcome, Payload, Tone, encodable, issue_line, need_tracker,
    resolve_arg, view_of,
};

const BLOCKERS_NAMED: usize = 5;

pub(crate) struct OwnershipArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) asked: String,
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
    pub(crate) keys: &'a [OsString],
    pub(crate) takeover: Option<&'a OsStr>,
}

impl ClaimStep<'_> {
    pub(crate) fn run(&self, tx: &mut Tx<'_>, mode: Mode) -> Result<Mode, Failure> {
        self.run_claiming(tx, mode).map(|(mode, _)| mode)
    }

    pub(crate) fn run_claiming(
        &self,
        tx: &mut Tx<'_>,
        mode: Mode,
    ) -> Result<(Mode, Vec<EventId>), Failure> {
        let me = self.actor.label(tx.replica());
        let (st, mut tx) = tx.lend()?;
        need_tracker(st)?;
        let mut claims = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for key in self.keys {
            let issue = resolve_arg(st, key)?;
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
                return Err(Failure::new(
                    Code::StatusConflict,
                    format!(
                        "{} has a disputed status; settle it before claiming",
                        issue.key()
                    ),
                ));
            }
            if held.is_some_and(|held| me.is(&held.owner)) {
                continue;
            }
            if let Some(held) = held
                && self.takeover.is_none()
            {
                return Err(Failure::new(
                    Code::AlreadyClaimed,
                    format!(
                        "{} is claimed by {} (generation {}, since {})",
                        issue.key(),
                        held.owner,
                        held.generation,
                        held.since()
                    ),
                ));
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
        Ok((mode, claims))
    }
}

pub(crate) fn still_held(ctx: &Context<'_>, st: &State, keys: &[OsString]) -> Result<(), Failure> {
    let me = ctx.actor.label(&ensure_replica_id(&ctx.ws.settings)?);
    keys.iter()
        .try_for_each(|key| holds(&me, resolve_arg(st, key)?))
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
    keys: &[OsString],
    mut map: impl FnMut(Detail) -> T,
) -> Result<Vec<T>, Failure> {
    let issues = (keys.iter())
        .map(|key| resolve_arg(st, key))
        .collect::<Result<Vec<_>, Failure>>()?;
    map_details_of(st, &issues, &mut map)
}

pub(crate) fn map_details_of<T>(
    st: &State,
    issues: &[&Issue],
    mut map: impl FnMut(Detail) -> T,
) -> Result<Vec<T>, Failure> {
    let details = st.details_of(issues.iter().copied());
    let mut out = Vec::with_capacity(issues.len());
    for issue in issues {
        out.push(map(details.of(issue.hydrated()?)));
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

pub(crate) fn claim(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Outcome, Failure> {
    let step = ClaimStep {
        actor: ctx.actor,
        keys: &args.ids,
        takeover: None,
    };
    let signature = command_signature(ctx.actor, &args.asked, None);
    let mode = coordinated(
        ctx.ws,
        ctx.actor,
        args.network,
        args.remote.as_deref(),
        &signature,
        |tx, mode| step.run(tx, mode),
    )?;
    let st = view_of(ctx.ws, &args.ids)?;
    if mode != Mode::Offline {
        still_held(ctx, &st, &args.ids)?;
    }
    let note = claim_note(mode);
    let mut lines = Vec::with_capacity(args.ids.len());
    let mut blocked = Vec::new();
    let result = map_details(&st, &args.ids, |item| {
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
        Value::from(item)
    })?;
    if !blocked.is_empty() {
        let notes = blocked_notes(&st, &blocked).into_iter();
        lines.extend(notes.map(|note| Line::toned(Tone::Warning, note)));
    }
    Ok(Outcome::new(Value::Array(result), lines).answered_from(st))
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
    let step = ClaimStep {
        actor: ctx.actor,
        keys: &args.ids,
        takeover: Some(reason),
    };
    let signature = command_signature(ctx.actor, &args.asked, None);
    let mut local = Vec::new();
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, mode| {
            let (mode, claims) = step.run_claiming(tx, mode)?;
            if mode == Mode::Local {
                local = claims;
            }
            Ok::<_, Failure>(mode)
        },
    )?;
    // Answer from the claims the accepted attempt wrote, not from what a round saw: a rejected
    // round can be followed by one that recognises an earlier run's attempt by its receipt.
    let written = done.accepted.as_ref().map_or(local, events_in);
    let st = view_of(ctx.ws, &args.ids)?;
    if let Err(gone) = still_held(ctx, &st, &args.ids) {
        if let Some(accepted) = done.accepted {
            accepted.retire()?;
        }
        return Err(gone);
    }
    let issues = (args.ids.iter())
        .map(|key| resolve_arg(&st, key))
        .collect::<Result<Vec<_>, Failure>>()?;
    let (result, lines) = taken_over(&st, &issues, &written, &printed_text(reason.as_bytes()))?;
    let retire = (done.accepted).map(|accepted| Delivered::new(move || Ok(accepted.retire()?)));
    let outcome = Outcome::new(Value::Array(result), lines).answered_from(st);
    Ok(outcome.once_delivered(retire))
}

struct TakenOverItem {
    detail: Detail,
    unchanged: Option<&'static str>,
}

impl From<TakenOverItem> for Value {
    fn from(item: TakenOverItem) -> Value {
        item.detail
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
    let result = map_details_of(st, issues, |detail| {
        let generation = detail
            .claim
            .as_ref()
            .map(|claim| claim.generation.to_string())
            .unwrap_or_default();
        let id = detail.id.as_str();
        let taken = detail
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
        Value::from(TakenOverItem { detail, unchanged })
    })?;
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    Ok((result, lines))
}

fn events_in(accepted: &Accepted) -> Vec<EventId> {
    (accepted.events().iter())
        .filter_map(|event| EventId::parse(event.get("id")?.as_str()?))
        .collect()
}

pub(crate) fn release(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Outcome, Failure> {
    let signature = command_signature(ctx.actor, &args.asked, None);
    coordinated(
        ctx.ws,
        ctx.actor,
        args.network,
        args.remote.as_deref(),
        &signature,
        |tx, mode| -> Result<Mode, Failure> {
            let me = ctx.actor.label(tx.replica());
            let (st, mut tx) = tx.lend()?;
            need_tracker(st)?;
            let mut seen = std::collections::HashSet::new();
            for key in &args.ids {
                let issue = resolve_arg(st, key)?;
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
            Ok(mode)
        },
    )?;
    let st = view_outline(ctx.ws)?;
    let mut result = Vec::with_capacity(args.ids.len());
    let mut lines = Vec::with_capacity(args.ids.len());
    for key in &args.ids {
        let item = st.brief(resolve_arg(&st, key)?);
        lines.push(issue_line("Released", &item.id, &item.title_text()));
        result.push(Value::from(item));
    }
    Ok(Outcome::new(Value::Array(result), lines).answered_from(st))
}
