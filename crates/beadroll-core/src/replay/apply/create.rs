use std::collections::{BTreeMap, BTreeSet};

use super::{Doing, Names, dangling_type};
use crate::event::{Field, REGISTERS};
use crate::id::EventId;
use crate::json::{Int, Object, Value};
use crate::key::child_number;
use crate::op::Create;
use crate::state::{
    Comment, DepTags, Edge, IdMap, IdSet, Issue, KeySpace, Knowledge, Meta, Origin, Rename, Stamps,
    State, Target, VecMap, awaited,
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
            replica: event.trace.replica().to_owned(),
            uid: eid,
        });
    }
    let mut issue = new_issue(event, create, key.clone(), who, when);
    st.by_key.insert(key.clone(), eid);
    for dep in std::mem::take(&mut issue.dangling) {
        let target = (awaited(&dep))
            .and_then(|named| st.by_key.get(named))
            .filter(|target| **target != eid);
        match target {
            Some(target) => bind(k, names, &mut issue, &dep, *target),
            None => issue.dangling.push(dep),
        }
    }
    for (uid, number) in st.awaiting.arrived(&key) {
        let Some(other) = st.issues.get_mut(&uid) else {
            continue;
        };
        if let Some(dep) = st.awaiting.take(other, number) {
            bind(k, names, other, &dep, eid);
            other.texts_changed();
        }
    }
    st.awaiting.wait(&issue);
    st.issues.insert(eid, Box::new(issue));
    Ok(())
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

fn new_issue(event: &Doing<'_>, create: &Create, key: String, who: &str, when: &str) -> Issue {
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
    let mut reg = VecMap::default();
    for field in REGISTERS {
        if let Some(value) = given(field) {
            reg.insert(field, IdMap::of(eid, value));
        }
    }
    let mut status = Object::new();
    let open = Value::from("open");
    status.insert("status".into(), given(Field::Status).unwrap_or(open));
    for field in [Field::ClosedAt, Field::CloseReason] {
        if let Some(value) = given(field) {
            status.insert(field.name().into(), value);
        }
    }
    reg.insert(Field::Status, IdMap::of(eid, Value::from(status)));
    Issue {
        uid: eid,
        key,
        stamps,
        reg,
        label_tags: create
            .labels
            .iter()
            .map(|label| (label.clone(), IdSet::of(eid)))
            .collect(),
        dep_tags: DepTags::default(),
        labels: BTreeSet::new(),
        comments: create.comments.iter().map(imported_comment).collect(),
        extra: (!create.extra.is_empty()).then(|| Box::new(create.extra.clone())),
        dangling: create.dangling.clone(),
        retracted: BTreeMap::new(),
        claim: None,
        claim_generation: Int::from(0),
        claim_history: Vec::new(),
        provisional_claims: Vec::new(),
        released_offline: Vec::new(),
        lost_claims: Vec::new(),
        stale: Vec::new(),
        unconfirmed: Vec::new(),
        origin,
        where_: place,
        closed_on: None,
        texts: crate::state::Texts::Here,
    }
}

fn imported_comment(comment: &Object) -> Comment {
    let mut members = Object::new();
    members.insert("uid".into(), Value::Null);
    members.extend(
        comment
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    Comment::Imported(members)
}

fn bind(k: &Knowledge, names: &Names, issue: &mut Issue, dep: &Value, target: EventId) {
    let uid = issue.uid;
    let kind = dangling_type(dep);
    let text = target.to_string();
    let removals = [(text.clone(), Some(kind.clone())), (text, None)];
    let taken_back = removals
        .iter()
        .filter_map(|removed| issue.retracted.get(removed))
        .flatten()
        .any(|removal| k.saw(*removal, uid));
    if taken_back {
        return;
    }
    let mut meta = Object::new();
    meta.insert("created_at".into(), Value::from(event_time(uid.millis())));
    let creator = k.who(uid).unwrap_or_default();
    meta.insert("created_by".into(), Value::from(creator));
    for name in ["created_at", "created_by", "metadata", "thread_id"] {
        if let Some(value) = dep.get(name) {
            meta.insert(name.into(), value.clone());
        }
    }
    let edge = Edge {
        to: Target::Id(target),
        kind: names.of(&kind),
    };
    issue
        .dep_tags
        .added(edge)
        .insert_if_absent(uid, Meta::of(meta));
}
