//! Applies ownership events: current owners, ended and lost claims, and claim endings that arrive
//! too late.

use std::sync::Arc;

use super::{CLAIM_GENERATION_EXHAUSTED, Ctx, Held};
use crate::event::{Field, status};
use crate::id::EventId;
use crate::journal::Event;
use crate::json::Value;
use crate::op::{Claiming, Ending, IntegerField};
use crate::state::{Claim, EndedClaim, Issue, LostClaim, Provisional};

/// How an issue and its claim end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndingKind {
    /// `delete`: the issue becomes a tombstone, with who deleted it, when and why.
    Delete,
    /// `close`: the issue is closed where it was closed, and the provisional claims it saw end.
    Close,
}

impl EndingKind {
    /// The status the issue is left with.
    fn status(self) -> &'static str {
        match self {
            EndingKind::Delete => status::TOMBSTONE,
            EndingKind::Close => status::CLOSED,
        }
    }

    /// The operation that ends the claim, as its history records it.
    fn op(self) -> &'static str {
        match self {
            EndingKind::Delete => "delete",
            EndingKind::Close => "close",
        }
    }
}

pub(super) fn claim(
    c: &Ctx<'_>,
    issue: &mut Issue,
    claiming: &Claiming,
) -> Result<bool, &'static str> {
    let who = c.who;
    if claiming.provisional() {
        // Provisional: never displaces a confirmed owner.
        if !c.claim.is_some_and(|held| held.mine) {
            issue.provisional_claims.retain(|p| *p.owner != *who);
            issue.provisional_claims.push(Provisional {
                id: c.eid,
                owner: c.name(who),
                machine: Arc::clone(c.event.trace.shared_replica()),
                agent: actor_text(c.event.trace, "agent").map(|agent| c.name(agent)),
                thread: actor_text(c.event.trace, "thread").map(|thread| c.name(thread)),
                where_: c.place.cloned(),
            });
            if c.claim.is_none() {
                c.write_status(issue, "in_progress", None, &[]);
            }
        }
    } else if c.claim.is_none() || takes_over(c.claim, claiming) {
        // Refuse exhaustion before ending an owner or changing any of the issue's fields.
        let next = issue
            .claim_generation
            .plus_one()
            .ok_or(CLAIM_GENERATION_EXHAUSTED)?;
        // the assignee before any claim: a takeover's owner gives back what the first one would
        let assignee_before = match &issue.claim {
            Some(held) => held.assignee_before.clone(),
            None => issue.get(Field::Assignee).cloned().unwrap_or(Value::Null),
        };
        end_claim(c, issue, "takeover", claiming.reason.as_deref());
        // Choose the greater of the incremented and proposed generations, keeping the first on ties.
        let given = claiming
            .generation
            .as_ref()
            .filter(|g| !g.is_zero())
            .map(IntegerField::number);
        issue.claim_generation = given.filter(|given| *given > next).unwrap_or(next);
        let mode = (claiming.mode.as_deref())
            .filter(|m| !m.is_empty())
            .unwrap_or("online");
        issue.claim = Some(Box::new(Claim {
            id: c.eid,
            owner: c.name(who),
            machine: Arc::clone(c.event.trace.shared_replica()),
            agent: actor_text(c.event.trace, "agent").map(|agent| c.name(agent)),
            thread: actor_text(c.event.trace, "thread").map(|thread| c.name(thread)),
            generation: issue.claim_generation.clone(),
            mode: c.name(mode),
            where_: c.place.cloned(),
            assignee_before,
        }));
        issue.provisional_claims.retain(|p| *p.owner != *who);
        c.write_status(issue, "in_progress", None, &[]);
        c.write(issue, Field::Assignee, Value::from(who), &[]);
    } else if c.claim.is_some_and(|held| !held.mine) {
        // Nothing has changed the issue's claim: it is still the one held before this event.
        let held_by =
            (issue.claim.as_ref()).map_or_else(|| c.name(""), |held| Arc::clone(&held.owner));
        issue.lost(LostClaim {
            by: c.name(who),
            held_by,
            event: c.eid,
        });
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn release(c: &Ctx<'_>, issue: &mut Issue, ending: &Ending) -> bool {
    let named = ending.claim.as_deref();
    let named_id = named.and_then(EventId::parse);
    if named_id.is_some_and(|named| c.superseded.contains(&named)) {
        return c.stale(issue, named);
    }
    if let Some(held) = c.claim.filter(|held| Some(held.id) == named_id) {
        let before = assignee_before(issue);
        end_claim(c, issue, "release", ending.reason.as_deref());
        c.write_status(issue, "open", None, &[held.id]);
        c.write(issue, Field::Assignee, before, &[held.id]);
    } else if issue.provisional_claims.iter().any(|p| *p.owner == *c.who) {
        let (released, kept) = (std::mem::take(&mut issue.provisional_claims).into_iter())
            .partition(|p| *p.owner == *c.who);
        issue.provisional_claims = kept;
        let released: Vec<Provisional> = released;
        for offline in released {
            issue.released(offline);
        }
        if c.claim.is_none() && issue.provisional_claims.is_empty() {
            c.write_status(issue, "open", None, &[]);
        }
    } else {
        return c.stale(issue, named); // a delayed release from an owner that has since been replaced
    }
    true
}

/// `close` and `delete` (`kind`): both may name the claim they end.
pub(super) fn close(c: &Ctx<'_>, issue: &mut Issue, ending: &Ending, kind: EndingKind) -> bool {
    let named = ending.claim.as_deref().filter(|named| !named.is_empty());
    let named_id = named.and_then(EventId::parse);
    let current = c.claim.is_some_and(|held| Some(held.id) == named_id);
    if named.is_some() && (named_id.is_some_and(|named| c.superseded.contains(&named)) || !current)
    {
        return c.stale(issue, named); // an owner replaced by a takeover
    }
    let supersede: Vec<EventId> = named_id.into_iter().collect();
    let reason = ending.reason.as_deref();
    // A close that names its claim knows about it, even when the claim's bytes arrived later.
    c.write_status(issue, kind.status(), reason, &supersede);
    if kind == EndingKind::Delete {
        let extra = issue.extra_mut();
        extra.insert("deleted_at".into(), Value::from(c.when));
        extra.insert("deleted_by".into(), Value::from(c.who));
        extra.insert(
            "delete_reason".into(),
            Value::from(reason.unwrap_or_default()),
        );
    }
    if c.claim
        .is_some_and(|held| named.is_some() || c.k.saw_at(c.at, held.id))
    {
        if kind == EndingKind::Close && named.is_some() {
            let assignee = issue.get(Field::Assignee).cloned().unwrap_or(Value::Null);
            c.write(issue, Field::Assignee, assignee, &supersede);
        }
        end_claim(c, issue, kind.op(), None);
    }
    if kind == EndingKind::Close {
        issue.provisional_claims.retain(|p| !c.k.saw_at(c.at, p.id));
        if let Some(place) = c.place {
            issue.closed_on = Some(std::sync::Arc::clone(place));
        }
    }
    true
}

pub(super) fn reopen(c: &Ctx<'_>, issue: &mut Issue) -> bool {
    c.write_status(issue, "open", None, &[]);
    issue.closed_on = None;
    if let Some(held) = c.claim.filter(|held| c.k.saw_at(c.at, held.id)) {
        // an end of the claim as a release is: the assignee goes back to what it was before
        let before = assignee_before(issue);
        end_claim(c, issue, "reopen", None);
        c.write(issue, Field::Assignee, before, &[held.id]);
    }
    true
}

/// The assignee `issue` had before its current claim, which ending the claim gives back; null
/// without a claim.
fn assignee_before(issue: &Issue) -> Value {
    (issue.claim.as_ref()).map_or(Value::Null, |claim| claim.assignee_before.clone())
}

/// Whether a claim takes over the current one by naming it.
fn takes_over(claim: Option<Held>, claiming: &Claiming) -> bool {
    let named = claiming.takeover_of().and_then(EventId::parse);
    claim.is_some_and(|held| named == Some(held.id))
}

/// A member of the event's actor, as the claim records it.
fn actor_text<'a>(trace: &'a Event, key: &str) -> Option<&'a str> {
    (trace.actor())
        .and_then(|actor| actor.get(key))
        .and_then(Value::as_str)
}

/// The issue's claim ended by this event, `how`, for `reason`.
fn end_claim(c: &Ctx<'_>, issue: &mut Issue, how: &'static str, reason: Option<&str>) {
    if let Some(claim) = issue.claim.take() {
        issue.ended(EndedClaim {
            claim: *claim,
            ending: c.eid,
            ended_by: c.name(c.who),
            how,
            reason: reason
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned),
        });
    }
}
