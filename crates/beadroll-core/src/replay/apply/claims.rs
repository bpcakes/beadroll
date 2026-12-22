use std::sync::Arc;

use super::{CLAIM_GENERATION_EXHAUSTED, Ctx, Held};
use crate::event::{Field, status};
use crate::id::EventId;
use crate::json::Value;
use crate::op::{CONFIRMED, Claiming, Ending, IntegerField, OpName};
use crate::state::{
    Claim, ClaimEnding, EndedClaim, Issue, LostClaim, PlacedTip, Provisional, ReleasedOffline,
    ReopenNote, Target, ValueField, actor_of,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndingKind {
    Delete,
    Close,
}

impl EndingKind {
    fn status(self) -> &'static str {
        match self {
            EndingKind::Delete => status::TOMBSTONE,
            EndingKind::Close => status::CLOSED,
        }
    }

    fn op(self) -> OpName {
        match self {
            EndingKind::Delete => OpName::Delete,
            EndingKind::Close => OpName::Close,
        }
    }

    fn ending(self) -> ClaimEnding {
        match self {
            EndingKind::Delete => ClaimEnding::Delete,
            EndingKind::Close => ClaimEnding::Close,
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
        if c.claim.is_some_and(Held::owns_work) {
            if let Some(update) = c.record_tip() {
                issue.work.update_confirmed(update);
            }
        } else {
            remove_provisional_for_owner(issue, who);
            issue.provisional_claims.push(Provisional {
                id: c.eid,
                owner: c.name(who),
                machine: Arc::clone(c.event.trace.shared_replica()),
                agent: actor_name(c, "agent"),
                thread: actor_name(c, "thread"),
                where_: c.place.cloned(),
            });
            if let Some(update) = c.record_tip() {
                issue.work.update_provisional(c.eid, update);
            }
            if c.claim.is_none() {
                c.write_status(issue, status::IN_PROGRESS, None, &[]);
            }
        }
    } else if c.claim.is_none() || takes_over(c.claim, claiming) {
        let next = issue
            .claim_generation
            .plus_one()
            .ok_or(CLAIM_GENERATION_EXHAUSTED)?;
        let assignee_before = match &issue.claim {
            Some(held) => held.assignee_before.clone(),
            None => issue.get(Field::Assignee).cloned().unwrap_or(Value::Null),
        };
        // The temporary takeover never promotes the operator's offline work.
        let tip = if c.event.reclaimed(c.eid).is_some() {
            issue.work.take_confirmed()
        } else {
            remove_provisional_for_owner(issue, who);
            PlacedTip::new(c.eid, c.place)
        };
        end_claim(c, issue, ClaimEnding::Takeover, claiming.reason.as_deref());
        let given = claiming
            .generation
            .as_ref()
            .filter(|g| !g.is_zero())
            .map(IntegerField::number);
        issue.claim_generation = given.filter(|given| *given > next).unwrap_or(next);
        let mode = (claiming.mode.as_deref())
            .filter(|m| !m.is_empty())
            .unwrap_or(CONFIRMED);
        issue.claim = Some(Box::new(Claim {
            id: c.eid,
            owner: c.name(who),
            machine: Arc::clone(c.event.trace.shared_replica()),
            agent: actor_name(c, "agent"),
            thread: actor_name(c, "thread"),
            generation: issue.claim_generation.clone(),
            mode: c.name(mode),
            where_: c.place.cloned(),
            assignee_before,
        }));
        issue.work.start_confirmed(c.eid, tip);
        c.write_status(issue, status::IN_PROGRESS, None, &[]);
        c.write(issue, ValueField::ASSIGNEE, Value::from(who), &[]);
    } else if c.claim.is_some_and(|held| !held.owns_work()) {
        let held_by =
            (issue.claim.as_ref()).map_or_else(|| c.name(""), |held| Arc::clone(&held.owner));
        issue.lost(LostClaim {
            by: c.name(who),
            held_by,
            event: c.eid,
        });
        return Ok(false);
    } else if let Some(update) = c.record_tip() {
        issue.work.update_confirmed(update);
    }
    Ok(true)
}

pub(super) fn release(c: &Ctx<'_>, issue: &mut Issue, ending: &Ending) -> bool {
    let named = ending.claim.as_ref();
    let named_id = named.and_then(Target::id);
    if named_id.is_some_and(|named| c.superseded.contains(&named)) {
        return c.stale(issue, OpName::Release, named.cloned());
    }
    if named_id.is_some_and(|named| Some(named) == issue.work.confirmed_claim) {
        issue
            .work
            .record_confirmed_ending(c.eid, |id| c.k.saw_at(c.at, id));
    }
    if let Some(held) = c.claim.filter(|held| Some(held.id) == named_id) {
        let before = assignee_before(issue);
        let owner = match held.reclaimed_from.and_then(|id| c.k.events.get(&id)) {
            Some(prior) => c.name(&actor_of(prior)),
            None => issue
                .claim
                .as_ref()
                .map_or_else(|| c.name(c.who), |claim| Arc::clone(&claim.owner)),
        };
        // Preserve an unseen concurrent tip from the original holder across reclaim.
        let keeps_unseen_tip = held.reclaimed_from.is_some()
            && issue
                .work
                .confirmed
                .as_ref()
                .is_some_and(|tip| !c.k.saw_at(c.at, tip.event));
        if held.mine
            && !keeps_unseen_tip
            && let Some(update) = c.record_tip()
        {
            issue.work.update_confirmed(update);
        }
        let tip = issue.work.take_confirmed();
        end_claim(c, issue, ClaimEnding::Release, ending.reason.as_deref());
        issue.work.release_confirmed(c.eid, held.id, owner, tip);
        c.write_status(issue, status::OPEN, None, &[held.id]);
        c.write(issue, ValueField::ASSIGNEE, before, &[held.id]);
    } else if issue.provisional_claims.iter().any(|p| *p.owner == *c.who) {
        let (released, kept) = (std::mem::take(&mut issue.provisional_claims).into_iter())
            .partition(|p| *p.owner == *c.who);
        issue.provisional_claims = kept;
        let released: Vec<Provisional> = released;
        let reason = ending
            .reason
            .as_deref()
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned);
        let mut last_tip = None;
        let mut claim_ids = Vec::with_capacity(released.len());
        for offline in released {
            claim_ids.push(offline.id);
            if let Some(tip) = issue.work.take_provisional(offline.id) {
                last_tip = Some(tip);
            }
            issue.released(ReleasedOffline {
                claim: offline,
                ending: c.eid,
                ended_by: c.name(c.who),
                reason: reason.clone(),
            });
        }
        if let Some(tip) = PlacedTip::new(c.eid, c.place) {
            last_tip = Some(tip);
        }
        if c.claim.is_none()
            && let Some(&claim_id) = claim_ids.last()
        {
            issue.work.release_provisional(
                c.eid,
                claim_id,
                &claim_ids,
                c.name(c.who),
                last_tip,
                c.k,
            );
            if issue.provisional_claims.is_empty() {
                c.write_status(issue, status::OPEN, None, &[]);
            }
        }
    } else {
        return c.stale(issue, OpName::Release, named.cloned());
    }
    true
}

pub(super) fn close(c: &Ctx<'_>, issue: &mut Issue, ending: &Ending, kind: EndingKind) -> bool {
    let named = ending.claim.as_ref().filter(|named| !named.is_empty());
    let named_id = named.and_then(Target::id);
    let superseded = named_id.is_some_and(|named| c.superseded.contains(&named));
    if !superseded
        && (named.is_none() || named_id.is_some_and(|id| Some(id) == issue.work.confirmed_claim))
    {
        issue
            .work
            .record_confirmed_ending(c.eid, |id| c.k.saw_at(c.at, id));
    }
    let current = c.claim.is_some_and(|held| Some(held.id) == named_id);
    if named.is_some() && (superseded || !current) {
        return c.stale(issue, kind.op(), named.cloned());
    }
    let supersede: Vec<EventId> = named_id.into_iter().collect();
    let reason = ending.reason.as_deref();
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
            c.write(issue, ValueField::ASSIGNEE, assignee, &supersede);
        }
        end_claim(c, issue, kind.ending(), reason);
    }
    if kind == EndingKind::Close {
        issue.provisional_claims.retain(|p| !c.k.saw_at(c.at, p.id));
        issue
            .work
            .clear_provisional_where(|id| c.k.saw_at(c.at, id));
        issue
            .work
            .clear_released_on_close(|id| c.k.saw_at(c.at, id));
        if let Some(place) = c.place {
            issue.closed_on = Some(std::sync::Arc::clone(place));
        }
    }
    true
}

pub(super) fn reopen(c: &Ctx<'_>, issue: &mut Issue, reason: Option<&str>) -> bool {
    c.write_status(issue, status::OPEN, None, &[]);
    issue.closed_on = None;
    issue.work.clear_on_reopen(|id| c.k.saw_at(c.at, id));
    issue
        .work
        .record_confirmed_ending(c.eid, |id| c.k.saw_at(c.at, id));
    if let Some(text) = reason.filter(|text| !text.is_empty()) {
        issue.note_reopen(ReopenNote {
            event: c.eid,
            by: c.name(c.who),
            reason: text.to_owned(),
        });
    }
    if let Some(held) = c.claim.filter(|held| c.k.saw_at(c.at, held.id)) {
        let before = assignee_before(issue);
        end_claim(c, issue, ClaimEnding::Reopen, reason);
        c.write(issue, ValueField::ASSIGNEE, before, &[held.id]);
    }
    true
}

fn assignee_before(issue: &Issue) -> Value {
    (issue.claim.as_ref()).map_or(Value::Null, |claim| claim.assignee_before.clone())
}

fn takes_over(claim: Option<Held>, claiming: &Claiming) -> bool {
    let named = claiming.takeover_of().and_then(Target::id);
    claim.is_some_and(|held| named == Some(held.id))
}

fn actor_name(c: &Ctx<'_>, key: &str) -> Option<Arc<str>> {
    c.event
        .trace
        .actor()?
        .get(key)?
        .as_str()
        .map(|name| c.name(name))
}

fn remove_provisional_for_owner(issue: &mut Issue, who: &str) {
    issue.provisional_claims.retain(|p| {
        if *p.owner == *who {
            issue.work.take_provisional(p.id);
            false
        } else {
            true
        }
    });
}

fn end_claim(c: &Ctx<'_>, issue: &mut Issue, how: ClaimEnding, reason: Option<&str>) {
    if let Some(claim) = issue.claim.take() {
        issue.work.clear_confirmed();
        issue
            .work
            .record_confirmed_ending(c.eid, |id| c.k.saw_at(c.at, id));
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
