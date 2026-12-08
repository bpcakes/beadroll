use super::super::codec::{Reader, Unreadable, Writer};
use super::super::text_codec::{read_offline, write_offline};
use crate::json::{Int, Value};
use crate::state::{
    Claim, DepTags, Edge, Ended, IdMap, IdSet, Issue, Meta, Provisional, Target, Unconfirmed,
};

const ENDINGS: [&str; 5] = ["takeover", "release", "close", "reopen", "delete"];

pub(super) struct Ownership {
    pub(super) claim: Option<Box<Claim>>,
    pub(super) claim_generation: Int,
    pub(super) provisional_claims: Vec<Provisional>,
}

pub(super) fn write_edges(w: &mut Writer, edges: &DepTags) {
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
pub(super) fn read_edges(r: &mut Reader<'_>) -> Result<DepTags, Unreadable> {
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

pub(super) fn write_ownership(w: &mut Writer, issue: &Issue) {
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

pub(super) fn read_ownership(r: &mut Reader<'_>) -> Result<Ownership, Unreadable> {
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

pub(super) fn write_unconfirmed(w: &mut Writer, entries: &[Unconfirmed]) {
    w.count(entries.len());
    for entry in entries {
        w.text(&entry.event);
        w.value(&entry.op);
        w.text(&entry.by);
        w.text(&entry.at);
        w.optional_value(entry.where_.as_ref());
    }
}

pub(super) fn read_unconfirmed(r: &mut Reader<'_>) -> Result<Vec<Unconfirmed>, Unreadable> {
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

pub(in crate::projection) fn write_how(w: &mut Writer, how: &str) {
    let at = ENDINGS.iter().position(|known| *known == how);
    w.count(at.unwrap_or(ENDINGS.len()));
}

pub(in crate::projection) fn read_how(r: &mut Reader<'_>) -> Result<&'static str, Unreadable> {
    (ENDINGS.get(r.index()?).copied()).ok_or(Unreadable("an ending"))
}

pub(super) fn read_ended(r: &mut Reader<'_>) -> Result<Ended, Unreadable> {
    Ok(Ended {
        by: r.name()?,
        how: read_how(r)?,
    })
}

pub(in crate::projection) fn write_claim(w: &mut Writer, claim: &Claim) {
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

pub(in crate::projection) fn read_claim(r: &mut Reader<'_>) -> Result<Claim, Unreadable> {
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

pub(in crate::projection) fn write_tags(w: &mut Writer, tags: &IdMap<Value>) {
    w.count(tags.len());
    for (id, value) in tags {
        w.id(*id);
        w.value(value);
    }
}

pub(in crate::projection) fn read_tags(r: &mut Reader<'_>) -> Result<IdMap<Value>, Unreadable> {
    let n = r.count()?;
    let mut tags = Vec::with_capacity(n);
    for _ in 0..n {
        tags.push((r.id()?, r.value()?));
    }
    IdMap::from_ascending(tags).ok_or(Unreadable("tags"))
}

pub(super) fn read_ids(r: &mut Reader<'_>) -> Result<IdSet, Unreadable> {
    IdSet::from_ascending(r.ids()?).ok_or(Unreadable("ids"))
}

pub(super) fn write_values(w: &mut Writer, values: &[Value]) {
    w.count(values.len());
    for value in values {
        w.value(value);
    }
}

pub(super) fn read_values(r: &mut Reader<'_>) -> Result<Vec<Value>, Unreadable> {
    let n = r.count()?;
    (0..n).map(|_| r.value()).collect()
}
