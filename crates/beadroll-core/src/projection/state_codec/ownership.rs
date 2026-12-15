use super::super::codec::{Reader, Unreadable, Writer};
use super::super::text_codec::{read_offline, write_offline};
use crate::json::{Int, Value};
use crate::state::{
    Claim, ClaimEnding, ClaimKind, Ended, Issue, IssueWork, PlacedTip, Provisional, ReleasedWork,
    Unconfirmed,
};

pub(super) struct Ownership {
    pub(super) claim: Option<Box<Claim>>,
    pub(super) claim_generation: Int,
    pub(super) provisional_claims: Vec<Provisional>,
}

pub(super) fn write_ownership(w: &mut Writer, issue: &Issue) {
    w.optional(issue.claim.as_deref(), write_claim);
    w.value(&Value::Int(issue.claim_generation.clone()));
    w.count(issue.provisional_claims.len());
    for offline in &issue.provisional_claims {
        write_offline(w, offline);
    }
}

pub(super) fn read_ownership(r: &mut Reader<'_>) -> Result<Ownership, Unreadable> {
    let claim = r.optional(read_claim)?.map(Box::new);
    let claim_generation = read_int(r)?;
    let provisional_claims = r.list(read_offline)?;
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
    r.list(|r| {
        Ok(Unconfirmed {
            event: r.id()?,
            op: r.op_name()?,
            by: r.text()?,
            where_: r.optional_value()?,
        })
    })
}

fn write_placed_tip(w: &mut Writer, tip: &PlacedTip) {
    w.id(tip.event);
    w.shared(&tip.place);
}

fn read_placed_tip(r: &mut Reader<'_>) -> Result<PlacedTip, Unreadable> {
    Ok(PlacedTip {
        event: r.id()?,
        place: r.shared()?,
    })
}

fn write_claim_kind(w: &mut Writer, kind: ClaimKind) {
    w.byte(match kind {
        ClaimKind::Confirmed => 0,
        ClaimKind::Provisional => 1,
    });
}

fn read_claim_kind(r: &mut Reader<'_>) -> Result<ClaimKind, Unreadable> {
    match r.byte()? {
        0 => Ok(ClaimKind::Confirmed),
        1 => Ok(ClaimKind::Provisional),
        _ => Err(Unreadable("a claim kind")),
    }
}

pub(super) fn write_work(w: &mut Writer, work: &IssueWork) {
    w.optional(work.confirmed.as_ref(), write_placed_tip);
    w.count(work.provisional.len());
    for (claim_id, tip) in &work.provisional {
        w.id(*claim_id);
        write_placed_tip(w, tip);
    }
    w.optional_id(work.confirmed_claim);
    w.ids(work.confirmed_endings.iter());
    w.count(work.released.len());
    for released in &work.released {
        w.id(released.event);
        w.id(released.claim);
        write_claim_kind(w, released.kind);
        w.name(&released.owner);
        w.optional(released.tip.as_ref(), write_placed_tip);
    }
}

pub(super) fn read_work(r: &mut Reader<'_>) -> Result<IssueWork, Unreadable> {
    let confirmed = r.optional(read_placed_tip)?;
    let provisional = r.list(|r| Ok((r.id()?, read_placed_tip(r)?)))?;
    if !provisional.windows(2).all(|pair| pair[0].0 < pair[1].0) {
        return Err(Unreadable("provisional work"));
    }
    let confirmed_claim = r.optional_id()?;
    let confirmed_endings = r.ids()?;
    if !confirmed_endings.windows(2).all(|pair| pair[0] < pair[1])
        || (confirmed_claim.is_none() && !confirmed_endings.is_empty())
    {
        return Err(Unreadable("confirmed endings"));
    }
    let released = r.list(|r| {
        Ok(ReleasedWork {
            event: r.id()?,
            claim: r.id()?,
            kind: read_claim_kind(r)?,
            owner: r.name()?,
            tip: r.optional(read_placed_tip)?,
        })
    })?;
    if !released
        .windows(2)
        .all(|pair| pair[0].event < pair[1].event)
    {
        return Err(Unreadable("released work"));
    }
    Ok(IssueWork {
        confirmed,
        provisional,
        confirmed_claim,
        confirmed_endings,
        released,
    })
}

pub(in super::super) fn write_how(w: &mut Writer, how: ClaimEnding) {
    w.count(how.index());
}

pub(in super::super) fn read_how(r: &mut Reader<'_>) -> Result<ClaimEnding, Unreadable> {
    r.variant(&ClaimEnding::ALL, "an ending")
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

#[cfg(test)]
mod tests {
    use super::{read_work, write_work};
    use crate::id::EventId;
    use crate::projection::codec::{Reader, Unreadable, Writer};
    use crate::state::IssueWork;

    fn id(n: u128) -> EventId {
        EventId::from_u128(n)
    }

    fn roundtrip(work: &IssueWork) -> Result<IssueWork, Unreadable> {
        let mut w = Writer::default();
        write_work(&mut w, work);
        let bytes = w.finish();
        let mut r = Reader::new(&bytes);
        read_work(&mut r)
    }

    #[test]
    fn work_codec_roundtrips_and_validates_confirmed_endings() {
        let valid = IssueWork {
            confirmed_claim: Some(id(2)),
            confirmed_endings: vec![id(3), id(4)],
            ..IssueWork::default()
        };
        assert_eq!(roundtrip(&valid), Ok(valid));

        let duplicate = IssueWork {
            confirmed_claim: Some(id(2)),
            confirmed_endings: vec![id(3), id(3)],
            ..IssueWork::default()
        };
        assert_eq!(roundtrip(&duplicate), Err(Unreadable("confirmed endings")));

        let descending = IssueWork {
            confirmed_claim: Some(id(2)),
            confirmed_endings: vec![id(4), id(3)],
            ..IssueWork::default()
        };
        assert_eq!(roundtrip(&descending), Err(Unreadable("confirmed endings")));

        let orphan = IssueWork {
            confirmed_claim: None,
            confirmed_endings: vec![id(3)],
            ..IssueWork::default()
        };
        assert_eq!(roundtrip(&orphan), Err(Unreadable("confirmed endings")));
    }
}
