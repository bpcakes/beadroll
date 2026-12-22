use std::collections::BTreeMap;

use super::{Doing, Names};
use crate::event::{Field, status};
use crate::id::EventId;
use crate::json::{Fields, Int, Object, Value};
use crate::key::child_number;
use crate::op::Create;
use crate::state::{
    Comment, Dangling, DanglingList, DepTags, Edge, IdMap, IdSet, Issue, IssueWork, KeySpace,
    Knowledge, LabelTags, Meta, Origin, Registers, Rename, Stamps, State, StatusEntry, Target,
    ValueField, awaited,
};
use crate::time::event_time;

pub(super) fn create(
    st: &mut State,
    k: &Knowledge,
    event: &Doing<'_>,
    create: &Create,
    (who, when): (&str, &str),
    names: &Names,
) -> Result<(), KeySpace> {
    let eid = event.id;
    let follows = (create.parent)
        .filter(|parent| !create.imported && event.trace.deps().contains(parent))
        .and_then(|parent| followed(st, parent, &create.key));
    let key = reserve_with(st, eid, event.trace, create, follows)?;
    let mut issue = new_issue(event, create, key.clone(), who, when);
    for dep in issue.dangling.take_all() {
        let target = st
            .by_key
            .get(awaited(&dep))
            .filter(|target| **target != eid);
        match target {
            Some(target) => bind(k, names, &mut issue, dep, *target),
            None => issue.dangling.push(dep),
        }
    }
    for (uid, number) in st.awaiting.arrived(&key) {
        let Some(other) = st.issues.get_mut(&uid) else {
            continue;
        };
        if let Some(dep) = st.awaiting.take(other, number) {
            bind(k, names, other, dep, eid);
            other.texts_changed();
        }
    }
    st.awaiting.wait(&issue);
    st.issues.insert(eid, Box::new(issue));
    Ok(())
}

// The parallel scan reserves keys without building parent issues, so any child
// whose parent could trigger `followed` declines here instead of running it.
pub(in crate::replay) fn reserve_independent(
    st: &mut State,
    eid: EventId,
    trace: &crate::journal::Event,
    create: &Create,
) -> Option<Result<String, KeySpace>> {
    if let Some(parent) = create.parent
        && !create.imported
        && trace.deps().contains(&parent)
        && let Some((stem, _)) = child_number(&create.key)
        && st.by_key.get(stem) != Some(&parent)
    {
        return None;
    }
    Some(reserve_with(st, eid, trace, create, None))
}

fn reserve_with(
    st: &mut State,
    eid: EventId,
    trace: &crate::journal::Event,
    create: &Create,
    follows: Option<String>,
) -> Result<String, KeySpace> {
    let taken = match &follows {
        Some(key) => st.claims_key(key),
        None => st.by_key.contains_key(&create.key),
    };
    let mut key = follows.unwrap_or_else(|| create.key.clone());
    if taken {
        key = st.free_key(&key, eid)?;
    }
    if key != create.key {
        st.renames.push(Rename {
            from: create.key.clone(),
            to: key.clone(),
            replica: trace.replica().to_owned(),
            uid: eid,
        });
    }
    st.by_key.insert(key.clone(), eid);
    Ok(key)
}

const LEVEL_GROWTH: usize = 64;

fn followed(st: &State, parent: EventId, minted: &str) -> Option<String> {
    let (under, number) = child_number(minted)?;
    let now = st.issues.get(&parent)?.key();
    let levels = under.bytes().filter(|b| *b == b'.').count() + 1;
    let bounded = now.len()
        <= under
            .len()
            .saturating_add(levels.saturating_mul(LEVEL_GROWTH));
    (now != under && bounded).then(|| format!("{now}.{number}"))
}

pub(in crate::replay) fn new_issue(
    event: &Doing<'_>,
    create: &Create,
    key: String,
    who: &str,
    when: &str,
) -> Issue {
    let eid = event.id;
    let place = (event.what.place.as_ref())
        .filter(|place| place.truthy())
        .cloned();
    let origin = Origin {
        machine: std::sync::Arc::clone(event.trace.shared_replica()),
        actor: event.trace.shared_actor().cloned(),
        place: place.clone(),
    };
    let given = |field: Field| {
        create
            .fields
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, value)| value.clone())
    };
    let stamps = Stamps {
        created_at: given(Field::CreatedAt).unwrap_or_else(|| Value::from(when)),
        created_by: given(Field::CreatedBy).unwrap_or_else(|| {
            if create.imported {
                Value::Null
            } else {
                Value::from(who)
            }
        }),
        updated_at: given(Field::UpdatedAt).unwrap_or_else(|| Value::from(when)),
        own_closed_at: false,
        own_close_reason: false,
    };
    let mut reg = Registers::default();
    for field in ValueField::REGISTERS {
        if let Some(value) = given(field.field()) {
            reg.insert_value(field, IdMap::of(eid, value));
        }
    }
    let status = StatusEntry {
        status: given(Field::Status).unwrap_or_else(|| Value::from(status::OPEN)),
        closed_at: given(Field::ClosedAt),
        close_reason: given(Field::CloseReason),
    };
    reg.insert_status(IdMap::of(eid, status));
    Issue {
        uid: eid,
        key,
        stamps,
        reg,
        labels: LabelTags::new(
            create
                .labels
                .iter()
                .map(|label| (label.clone(), IdSet::of(eid)))
                .collect(),
        ),
        dep_tags: DepTags::default(),
        comments: create.comments.iter().map(imported_comment).collect(),
        extra: (!create.extra.is_empty()).then(|| Box::new(create.extra.clone())),
        dangling: DanglingList::from(create.dangling.clone()),
        retracted: BTreeMap::new(),
        claim: None,
        claim_generation: Int::from(0),
        claim_history: Vec::new(),
        reopen_notes: BTreeMap::new(),
        provisional_claims: Vec::new(),
        released_offline: Vec::new(),
        lost_claims: Vec::new(),
        stale: Vec::new(),
        unconfirmed: Vec::new(),
        origin,
        where_: place,
        closed_on: None,
        work: IssueWork::default(),
        texts: crate::state::Texts::Here,
    }
}

fn imported_comment(comment: &Object) -> Comment {
    let mut members = Fields::new().with("uid", Value::Null);
    for (name, value) in comment {
        members.set(name, value.clone());
    }
    Comment::Imported(members.into_object())
}

fn bind(k: &Knowledge, names: &Names, issue: &mut Issue, dep: Dangling, target: EventId) {
    let uid = issue.uid;
    let kind_name = dep.kind();
    if !issue.retracted.is_empty() {
        let to = Target::Id(target);
        let removals = [(to.clone(), Some(kind_name.to_owned())), (to, None)];
        let taken_back = removals
            .iter()
            .filter_map(|removed| issue.retracted.get(removed))
            .flatten()
            .any(|removal| k.saw(*removal, uid));
        if taken_back {
            return;
        }
    }
    let kind = names.of(kind_name);
    let creator = k.who(uid).unwrap_or_default();
    let mut meta = Fields::new()
        .with("created_at", event_time(uid.millis()))
        .with("created_by", creator);
    meta.set_some("created_at", dep.created_at)
        .set_some("created_by", dep.created_by)
        .set_some("metadata", dep.metadata)
        .set_some("thread_id", dep.thread_id);
    let meta = meta.into_object();
    let edge = Edge {
        to: Target::Id(target),
        kind,
    };
    issue
        .dep_tags
        .added(edge)
        .insert_if_absent(uid, Meta::of(meta));
}
