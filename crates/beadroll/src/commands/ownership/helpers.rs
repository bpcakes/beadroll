use std::collections::HashSet;
use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Format, Value, write};
use beadroll_core::op::OpName;
use beadroll_core::state::{Claim, Issue, State};
use beadroll_store::{Actor, Holder, Label, ensure_replica_id};
use beadroll_sync::{Accepted, Mode, Tx};

use super::super::next::ClaimNextArgs;
use super::super::show::ShownItem;
use super::super::{
    Context, Delivered, Failure, IssueRef, Payload, Retryability, UncontestedMode, encodable,
    need_tracker,
};

const BLOCKERS_NAMED: usize = 5;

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
        let mut seen = HashSet::new();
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

pub(super) fn reject_next_only_flags(args: &ClaimNextArgs) -> Result<(), Failure> {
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
