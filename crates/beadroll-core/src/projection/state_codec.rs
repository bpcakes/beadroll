mod dangling;
mod groups;
pub use groups::{IssueGroup, IssueKeys};
mod ownership;

use std::collections::{BTreeMap, HashMap};

use super::codec::{Reader, Unreadable, Writer};
use super::text_codec::summary;
use crate::event::Field;
use crate::id::EventId;
use crate::json::Value;
use crate::replay::Batch;
use crate::state::{
    Awaiting, ContentSum, DepTags, Edge, IdMap, IdSet, Integrity, Issue, Knowledge, LabelTags,
    Meta, Origin, Register, Registers, Rename, Stamps, State, StatusEntry, Stored, TextPlace,
    Texts, ThreadKey, ValueField, VecMap, is_text,
};

use dangling::{read_dangling, write_dangling};
pub(super) use ownership::{read_claim, read_how, write_claim, write_how};
use ownership::{
    read_ended, read_ownership, read_unconfirmed, read_work, write_ownership, write_unconfirmed,
    write_work,
};

const NOWHERE: TextPlace = TextPlace {
    at: 0,
    len: 0,
    sum: ContentSum::ZERO,
};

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
    let mut issues = st.issues.values();
    groups::write(w, st.issues.len(), |w, range| {
        for (at, issue) in range.zip(&mut issues) {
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
    });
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
        w.optional_id(entry.event);
        w.optional_text(entry.issue.as_deref());
        w.text(&entry.problem);
        w.optional_text(entry.origin.as_deref());
    }
    w.ids(st.pending.iter());
    w.ids(st.placed_heads.iter());
    w.ids(st.orphans.iter());
    w.ids(st.unapplied.iter());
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

fn read_header(
    r: &mut Reader<'_>,
    starts: Option<&mut Vec<u32>>,
) -> Result<(State, usize), Unreadable> {
    let mut st = State::new(Knowledge::default());
    st.prefix = r.optional_value()?;
    st.name = r.optional_value()?;
    let n = r.count()?;
    st.issues.reserve(n);
    if let Some(starts) = starts {
        starts.reserve_exact(n + 1);
    }
    Ok((st, n))
}

fn restore(
    r: &mut Reader<'_>,
    st: &mut State,
    starts: &mut Option<&mut Vec<u32>>,
    n: usize,
    mut read_issue: impl FnMut(&mut Reader<'_>, &mut Knowledge) -> Result<Box<Issue>, Unreadable>,
) -> Result<(), Unreadable> {
    for _ in 0..n {
        if let Some(starts) = starts.as_deref_mut() {
            starts.push(u32::try_from(r.at()).map_err(|_| Unreadable("an issue"))?);
        }
        let issue = read_issue(r, &mut st.knowledge)?;
        if !issue.unconfirmed.is_empty() {
            st.unconfirmed_issues.insert(issue.uid);
        }
        st.issues.insert(issue.uid, issue);
    }
    Ok(())
}

pub(crate) fn read_state(
    r: &mut Reader<'_>,
    mut starts: Option<&mut Vec<u32>>,
    spare: usize,
    prepare: impl FnOnce(std::slice::Chunks<'_, IssueGroup<'_>>, Option<&IssueKeys<'_>>),
) -> Result<(State, std::ops::Range<usize>), Unreadable> {
    let (mut st, n) = read_header(r, starts.as_deref_mut())?;
    let prepared = groups::read(r, &mut st, &mut starts, n, spare, prepare)?;
    if st.issues.len() != n {
        return Err(Unreadable("an issue twice"));
    }
    if let Some(starts) = starts {
        starts.push(u32::try_from(r.at()).map_err(|_| Unreadable("an issue"))?);
    }
    let n = r.count()?;
    let from = r.at();
    let keys = if let Some(done) = prepared {
        r.take(done.bytes)?;
        done
    } else {
        groups::Keys::read(r, n)?
    };
    st.by_key = keys.entries;
    if st.by_key.len() != n {
        return Err(Unreadable("a key twice"));
    }
    let keys = from..r.at();
    st.renames = r.list(|r| {
        Ok(Rename {
            from: r.text()?,
            to: r.text()?,
            replica: r.text()?,
            uid: r.id()?,
        })
    })?;
    st.integrity = r.list(|r| {
        Ok(Integrity {
            event: r.optional_id()?,
            issue: r.optional_text()?,
            problem: r.text()?,
            origin: r.optional_text()?,
        })
    })?;
    st.pending = r.ids()?;
    st.placed_heads = r.ids()?;
    st.orphans = r.ids()?;
    st.unapplied = r.ids()?.into_iter().collect();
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
    for register in issue.reg.iter().filter(|register| register.len() > 1) {
        out.extend(register.ids());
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
        .filter(|register| !is_text(register.field()))
        .collect();
    w.count(registers.len());
    for register in registers {
        w.count(register.field().index());
        write_register(w, register);
    }
    let labels = issue.labels.tags();
    w.count(labels.len());
    for (label, tags) in labels {
        w.text(label);
        w.ids(tags.iter());
    }
    write_edges(w, &issue.dep_tags);
    write_dangling(w, &issue.dangling);
    w.count(issue.retracted.len());
    for ((to, kind), removals) in &issue.retracted {
        w.target(to);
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
    write_work(w, &issue.work);
    let stored = match &issue.texts {
        Texts::There(stored) => (**stored).clone(),
        Texts::Read(place) => summary(issue, *place),
        Texts::Here => summary(issue, place),
    };
    w.number(stored.place.at);
    w.number(u64::from(stored.place.len));
    w.content_sum(stored.place.sum);
    w.count(stored.tags.len());
    for (field, ids) in &stored.tags {
        w.count(field.index());
        w.ids(ids.iter());
    }
    w.count(stored.disputed.len());
    for field in &stored.disputed {
        w.count(field.index());
    }
    w.optional(stored.ended.as_ref(), |w, ended| {
        w.name(&ended.by);
        write_how(w, ended.how);
    });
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

fn read_issue(
    r: &mut Reader<'_>,
    mut event_seen: impl FnMut(EventId, crate::journal::Event),
) -> Result<Issue, Unreadable> {
    let uid = r.id()?;
    let key = r.text()?;
    let stamps = Stamps {
        created_at: r.value()?,
        created_by: r.value()?,
        updated_at: r.value()?,
        own_closed_at: r.flag()?,
        own_close_reason: r.flag()?,
    };
    let reg = r.list(|r| {
        let field = r.variant(&Field::ALL, "a field")?;
        if is_text(field) {
            return Err(Unreadable("a short field"));
        }
        read_register(r, field)
    })?;
    let reg = Registers::from_distinct(reg).ok_or(Unreadable("a field twice"))?;
    let label_tags = r.list(|r| Ok((r.text()?, read_ids(r)?)))?;
    let dep_tags = read_edges(r)?;
    let dangling = read_dangling(r)?;
    let mut retracted = std::collections::BTreeMap::new();
    for _ in 0..r.count()? {
        let removed = (r.target()?, r.optional_text()?);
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
    let work = read_work(r)?;
    let place = TextPlace {
        at: r.number()?,
        len: r.small()?,
        sum: r.content_sum()?,
    };
    let tags = r.list(|r| Ok((r.variant(&Field::ALL, "a long field")?, r.ids()?)))?;
    let disputed = r.list(|r| r.variant(&Field::ALL, "a long field"))?;
    let ended = r.optional(read_ended)?;
    for _ in 0..r.count()? {
        let id = r.id()?;
        let event =
            crate::journal::Event::applied(id, Box::default(), r.name()?, r.optional_shared()?);
        event_seen(id, event);
    }
    Ok(Issue {
        uid,
        key,
        stamps,
        reg,
        labels: LabelTags::new(VecMap::from_distinct(label_tags)),
        dep_tags,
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
        work,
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
        w.target(&edge.to);
        w.name(&edge.kind);
        w.ids(tags.into_iter().map(|(id, _)| id));
    }
}

#[inline]
fn read_edges(r: &mut Reader<'_>) -> Result<DepTags, Unreadable> {
    let n = r.count()?;
    let mut edges = Vec::with_capacity(n);
    for _ in 0..n {
        let edge = Edge {
            to: r.target()?,
            kind: r.name()?,
        };
        let tags = r.list(|r| Ok((r.id()?, Meta::default())))?;
        let tags = IdMap::from_ascending(tags).ok_or(Unreadable("an edge's tags"))?;
        edges.push((edge, tags));
    }
    Ok(DepTags::from_entries(edges))
}

fn write_register(w: &mut Writer, register: &Register) {
    match register {
        Register::Value(_, tags) => write_tags(w, tags),
        Register::Status(tags) => {
            w.count(tags.len());
            for (id, entry) in tags {
                w.id(*id);
                w.value(&entry.status);
                w.optional_value(entry.closed_at.as_ref());
                w.optional_value(entry.close_reason.as_ref());
            }
        }
    }
}

fn read_register(r: &mut Reader<'_>, field: Field) -> Result<Register, Unreadable> {
    if field == Field::Status {
        let n = r.count()?;
        let mut tags = Vec::with_capacity(n);
        for _ in 0..n {
            let id = r.id()?;
            let entry = StatusEntry {
                status: r.value()?,
                closed_at: r.optional_value()?,
                close_reason: r.optional_value()?,
            };
            tags.push((id, entry));
        }
        IdMap::from_ascending(tags)
            .map(Register::Status)
            .ok_or(Unreadable("tags"))
    } else {
        let field = ValueField::new(field).ok_or(Unreadable("a register field"))?;
        read_tags(r).map(|tags| Register::Value(field, tags))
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
