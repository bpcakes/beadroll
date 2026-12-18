mod claims;
pub(super) mod create;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;

use crate::event::{BLOCKS, DONE, Field};
use crate::id::EventId;
use crate::journal::{Event, Rest};
use crate::json::{Fields, Object, Value};
use crate::op::{DepRemoval, Op, OpName};
use crate::replay::apply::claims::EndingKind;
use crate::state::{
    Awaiting, Comment, Edge, IdMap, IdSet, Integrity, Issue, KeySpace, Knowledge, Meta, Runs,
    Stale, State, StatusEntry, Target, ValueField,
};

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

pub(super) fn apply_event(
    st: &mut State,
    k: &Knowledge,
    event: &Doing<'_>,
    names: &Names,
    who: &str,
    when: String,
    superseded: &HashSet<EventId>,
) -> Result<bool, KeySpace> {
    let op = match &event.what.op {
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
        other => other,
    };
    let Some((uid, issue)) = (event.what.issue.as_ref())
        .and_then(Target::id)
        .and_then(|uid| st.issues.get_mut(&uid).map(|issue| (uid, issue)))
    else {
        st.orphans += 1;
        return Ok(false);
    };
    let c = Ctx {
        k,
        names,
        event,
        at: event.at,
        eid: event.id,
        uid,
        who,
        when: &when,
        place: event.what.place.as_ref().filter(|place| place.truthy()),
        claim: issue.claim.as_ref().map(|held| Held {
            id: held.id,
            mine: *held.owner == *who,
            reclaimed_from: event.reclaimed(held.id),
        }),
        superseded,
    };
    let applied = match op {
        Op::Set(fields) => set(&c, issue, fields),
        Op::Claim(claiming) => match claims::claim(&c, issue, claiming) {
            Ok(applied) => applied,
            Err(problem) => {
                st.integrity.push(Integrity {
                    event: Some(event.id),
                    issue: Some(issue.key().to_owned()),
                    problem: problem.to_owned(),
                    origin: None,
                });
                false
            }
        },
        Op::Release(ending) => claims::release(&c, issue, ending),
        Op::Close(ending) => claims::close(&c, issue, ending, EndingKind::Close),
        Op::Delete(ending) => claims::close(&c, issue, ending, EndingKind::Delete),
        Op::Reopen { reason } => claims::reopen(&c, issue, reason.as_deref()),
        Op::Comment { text, author } => {
            st.comment_count += 1;
            comment(&c, issue, st.comment_count, text, author.as_deref())
        }
        Op::DepAdd { to, kind, meta } => dep_add(&c, issue, to, kind.as_deref(), meta),
        Op::DepRemove { target, kind } => dep_remove(
            &c,
            issue,
            &mut DepRemoveContext {
                by_key: &st.by_key,
                awaiting: &mut st.awaiting,
                runs: &mut st.runs,
            },
            target,
            kind.as_deref(),
        ),
        Op::LabelAdd(labels) => label(&c, issue, labels, Labels::Add),
        Op::LabelRemove(labels) => label(&c, issue, labels, Labels::Remove),
        Op::LabelSet(labels) => label(&c, issue, labels, Labels::Set),
        Op::Init { .. } | Op::Create(_) | Op::Quarantined | Op::Invalid | Op::Unknown(_) => true,
    };
    if applied {
        if let Some(place) = c.place {
            issue.where_ = Some(Arc::clone(place));
        }
        if !event.what.imported {
            issue.stamps.updated_at = Value::from(when);
        }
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

impl Ctx<'_> {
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

fn dep_remove(
    c: &Ctx<'_>,
    issue: &mut Issue,
    ctx: &mut DepRemoveContext<'_>,
    target: &DepRemoval,
    wanted: Option<&str>,
) -> bool {
    let matches = |kind: &str| wanted.is_none_or(|wanted| wanted == kind);
    match target {
        DepRemoval::Key(key) => {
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
        }
        DepRemoval::To(to) => {
            issue.dep_tags.for_each_to(to, |edge, tags| {
                if matches(&edge.kind) {
                    tags.retain(|tag, _| !c.k.saw_at(c.at, *tag));
                }
            });
            let removed = (to.clone(), wanted.map(str::to_owned));
            issue.retracted.entry(removed).or_default().insert(c.eid);
        }
        DepRemoval::MissingTarget => return false,
    }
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

fn write_entry<V>(
    k: &Knowledge,
    tags: &mut IdMap<V>,
    (at, eid): (usize, EventId),
    value: V,
    supersede: &[EventId],
) {
    tags.retain(|old, _| !(supersede.contains(old) || k.saw_at(at, *old)));
    tags.insert(eid, value);
}

fn write_register(
    k: &Knowledge,
    issue: &mut Issue,
    field: ValueField,
    stamp: (usize, EventId),
    value: Value,
    supersede: &[EventId],
) {
    issue
        .reg
        .with_value_mut(field, |tags| write_entry(k, tags, stamp, value, supersede));
    let raw = field.field();
    if matches!(raw, Field::ClosedAt | Field::CloseReason) {
        issue.stamps.wrote(raw, raw);
    }
}

fn write_status(
    k: &Knowledge,
    issue: &mut Issue,
    stamp: (usize, EventId),
    status: &str,
    when: &str,
    reason: Option<&str>,
    supersede: &[EventId],
) {
    let (closed_at, close_reason) = if DONE.contains(&status) {
        (
            Some(Value::from(when)),
            Some(Value::from(reason.unwrap_or_default())),
        )
    } else {
        (None, None)
    };
    let entry = StatusEntry {
        status: Value::from(status),
        closed_at,
        close_reason,
    };
    issue
        .reg
        .with_status_mut(|tags| write_entry(k, tags, stamp, entry, supersede));
    let notes_before = issue.reopen_notes.len();
    issue.reopen_notes.retain(|event, _| {
        issue
            .reg
            .status()
            .is_some_and(|tags| tags.contains_key(event))
    });
    if issue.reopen_notes.len() != notes_before {
        issue.texts_changed();
    }
    issue.stamps.wrote(Field::ClosedAt, Field::Status);
    issue.stamps.wrote(Field::CloseReason, Field::Status);
}
