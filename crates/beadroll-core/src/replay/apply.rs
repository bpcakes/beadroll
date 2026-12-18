mod claims;
pub(super) mod create;
mod writes;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;

use crate::event::{BLOCKS, Field};
use crate::id::EventId;
use crate::journal::{Event, Rest};
use crate::json::{Fields, Object, Value};
use crate::op::{DepRemoval, Op, OpName};
use crate::replay::apply::claims::EndingKind;
use crate::state::{
    Awaiting, Comment, Edge, IdSet, Integrity, Issue, KeySpace, Knowledge, Meta, Runs, Stale,
    State, Target, ValueField,
};
use writes::{write_register, write_status};

pub(super) const CLAIM_GENERATION_EXHAUSTED: &str = "claim generation is beyond what bead counts";

pub(super) struct Doing<'a> {
    pub(super) at: usize,
    pub(super) id: EventId,
    pub(super) trace: &'a Event,
    pub(super) what: &'a Rest,
    pub(super) reclaims: Option<&'a HashMap<EventId, EventId>>,
}

impl Doing<'_> {
    fn reclaimed(&self, takeover: EventId) -> Option<EventId> {
        self.reclaims?.get(&takeover).copied()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Names(RefCell<HashSet<Arc<str>>>);

impl Names {
    pub(super) fn of(&self, name: &str) -> Arc<str> {
        let mut held = self.0.borrow_mut();
        if let Some(name) = held.get(name) {
            return Arc::clone(name);
        }
        let name: Arc<str> = Arc::from(name);
        held.insert(Arc::clone(&name));
        name
    }
}

pub(super) struct LocalStep<'a> {
    pub(super) k: &'a Knowledge,
    pub(super) event: &'a Doing<'a>,
    pub(super) names: &'a Names,
    pub(super) who: &'a str,
    pub(super) when: String,
    pub(super) comment_seq: u64,
    pub(super) superseded: &'a HashSet<EventId>,
}

pub(super) enum LocalOutcome<'a> {
    Applied,
    Ignored,
    Integrity(&'static str),
    Shared(LocalStep<'a>),
}

fn event_place<'a>(event: &'a Doing<'a>) -> Option<&'a Arc<Value>> {
    event.what.place.as_ref().filter(|place| place.truthy())
}

fn finish_applied(issue: &mut Issue, event: &Doing<'_>, place: Option<&Arc<Value>>, when: String) {
    if let Some(place) = place {
        issue.where_ = Some(Arc::clone(place));
    }
    if !event.what.imported {
        issue.stamps.updated_at = Value::from(when);
    }
}

pub(super) fn apply_local<'a>(
    uid: EventId,
    issue: &mut Issue,
    step: LocalStep<'a>,
) -> LocalOutcome<'a> {
    let applied = {
        let c = Ctx::from_step(uid, issue, &step);
        match &step.event.what.op {
            Op::Set(fields) => set(&c, issue, fields),
            Op::Claim(claiming) => match claims::claim(&c, issue, claiming) {
                Ok(applied) => applied,
                Err(problem) => return LocalOutcome::Integrity(problem),
            },
            Op::Release(ending) => claims::release(&c, issue, ending),
            Op::Close(ending) => claims::close(&c, issue, ending, EndingKind::Close),
            Op::Delete(ending) => claims::close(&c, issue, ending, EndingKind::Delete),
            Op::Reopen { reason } => claims::reopen(&c, issue, reason.as_deref()),
            Op::Comment { text, author } => {
                comment(&c, issue, step.comment_seq, text, author.as_deref())
            }
            Op::DepAdd { to, kind, meta } => dep_add(&c, issue, to, kind.as_deref(), meta),
            Op::DepRemove {
                target: DepRemoval::To(to),
                kind,
            } => dep_remove_local(&c, issue, to, kind.as_deref()),
            Op::DepRemove {
                target: DepRemoval::MissingTarget,
                ..
            } => false,
            Op::LabelAdd(labels) => label(&c, issue, labels, Labels::Add),
            Op::LabelRemove(labels) => label(&c, issue, labels, Labels::Remove),
            Op::LabelSet(labels) => label(&c, issue, labels, Labels::Set),
            Op::Init { .. }
            | Op::Create(_)
            | Op::DepRemove {
                target: DepRemoval::Key(_),
                ..
            }
            | Op::Quarantined
            | Op::Invalid
            | Op::Unknown(_) => return LocalOutcome::Shared(step),
        }
    };
    if applied {
        finish_applied(issue, step.event, event_place(step.event), step.when);
        LocalOutcome::Applied
    } else {
        LocalOutcome::Ignored
    }
}

pub(super) fn apply_event(
    st: &mut State,
    k: &Knowledge,
    event: &Doing<'_>,
    names: &Names,
    who: &str,
    when: String,
    superseded: &HashSet<EventId>,
) -> Result<bool, KeySpace> {
    match &event.what.op {
        Op::Init { prefix, name } => {
            if st.prefix.is_none() {
                st.prefix = prefix.as_deref().cloned();
                st.name = name.as_deref().cloned();
            }
            return Ok(false);
        }
        Op::Create(making) => {
            create::create(st, k, event, making, (who, &when), names)?;
            return Ok(false);
        }
        _ => {}
    }
    let Some((uid, issue)) = (event.what.issue.as_ref())
        .and_then(Target::id)
        .and_then(|uid| st.issues.get_mut(&uid).map(|issue| (uid, issue)))
    else {
        st.orphans += 1;
        return Ok(false);
    };
    let comment_seq = if matches!(&event.what.op, Op::Comment { .. }) {
        st.comment_count += 1;
        st.comment_count
    } else {
        0
    };
    let step = LocalStep {
        k,
        event,
        names,
        who,
        when,
        comment_seq,
        superseded,
    };
    let step = match apply_local(uid, issue, step) {
        LocalOutcome::Applied => return Ok(true),
        LocalOutcome::Ignored => return Ok(false),
        LocalOutcome::Integrity(problem) => {
            st.integrity.push(Integrity {
                event: Some(event.id),
                issue: Some(issue.key().to_owned()),
                problem: problem.to_owned(),
                origin: None,
            });
            return Ok(false);
        }
        LocalOutcome::Shared(step) => step,
    };
    let applied = {
        let c = Ctx::from_step(uid, issue, &step);
        match &event.what.op {
            Op::DepRemove {
                target: DepRemoval::Key(key),
                kind,
            } => dep_remove_key(
                &c,
                issue,
                &mut DepRemoveContext {
                    by_key: &st.by_key,
                    awaiting: &mut st.awaiting,
                    runs: &mut st.runs,
                },
                key,
                kind.as_deref(),
            ),
            Op::Quarantined | Op::Invalid | Op::Unknown(_) => true,
            Op::Init { .. }
            | Op::Create(_)
            | Op::Set(_)
            | Op::Claim(_)
            | Op::Release(_)
            | Op::Close(_)
            | Op::Reopen { .. }
            | Op::Delete(_)
            | Op::Comment { .. }
            | Op::DepAdd { .. }
            | Op::DepRemove { .. }
            | Op::LabelAdd(_)
            | Op::LabelRemove(_)
            | Op::LabelSet(_) => false,
        }
    };
    if applied {
        finish_applied(issue, event, event_place(event), step.when);
    }
    Ok(applied)
}

struct Ctx<'a> {
    k: &'a Knowledge,
    names: &'a Names,
    event: &'a Doing<'a>,
    at: usize,
    eid: EventId,
    uid: EventId,
    who: &'a str,
    when: &'a str,
    place: Option<&'a Arc<Value>>,
    claim: Option<Held>,
    superseded: &'a HashSet<EventId>,
}

#[derive(Clone, Copy)]
struct Held {
    id: EventId,
    mine: bool,
    reclaimed_from: Option<EventId>,
}

impl Held {
    fn owns_work(self) -> bool {
        self.mine && self.reclaimed_from.is_none()
    }
}

impl<'a> Ctx<'a> {
    fn from_step(uid: EventId, issue: &Issue, step: &'a LocalStep<'_>) -> Self {
        Self {
            k: step.k,
            names: step.names,
            event: step.event,
            at: step.event.at,
            eid: step.event.id,
            uid,
            who: step.who,
            when: &step.when,
            place: event_place(step.event),
            claim: issue.claim.as_ref().map(|held| Held {
                id: held.id,
                mine: *held.owner == *step.who,
                reclaimed_from: step.event.reclaimed(held.id),
            }),
            superseded: step.superseded,
        }
    }

    fn name(&self, name: &str) -> Arc<str> {
        self.names.of(name)
    }

    fn stale(&self, issue: &mut Issue, op: OpName, claim: Option<Target>) -> bool {
        issue.ignored(Stale {
            op,
            by: self.name(self.who),
            event: self.eid,
            claim,
        });
        false
    }

    fn write_status(
        &self,
        issue: &mut Issue,
        status: &str,
        reason: Option<&str>,
        supersede: &[EventId],
    ) {
        write_status(
            self.k,
            issue,
            (self.at, self.eid),
            status,
            self.when,
            reason,
            supersede,
        );
    }

    fn write(&self, issue: &mut Issue, field: ValueField, value: Value, supersede: &[EventId]) {
        write_register(self.k, issue, field, (self.at, self.eid), value, supersede);
    }
}

fn record_holder_comment_tip(c: &Ctx<'_>, issue: &mut Issue) {
    if c.claim.is_some_and(Held::owns_work) {
        issue.work.record_confirmed(c.eid, c.place);
        return;
    }
    let provisional_ids: Vec<EventId> = issue
        .provisional_claims
        .iter()
        .filter(|claim| *claim.owner == *c.who)
        .map(|claim| claim.id)
        .collect();
    if !provisional_ids.is_empty() {
        for id in provisional_ids {
            issue.work.record_provisional(id, c.eid, c.place);
        }
        return;
    }
    if issue.claim.is_none() {
        issue
            .work
            .record_released_if_owner(c.eid, c.who, c.place, |event| c.k.saw_at(c.at, event));
    }
}

fn advance_holder_same_branch(c: &Ctx<'_>, issue: &mut Issue) {
    if c.claim.is_some_and(Held::owns_work) {
        issue.work.advance_confirmed_same_branch(c.place);
        return;
    }
    let provisional_ids: Vec<EventId> = issue
        .provisional_claims
        .iter()
        .filter(|claim| *claim.owner == *c.who)
        .map(|claim| claim.id)
        .collect();
    if !provisional_ids.is_empty() {
        for id in provisional_ids {
            issue.work.advance_provisional_same_branch(id, c.place);
        }
        return;
    }
    if issue.claim.is_none() {
        issue
            .work
            .advance_released_same_branch(c.who, c.place, |event| c.k.saw_at(c.at, event));
    }
}

fn set(c: &Ctx<'_>, issue: &mut Issue, fields: &[(Field, Value)]) -> bool {
    for (field, value) in fields {
        if *field == Field::Status {
            c.write_status(issue, value.as_str().unwrap_or_default(), None, &[]);
        } else if let Some(field) = ValueField::new(*field) {
            c.write(issue, field, value.clone(), &[]);
        }
    }
    advance_holder_same_branch(c, issue);
    true
}

fn comment(c: &Ctx<'_>, issue: &mut Issue, seq: u64, text: &str, author: Option<&str>) -> bool {
    let stated = author.filter(|a| !a.is_empty() && *a != c.who);
    issue.comments.push(Comment::Native {
        uid: c.eid,
        seq,
        author: c.name(stated.unwrap_or(c.who)),
        by: stated.map(|_| c.name(c.who)),
        text: text.to_owned(),
        where_: c.place.cloned(),
    });
    record_holder_comment_tip(c, issue);
    true
}

fn dep_add(c: &Ctx<'_>, issue: &mut Issue, to: &Target, kind: Option<&str>, meta: &Object) -> bool {
    let kind = kind.filter(|kind| !kind.is_empty()).unwrap_or(BLOCKS);
    let edge = Edge {
        to: to.clone(),
        kind: c.name(kind),
    };
    let mut stamp = Fields::new()
        .with("created_at", c.when)
        .with("created_by", c.who);
    for (name, value) in meta {
        stamp.set(name, value.clone());
    }
    issue
        .dep_tags
        .added(edge)
        .insert(c.eid, Meta::of(stamp.into_object()));
    advance_holder_same_branch(c, issue);
    true
}

struct DepRemoveContext<'a> {
    by_key: &'a IndexMap<String, EventId>,
    awaiting: &'a mut Awaiting,
    runs: &'a mut Runs,
}

fn dep_remove_key(
    c: &Ctx<'_>,
    issue: &mut Issue,
    ctx: &mut DepRemoveContext<'_>,
    key: &str,
    wanted: Option<&str>,
) -> bool {
    let matches = |kind: &str| wanted.is_none_or(|wanted| wanted == kind);
    ctx.awaiting.retract(issue, key, |dep| matches(dep.kind()));
    ctx.runs.forget(key);
    if let Some(bound) = ctx.by_key.get(key).filter(|_| c.k.saw_at(c.at, c.uid)) {
        issue
            .dep_tags
            .for_each_to(&Target::Id(*bound), |edge, tags| {
                if matches(&edge.kind) {
                    tags.remove(&c.uid);
                }
            });
    }
    advance_holder_same_branch(c, issue);
    true
}

fn dep_remove_local(c: &Ctx<'_>, issue: &mut Issue, to: &Target, wanted: Option<&str>) -> bool {
    let matches = |kind: &str| wanted.is_none_or(|wanted| wanted == kind);
    issue.dep_tags.for_each_to(to, |edge, tags| {
        if matches(&edge.kind) {
            tags.retain(|tag, _| !c.k.saw_at(c.at, *tag));
        }
    });
    let removed = (to.clone(), wanted.map(str::to_owned));
    issue.retracted.entry(removed).or_default().insert(c.eid);
    advance_holder_same_branch(c, issue);
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Labels {
    Add,
    Remove,
    Set,
}

fn label(c: &Ctx<'_>, issue: &mut Issue, labels: &[String], how: Labels) -> bool {
    let held = issue.labels.tags_mut();
    if how != Labels::Add {
        let every: Vec<String>;
        let targets: &[String] = if how == Labels::Set {
            every = held.keys().cloned().collect();
            &every
        } else {
            labels
        };
        for label in targets {
            if let Some(tags) = held.get_mut(label) {
                tags.retain(|tag| !c.k.saw_at(c.at, *tag));
            }
        }
    }
    if how != Labels::Remove {
        for label in labels {
            held.get_or_insert_with(label.clone(), IdSet::default)
                .insert(c.eid);
        }
    }
    advance_holder_same_branch(c, issue);
    true
}
