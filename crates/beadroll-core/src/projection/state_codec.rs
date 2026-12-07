use std::collections::{BTreeMap, HashMap};

use super::codec::{Reader, Unreadable, Writer};
use super::text_codec::{read_offline, summary, write_offline};
use crate::event::Field;
use crate::id::EventId;
use crate::json::{Int, Value};
use crate::replay::Batch;
use crate::state::{
    Awaiting, Claim, DepTags, Edge, Ended, IdMap, IdSet, Integrity, Issue, Knowledge, Meta, Origin,
    Provisional, Rename, Stamps, State, Stored, Target, TextPlace, Texts, ThreadKey, Unconfirmed,
    VecMap, is_text,
};

const NOWHERE: TextPlace = TextPlace {
    at: 0,
    len: 0,
    sum: [0; 16],
};

const ENDINGS: [&str; 5] = ["takeover", "release", "close", "reopen", "delete"];

#[derive(Clone, Copy)]
pub(crate) struct Records<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) starts: &'a [u32],
    pub(crate) keys: (&'a [u8], usize),
}

impl<'a> Records<'a> {
    fn of(self, at: usize) -> Option<&'a [u8]> {
        let (start, end) = (*self.starts.get(at)?, *self.starts.get(at + 1)?);
        self.bytes.get(start as usize..end as usize)
    }
}

pub(crate) fn write_state(
    w: &mut Writer,
    st: &State,
    given: &HashMap<EventId, TextPlace>,
    stored: Option<Records<'_>>,
) {
    w.optional_value(st.prefix.as_ref());
    w.optional_value(st.name.as_ref());
    w.count(st.issues.len());
    for (at, issue) in st.issues.values().enumerate() {
        let copied = stored
            .filter(|_| !st.issues.changed(at))
            .and_then(|stored| stored.of(at));
        match copied {
            Some(record) => w.copy(record),
            None => {
                let place = given.get(&issue.uid).copied().unwrap_or(NOWHERE);
                write_issue(w, issue, place, &st.knowledge);
            }
        }
    }
    w.count(st.by_key.len());
    let keys = stored.map_or((&[][..], 0), |stored| stored.keys);
    let copied = keys.1.min(st.by_key.len());
    if copied > 0 {
        w.copy(keys.0);
    }
    for (key, uid) in st.by_key.iter().skip(copied) {
        w.text(key);
        w.id(*uid);
    }
    w.count(st.renames.len());
    for rename in &st.renames {
        w.text(&rename.from);
        w.text(&rename.to);
        w.text(&rename.replica);
        w.id(rename.uid);
    }
    w.count(st.integrity.len());
    for entry in &st.integrity {
        w.optional_text(entry.event.as_deref());
        w.optional_text(entry.issue.as_deref());
        w.text(&entry.problem);
        w.optional_text(entry.origin.as_deref());
    }
    w.ids(st.pending.iter());
    w.number(st.orphans);
    w.number(st.comment_count);
    w.count(st.last_by_thread.len());
    for (thread, id) in &st.last_by_thread {
        w.text(&thread.machine);
        w.optional_text(thread.agent.as_deref());
        w.optional_text(thread.thread.as_deref());
        w.id(*id);
    }
    w.count(st.last_by_owner.len());
    for (owner, id) in &st.last_by_owner {
        w.text(owner);
        w.id(*id);
    }
    let breaks = &st.knowledge.chain_breaks;
    w.count(breaks.len());
    for (replica, positions) in breaks {
        w.text(replica);
        w.count(positions.len());
        for position in positions {
            w.count(*position);
        }
    }
}

pub(crate) fn read_state(
    r: &mut Reader<'_>,
    mut starts: Option<&mut Vec<u32>>,
) -> Result<(State, std::ops::Range<usize>), Unreadable> {
    let mut st = State::new(Knowledge::default());
    st.prefix = r.optional_value()?;
    st.name = r.optional_value()?;
    let n = r.count()?;
    st.issues.reserve(n);
    if let Some(starts) = starts.as_deref_mut() {
        starts.reserve_exact(n + 1);
    }
    for _ in 0..n {
        if let Some(starts) = starts.as_deref_mut() {
            starts.push(u32::try_from(r.at()).map_err(|_| Unreadable("an issue"))?);
        }
        let issue = read_issue(r, &mut st.knowledge)?;
        st.issues.insert(issue.uid, Box::new(issue));
    }
    if st.issues.len() != n {
        return Err(Unreadable("an issue twice"));
    }
    if let Some(starts) = starts {
        starts.push(u32::try_from(r.at()).map_err(|_| Unreadable("an issue"))?);
    }
    let n = r.count()?;
    st.by_key.reserve_exact(n);
    let from = r.at();
    for _ in 0..n {
        let key = r.text()?;
        st.by_key.insert(key, r.id()?);
    }
    if st.by_key.len() != n {
        return Err(Unreadable("a key twice"));
    }
    let keys = from..r.at();
    for _ in 0..r.count()? {
        st.renames.push(Rename {
            from: r.text()?,
            to: r.text()?,
            replica: r.text()?,
            uid: r.id()?,
        });
    }
    for _ in 0..r.count()? {
        st.integrity.push(Integrity {
            event: r.optional_text()?,
            issue: r.optional_text()?,
            problem: r.text()?,
            origin: r.optional_text()?,
        });
    }
    st.pending = r.ids()?;
    st.orphans = r.number()?;
    st.comment_count = r.number()?;
    for _ in 0..r.count()? {
        let thread = ThreadKey {
            machine: r.text()?,
            agent: r.optional_text()?,
            thread: r.optional_text()?,
        };
        st.last_by_thread.insert(thread, r.id()?);
    }
    for _ in 0..r.count()? {
        let owner = r.text()?;
        st.last_by_owner.insert(owner, r.id()?);
    }
    for _ in 0..r.count()? {
        let replica = r.text()?;
        let positions = (0..r.count()?)
            .map(|_| r.index())
            .collect::<Result<_, _>>()?;
        st.knowledge.chain_breaks.insert(replica, positions);
    }
    st.awaiting = Awaiting::of(st.issues.values().map(|issue| &**issue));
    let knowledge = std::mem::take(&mut st.knowledge);
    let mut st = Batch::new(st).finish(knowledge);
    st.issues.hold_as_read();
    Ok((st, keys))
}

pub(super) fn asked(issue: &Issue) -> Vec<EventId> {
    let mut out = Vec::new();
    for tags in issue.reg.values().filter(|tags| tags.len() > 1) {
        out.extend(tags.iter().map(|(id, _)| *id));
    }
    if let Texts::There(stored) = &issue.texts {
        for (_, ids) in stored.tags.iter().filter(|(_, ids)| ids.len() > 1) {
            out.extend(ids.iter().copied());
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub(super) fn write_issue(w: &mut Writer, issue: &Issue, place: TextPlace, knowledge: &Knowledge) {
    w.id(issue.uid);
    w.text(&issue.key);
    let stamps = &issue.stamps;
    w.value(&stamps.created_at);
    w.value(&stamps.created_by);
    w.value(&stamps.updated_at);
    w.byte(u8::from(stamps.own_closed_at));
    w.byte(u8::from(stamps.own_close_reason));
    let registers: Vec<_> = (issue.reg.iter())
        .filter(|(field, _)| !is_text(**field))
        .collect();
    w.count(registers.len());
    for (field, tags) in registers {
        w.count(field.index());
        write_tags(w, tags);
    }
    w.count(issue.label_tags.len());
    for (label, tags) in &issue.label_tags {
        w.text(label);
        w.ids(tags.iter());
    }
    write_edges(w, &issue.dep_tags);
    write_values(w, &issue.dangling);
    w.count(issue.retracted.len());
    for ((to, kind), removals) in &issue.retracted {
        w.text(to);
        w.optional_text(kind.as_deref());
        w.ids(removals.iter());
    }
    write_ownership(w, issue);
    write_unconfirmed(w, &issue.unconfirmed);
    w.name(&issue.origin.machine);
    w.optional_shared(issue.origin.actor.as_ref());
    w.optional_shared(issue.origin.place.as_ref());
    w.optional_shared(issue.where_.as_ref());
    w.optional_shared(issue.closed_on.as_ref());
    let stored = match &issue.texts {
        Texts::There(stored) => (**stored).clone(),
        Texts::Read(place) => summary(issue, *place),
        Texts::Here => summary(issue, place),
    };
    w.number(stored.place.at);
    w.number(u64::from(stored.place.len));
    w.sixteen(&stored.place.sum);
    w.count(stored.tags.len());
    for (field, ids) in &stored.tags {
        w.count(field.index());
        w.ids(ids.iter());
    }
    w.count(stored.disputed.len());
    for field in &stored.disputed {
        w.count(field.index());
    }
    w.byte(u8::from(stored.ended.is_some()));
    if let Some(ended) = &stored.ended {
        w.name(&ended.by);
        write_how(w, ended.how);
    }
    let writers: Vec<(EventId, &crate::journal::Event)> = (asked(issue).into_iter())
        .filter_map(|id| Some((id, knowledge.events.get(&id)?)))
        .collect();
    w.count(writers.len());
    for (id, event) in writers {
        w.id(id);
        w.name(event.shared_replica());
        w.optional_shared(event.shared_actor());
    }
}

fn read_issue(r: &mut Reader<'_>, knowledge: &mut Knowledge) -> Result<Issue, Unreadable> {
    let uid = r.id()?;
    let key = r.text()?;
    let stamps = Stamps {
        created_at: r.value()?,
        created_by: r.value()?,
        updated_at: r.value()?,
        own_closed_at: r.flag()?,
        own_close_reason: r.flag()?,
    };
    let mut reg = Vec::new();
    for _ in 0..r.count()? {
        let field = Field::ALL.get(r.index()?).copied();
        reg.push((field.ok_or(Unreadable("a field"))?, read_tags(r)?));
    }
    let mut label_tags = Vec::new();
    for _ in 0..r.count()? {
        label_tags.push((r.text()?, read_ids(r)?));
    }
    let dep_tags = read_edges(r)?;
    let dangling = read_values(r)?;
    let mut retracted = std::collections::BTreeMap::new();
    for _ in 0..r.count()? {
        let removed = (r.text()?, r.optional_text()?);
        retracted.insert(removed, read_ids(r)?);
    }
    let held = read_ownership(r)?;
    let unconfirmed = read_unconfirmed(r)?;
    let origin = Origin {
        machine: r.name()?,
        actor: r.optional_shared()?,
        place: r.optional_shared()?,
    };
    let where_ = r.optional_shared()?;
    let closed_on = r.optional_shared()?;
    let place = TextPlace {
        at: r.number()?,
        len: r.small()?,
        sum: r.sixteen()?,
    };
    let mut tags = Vec::new();
    for _ in 0..r.count()? {
        let field = Field::ALL.get(r.index()?).copied();
        tags.push((field.ok_or(Unreadable("a long field"))?, r.ids()?));
    }
    let mut disputed = Vec::new();
    for _ in 0..r.count()? {
        let field = Field::ALL.get(r.index()?).copied();
        disputed.push(field.ok_or(Unreadable("a long field"))?);
    }
    let ended = r.flag()?.then(|| read_ended(r)).transpose()?;
    for _ in 0..r.count()? {
        let id = r.id()?;
        let event =
            crate::journal::Event::applied(id, Box::default(), r.name()?, r.optional_shared()?);
        knowledge.events.insert(id, event);
    }
    Ok(Issue {
        uid,
        key,
        stamps,
        reg: VecMap::from_distinct(reg),
        label_tags: VecMap::from_distinct(label_tags),
        dep_tags,
        labels: std::collections::BTreeSet::new(),
        comments: Vec::new(),
        extra: None,
        dangling,
        retracted,
        claim: held.claim,
        claim_generation: held.claim_generation,
        claim_history: Vec::new(),
        reopen_notes: BTreeMap::new(),
        provisional_claims: held.provisional_claims,
        released_offline: Vec::new(),
        lost_claims: Vec::new(),
        stale: Vec::new(),
        unconfirmed,
        origin,
        where_,
        closed_on,
        texts: Texts::There(Box::new(Stored {
            place,
            tags,
            disputed,
            ended,
        })),
    })
}

fn write_edges(w: &mut Writer, edges: &DepTags) {
    w.count(edges.len());
    for (edge, tags) in edges {
        match &edge.to {
            Target::Id(id) => {
                w.byte(0);
                w.id(*id);
            }
            Target::Text(text) => {
                w.byte(1);
                w.text(text);
            }
        }
        w.name(&edge.kind);
        w.ids(tags.into_iter().map(|(id, _)| id));
    }
}

#[inline]
fn read_edges(r: &mut Reader<'_>) -> Result<DepTags, Unreadable> {
    let n = r.count()?;
    let mut edges = Vec::with_capacity(n);
    for _ in 0..n {
        let to = match r.byte()? {
            0 => Target::Id(r.id()?),
            1 => Target::text(r.text()?).ok_or(Unreadable("a target"))?,
            _ => return Err(Unreadable("a target")),
        };
        let edge = Edge {
            to,
            kind: r.name()?,
        };
        let tags = r.ids()?.into_iter().map(|id| (id, Meta::default()));
        let tags = IdMap::from_ascending(tags.collect()).ok_or(Unreadable("an edge's tags"))?;
        edges.push((edge, tags));
    }
    Ok(DepTags::from_entries(edges))
}

struct Ownership {
    claim: Option<Box<Claim>>,
    claim_generation: Int,
    provisional_claims: Vec<Provisional>,
}

fn write_ownership(w: &mut Writer, issue: &Issue) {
    w.byte(u8::from(issue.claim.is_some()));
    if let Some(claim) = &issue.claim {
        write_claim(w, claim);
    }
    w.value(&Value::Int(issue.claim_generation.clone()));
    w.count(issue.provisional_claims.len());
    for offline in &issue.provisional_claims {
        write_offline(w, offline);
    }
}

fn read_ownership(r: &mut Reader<'_>) -> Result<Ownership, Unreadable> {
    let claim = r.flag()?.then(|| read_claim(r)).transpose()?.map(Box::new);
    let claim_generation = read_int(r)?;
    let mut provisional_claims = Vec::new();
    for _ in 0..r.count()? {
        provisional_claims.push(read_offline(r)?);
    }
    Ok(Ownership {
        claim,
        claim_generation,
        provisional_claims,
    })
}

fn write_unconfirmed(w: &mut Writer, entries: &[Unconfirmed]) {
    w.count(entries.len());
    for entry in entries {
        w.text(&entry.event);
        w.value(&entry.op);
        w.text(&entry.by);
        w.text(&entry.at);
        w.optional_value(entry.where_.as_ref());
    }
}

fn read_unconfirmed(r: &mut Reader<'_>) -> Result<Vec<Unconfirmed>, Unreadable> {
    let mut entries = Vec::new();
    for _ in 0..r.count()? {
        entries.push(Unconfirmed {
            event: r.text()?,
            op: r.value()?,
            by: r.text()?,
            at: r.text()?,
            where_: r.optional_value()?,
        });
    }
    Ok(entries)
}

pub(super) fn write_how(w: &mut Writer, how: &str) {
    let at = ENDINGS.iter().position(|known| *known == how);
    w.count(at.unwrap_or(ENDINGS.len()));
}

pub(super) fn read_how(r: &mut Reader<'_>) -> Result<&'static str, Unreadable> {
    (ENDINGS.get(r.index()?).copied()).ok_or(Unreadable("an ending"))
}

fn read_ended(r: &mut Reader<'_>) -> Result<Ended, Unreadable> {
    Ok(Ended {
        by: r.name()?,
        how: read_how(r)?,
    })
}

pub(super) fn write_claim(w: &mut Writer, claim: &Claim) {
    w.id(claim.id);
    w.name(&claim.owner);
    w.name(&claim.machine);
    w.optional_name(claim.agent.as_ref());
    w.optional_name(claim.thread.as_ref());
    w.value(&Value::Int(claim.generation.clone()));
    w.name(&claim.mode);
    w.optional_shared(claim.where_.as_ref());
    w.value(&claim.assignee_before);
}

pub(super) fn read_claim(r: &mut Reader<'_>) -> Result<Claim, Unreadable> {
    Ok(Claim {
        id: r.id()?,
        owner: r.name()?,
        machine: r.name()?,
        agent: r.optional_name()?,
        thread: r.optional_name()?,
        generation: read_int(r)?,
        mode: r.name()?,
        where_: r.optional_shared()?,
        assignee_before: r.value()?,
    })
}

fn read_int(r: &mut Reader<'_>) -> Result<Int, Unreadable> {
    match r.value()? {
        Value::Int(n) => Ok(n),
        _ => Err(Unreadable("an integer")),
    }
}

pub(super) fn write_tags(w: &mut Writer, tags: &IdMap<Value>) {
    w.count(tags.len());
    for (id, value) in tags {
        w.id(*id);
        w.value(value);
    }
}

pub(super) fn read_tags(r: &mut Reader<'_>) -> Result<IdMap<Value>, Unreadable> {
    let n = r.count()?;
    let mut tags = Vec::with_capacity(n);
    for _ in 0..n {
        tags.push((r.id()?, r.value()?));
    }
    IdMap::from_ascending(tags).ok_or(Unreadable("tags"))
}

fn read_ids(r: &mut Reader<'_>) -> Result<IdSet, Unreadable> {
    IdSet::from_ascending(r.ids()?).ok_or(Unreadable("ids"))
}

fn write_values(w: &mut Writer, values: &[Value]) {
    w.count(values.len());
    for value in values {
        w.value(value);
    }
}

fn read_values(r: &mut Reader<'_>) -> Result<Vec<Value>, Unreadable> {
    let n = r.count()?;
    (0..n).map(|_| r.value()).collect()
}
