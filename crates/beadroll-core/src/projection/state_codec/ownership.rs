use super::super::codec::{Reader, Unreadable, Writer};
use super::super::text_codec::{read_offline, write_offline};
use crate::json::{Int, Value};
use crate::state::{Claim, ClaimEnding, Ended, Issue, Provisional, Unconfirmed};

pub(super) struct Ownership {
    pub(super) claim: Option<Box<Claim>>,
    pub(super) claim_generation: Int,
    pub(super) provisional_claims: Vec<Provisional>,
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
        w.id(entry.event);
        w.op_name(entry.op);
        w.text(&entry.by);
        w.optional_value(entry.where_.as_ref());
    }
}

pub(super) fn read_unconfirmed(r: &mut Reader<'_>) -> Result<Vec<Unconfirmed>, Unreadable> {
    let mut entries = Vec::new();
    for _ in 0..r.count()? {
        entries.push(Unconfirmed {
            event: r.id()?,
            op: r.op_name()?,
            by: r.text()?,
            where_: r.optional_value()?,
        });
    }
    Ok(entries)
}

pub(in super::super) fn write_how(w: &mut Writer, how: ClaimEnding) {
    w.count(how.index());
}

pub(in super::super) fn read_how(r: &mut Reader<'_>) -> Result<ClaimEnding, Unreadable> {
    ClaimEnding::ALL
        .get(r.index()?)
        .copied()
        .ok_or(Unreadable("an ending"))
}

pub(super) fn read_ended(r: &mut Reader<'_>) -> Result<Ended, Unreadable> {
    Ok(Ended {
        by: r.name()?,
        how: read_how(r)?,
    })
}

pub(in super::super) fn write_claim(w: &mut Writer, claim: &Claim) {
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

pub(in super::super) fn read_claim(r: &mut Reader<'_>) -> Result<Claim, Unreadable> {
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
