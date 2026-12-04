//! `bead claim`, `bead takeover` and `bead release`: ownership, coordinated with the remote
//! (`beadroll_sync::coordinated`): a claim is exclusive once the remote accepts it, and lasts until
//! a release, a close or a takeover.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Format, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::{printed_text, str_of};
use beadroll_store::{Actor, Label, ensure_replica_id, view_outline};
use beadroll_sync::{Mode, NetworkMode, Tx, coordinated};

use super::{
    Context, Failure, Line, Outcome, Payload, Tone, encodable, issue_line, need_tracker,
    resolve_arg, view_of,
};

/// The most blockers a claim's note names ([`blocked_notes`]); `bead blocked` lists the rest.
const BLOCKERS_NAMED: usize = 5;

/// The arguments the coordinated commands share.
pub(crate) struct OwnershipArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    /// The parsed command line as the receipt names it (`Namespace::asked`).
    pub(crate) asked: String,
}

/// The note describing how a claim was made.
pub(crate) fn claim_note(mode: Mode) -> &'static str {
    match mode {
        Mode::Online => "confirmed",
        Mode::Local => "local tracker, no remote",
        Mode::Offline => "PROVISIONAL: not exclusive until claimed online",
    }
}

/// A coordinated command's receipt signature: actor, args and request as spaced JSON with sorted
/// keys. The exact bytes are a compatibility contract so a retry recognises a receipt written by
/// another version.
pub(crate) fn command_signature(actor: &Actor, asked: &str, request: Option<&Value>) -> String {
    let json = |value: &Value| write(value, Format::SORTED_ASCII).unwrap_or_default();
    let request = request.map_or_else(|| "null".to_owned(), json);
    format!(
        "{{\"actor\": {}, \"args\": {asked}, \"request\": {request}}}",
        json(&actor.value)
    )
}

/// The claim step `claim`, `takeover` and `update --claim` share: the actor, the issues it names,
/// and the takeover's reason, if it is one.
pub(crate) struct ClaimStep<'a> {
    pub(crate) actor: &'a Actor,
    pub(crate) keys: &'a [OsString],
    pub(crate) takeover: Option<&'a OsStr>,
}

/// Whom the claim step found holding an issue it names, as its transaction read the issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// Another owner: a takeover's claim names theirs, with its reason beside it.
    Another,
    /// Nobody: the issue is claimed, and a takeover's reason recorded in the claim all the same.
    Nobody,
    /// The actor: nothing is written, so a takeover's reason is recorded nowhere.
    Actor,
}

impl ClaimStep<'_> {
    /// Claims each issue in `keys` for the actor, with generation one greater than its last, and
    /// leaves one the actor already holds as it is; a takeover replaces the owner. A done issue, a
    /// disputed status or another owner's claim without a takeover refuses the whole transaction.
    pub(crate) fn run(&self, tx: &mut Tx<'_>, mode: Mode) -> Result<Mode, Failure> {
        self.run_finding(tx, mode).map(|(mode, _)| mode)
    }

    /// [`ClaimStep::run`], and whom it found holding each issue it names, by its id, once each.
    /// A takeover's reason goes into every claim it writes, of an issue another owner held or
    /// nobody did, so that what its answer says was given is in the journal, where `recap` reads
    /// it.
    pub(crate) fn run_finding(
        &self,
        tx: &mut Tx<'_>,
        mode: Mode,
    ) -> Result<(Mode, Vec<(EventId, Found)>), Failure> {
        let me = self.actor.label(tx.replica());
        // read as it was before anything is emitted, without a copy (roll-lqjj.29)
        let (st, mut tx) = tx.lend()?;
        need_tracker(st)?;
        let mut found = Vec::new();
        // an issue named twice is claimed once: the state lent is the one before this step wrote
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
                found.push((issue.uid(), Found::Actor));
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
            (data.values).insert("mode".into(), Value::from(mode.as_str()));
            let generation = issue.claim_generation().plus_one().ok_or_else(|| {
                Failure::new(
                    Code::Validation,
                    format!(
                        "{}: claim generation is beyond what bead counts",
                        issue.key()
                    ),
                )
            })?;
            (data.values).insert("generation".into(), Value::Int(generation));
            if let Some(reason) = self.takeover {
                // of an issue nobody held, the claim names none it takes over and keeps the reason
                // all the same: Format 1 reads a claim's reason with or without one, and `recap`
                // shows it ("claim: REASON")
                if let Some(held) = held {
                    (data.values).insert("takeover".into(), Value::from(held.id.to_string()));
                }
                data.set_text("reason", reason);
            }
            tx.emit(
                OpName::Claim,
                Some(&issue.uid().to_string()),
                data.values,
                None,
            )?;
            encodable(data.valid)?;
            let whom = if held.is_some() {
                Found::Another
            } else {
                Found::Nobody
            };
            found.push((issue.uid(), whom));
        }
        Ok((mode, found))
    }
}

/// A retry recognised from its receipt may refer to a claim that has since changed hands. Report
/// that change rather than reporting a claim the actor no longer holds.
pub(crate) fn still_held(ctx: &Context<'_>, st: &State, keys: &[OsString]) -> Result<(), Failure> {
    let me = ctx.actor.label(&ensure_replica_id(&ctx.ws.settings)?);
    keys.iter()
        .try_for_each(|key| holds(&me, resolve_arg(st, key)?))
}

/// [`still_held`], of one issue: ALREADY_CLAIMED when another owner holds it now, NOT_OWNER when
/// the claim has ended.
pub(crate) fn still_holds(ctx: &Context<'_>, issue: &Issue) -> Result<(), Failure> {
    let me = ctx.actor.label(&ensure_replica_id(&ctx.ws.settings)?);
    holds(&me, issue)
}

/// That `me` holds `issue` still, or why not: [`still_holds`].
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

/// Each issue's detail, as `claim`, `takeover` and `update` answer with it, in the order given:
/// the issues that depend on them (roll-lqjj.20) and readiness (roll-lqjj.24) found once for all of
/// them, rather than by reading every issue's edges and walking its ancestors again for each.
pub(crate) fn details(st: &State, keys: &[OsString]) -> Result<Vec<Object>, Failure> {
    let issues = (keys.iter())
        .map(|key| resolve_arg(st, key))
        .collect::<Result<Vec<_>, Failure>>()?;
    details_of(st, &issues)
}

/// [`details`], of issues already found.
pub(crate) fn details_of(st: &State, issues: &[&Issue]) -> Result<Vec<Object>, Failure> {
    let details = st.details_of(issues.iter().copied());
    (issues.iter())
        .map(|issue| Ok(details.of(issue.hydrated()?)))
        .collect()
}

/// A named blocker and its confirmed holder, provisional claimants, or status.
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

/// Describe up to [`BLOCKERS_NAMED`] blockers per claimed issue, in first-occurrence order.
pub(crate) fn blocked_notes(st: &State, details: &[Object]) -> Vec<String> {
    let mut seen = HashSet::new();
    let targets: Vec<_> = details
        .iter()
        .filter(|item| item.get("blocked") == Some(&Value::Bool(true)))
        .filter_map(|item| item.get("id")?.as_str())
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

/// `bead claim`: takes ownership of each issue; one that something blocks is claimed all the same,
/// and a note says what blocks it ([`blocked_notes`]).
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
    let result = details(&st, &args.ids)?;
    let mut lines: Vec<Line> = result
        .iter()
        .map(|item| format!("{} ({})", issue_line("Claimed", item), claim_note(mode)).into())
        .collect();
    if ctx.output == super::OutputMode::Human {
        let notes = blocked_notes(&st, &result).into_iter();
        lines.extend(notes.map(|note| Line::toned(Tone::Warning, note)));
    }
    let result = Value::from(result);
    Ok(Outcome::new(result, lines).answered_from(st))
}

/// `bead takeover`: replaces the current owner of each issue, after investigating; it must be
/// coordinated online and give its reason. An issue nobody held is claimed, and its answer says
/// so, with the reason, which the claim records; one the actor held already is left as it is, and
/// its answer marks it `unchanged` and says the reason is not recorded rather than echoing it. A
/// takeover recognised from its receipt was written by an earlier run, whose findings are not
/// known here: each issue is answered as taken over.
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
    // whom the attempt the remote accepted found holding each issue: the last round's, the one
    // it published; none when an earlier run's was recognised from its receipt
    let mut found = Vec::new();
    // Online only: an offline takeover was refused above.
    coordinated(
        ctx.ws,
        ctx.actor,
        NetworkMode::Online,
        args.remote.as_deref(),
        &signature,
        |tx, mode| {
            let (mode, now) = step.run_finding(tx, mode)?;
            found = now;
            Ok::<_, Failure>(mode)
        },
    )?;
    let st = view_of(ctx.ws, &args.ids)?;
    still_held(ctx, &st, &args.ids)?;
    let issues = (args.ids.iter())
        .map(|key| resolve_arg(&st, key))
        .collect::<Result<Vec<_>, Failure>>()?;
    let mut result = details_of(&st, &issues)?;
    let reason = printed_text(reason.as_bytes());
    let mut lines: Vec<Line> = Vec::new();
    let mut notes = Vec::new();
    for (item, issue) in result.iter_mut().zip(&issues) {
        let generation = item
            .get("claim")
            .and_then(|claim| claim.get("generation"))
            .map(str_of)
            .unwrap_or_default();
        let id = item.get("id").map(str_of).unwrap_or_default();
        let whom = (found.iter()).find_map(|(uid, whom)| (*uid == issue.uid()).then_some(*whom));
        lines.push(Line::from(match whom {
            Some(Found::Another) | None => {
                format!("Took over {id} (generation {generation}): {reason}")
            }
            Some(Found::Nobody) => {
                format!("Claimed {id} (generation {generation}, nobody held it): {reason}")
            }
            Some(Found::Actor) => {
                item.insert("unchanged".into(), Value::from("already yours"));
                notes.push(format!(
                    "{id} was already yours: the reason given is not recorded"
                ));
                format!("Already yours: {id} (generation {generation})")
            }
        }));
    }
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    let result = Value::from(result);
    Ok(Outcome::new(result, lines).answered_from(st))
}

/// `bead release`: gives up the actor's claim on each issue, or its offline claim.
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
            // read as it was before anything is emitted, without a copy (roll-lqjj.29)
            let (st, mut tx) = tx.lend()?;
            need_tracker(st)?;
            // an issue named twice is released once, as `close X X` closes it once
            let mut seen = std::collections::HashSet::new();
            for key in &args.ids {
                let issue = resolve_arg(st, key)?;
                if !seen.insert(issue.uid()) {
                    continue;
                }
                let uid = issue.uid().to_string();
                let held = issue.claim();
                // the reason given, for a confirmed claim and a provisional one alike: what `recap`
                // shows of the release
                let mut data = Payload::new();
                if let Some(reason) = args.reason.as_deref().filter(|r| !r.is_empty()) {
                    data.set_text("reason", reason);
                }
                if let Some(held) = held.filter(|held| me.is(&held.owner)) {
                    (data.values).insert("claim".into(), Value::from(held.id.to_string()));
                    tx.emit(OpName::Release, Some(&uid), data.values, None)?;
                    encodable(data.valid)?;
                } else if issue.provisional_claims().iter().any(|p| me.is(&p.owner)) {
                    tx.emit(OpName::Release, Some(&uid), data.values, None)?;
                    encodable(data.valid)?;
                } else {
                    // Keep the label's original bytes for the error message.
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
    let result: Vec<Object> = args
        .ids
        .iter()
        .map(|key| Ok(st.brief(resolve_arg(&st, key)?)))
        .collect::<Result<_, Failure>>()?;
    let lines = result
        .iter()
        .map(|item| issue_line("Released", item))
        .collect();
    let result = Value::from(result);
    Ok(Outcome::new(result, lines).answered_from(st))
}
