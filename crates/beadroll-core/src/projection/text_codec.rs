use std::collections::BTreeMap;

use super::codec::{Reader, Unreadable, Writer};
use super::state_codec::{read_claim, read_how, read_tags, write_claim, write_how, write_tags};
use crate::event::Field;
use crate::id::EventId;
use crate::json::Object;
use crate::query::split;
use crate::state::{
    Comment, DepTags, EndedClaim, Issue, LostClaim, Meta, Provisional, Register, Registers,
    ReleasedOffline, ReopenNote, Stale, Stored, TextPlace, Texts, ValueField, is_text,
};

static NO_MEMBERS: std::sync::LazyLock<Object> = std::sync::LazyLock::new(Object::new);

pub(super) fn summary(issue: &Issue, place: TextPlace) -> Stored {
    let (mut tags, mut disputed) = (Vec::new(), Vec::new());
    for register in issue
        .reg
        .iter()
        .filter(|register| is_text(register.field()))
    {
        let field = register.field();
        tags.push((field, register.ids().collect()));
        if split(register) {
            disputed.push(field);
        }
    }
    Stored {
        place,
        tags,
        disputed,
        ended: issue.claim_history.last().map(EndedClaim::ending),
    }
}

pub(crate) fn write_texts(issue: &Issue) -> Vec<u8> {
    let mut w = Writer::default();
    w.count(issue.reg.len());
    for register in &issue.reg {
        let field = register.field();
        w.count(field.index());
        match register {
            Register::Value(_, tags) if is_text(field) => {
                w.byte(1);
                write_tags(&mut w, tags);
            }
            Register::Value(..) | Register::Status(_) => w.byte(0),
        }
    }
    w.count(issue.comments.len());
    for comment in &issue.comments {
        match comment {
            Comment::Native {
                uid,
                seq,
                author,
                by,
                text,
                where_,
            } => {
                w.byte(0);
                w.id(*uid);
                w.number(*seq);
                w.name(author);
                w.optional_name(by.as_ref());
                w.text(text);
                w.optional_shared(where_.as_ref());
            }
            Comment::Imported(members) => {
                w.byte(1);
                w.object(members);
            }
        }
    }
    w.byte(u8::from(issue.extra.is_some()));
    if let Some(extra) = &issue.extra {
        w.object(extra);
    }
    write_edge_metadata(&mut w, &issue.dep_tags);
    write_history(&mut w, issue);
    w.finish()
}

fn write_edge_metadata(w: &mut Writer, edges: &DepTags) {
    w.count(edges.len());
    for tags in edges.values() {
        w.count(tags.len());
        for (id, meta) in tags {
            w.id(*id);
            w.object(meta.members().unwrap_or(&NO_MEMBERS));
        }
    }
}

fn read_edge_metadata(r: &mut Reader<'_>) -> Result<Vec<Vec<(EventId, Object)>>, Unreadable> {
    let n = r.count()?;
    let mut edges = Vec::with_capacity(n);
    for _ in 0..n {
        let m = r.count()?;
        let mut tags = Vec::with_capacity(m);
        for _ in 0..m {
            tags.push((r.id()?, r.object()?));
        }
        edges.push(tags);
    }
    Ok(edges)
}

fn of_edges(metadata: &[Vec<(EventId, Object)>], edges: &DepTags) -> bool {
    metadata.len() == edges.len()
        && (metadata.iter().zip(edges.values())).all(|(read, tags)| {
            read.len() == tags.len()
                && (read.iter().zip(tags.iter())).all(|((id, _), (tag, _))| id == tag)
        })
}

fn write_history(w: &mut Writer, issue: &Issue) {
    w.count(issue.claim_history.len());
    for ended in &issue.claim_history {
        write_claim(w, &ended.claim);
        w.id(ended.ending);
        w.name(&ended.ended_by);
        write_how(w, ended.how);
        w.optional_text(ended.reason.as_deref());
    }
    w.count(issue.released_offline.len());
    for offline in &issue.released_offline {
        write_offline(w, &offline.claim);
        w.id(offline.ending);
        w.name(&offline.ended_by);
        w.optional_text(offline.reason.as_deref());
    }
    w.count(issue.lost_claims.len());
    for lost in &issue.lost_claims {
        w.name(&lost.by);
        w.name(&lost.held_by);
        w.id(lost.event);
    }
    w.count(issue.stale.len());
    for stale in &issue.stale {
        w.op_name(stale.op);
        w.name(&stale.by);
        w.id(stale.event);
        w.optional_target(stale.claim.as_ref());
    }
    w.count(issue.reopen_notes.len());
    for note in issue.reopen_notes.values() {
        w.id(note.event);
        w.name(&note.by);
        w.text(&note.reason);
    }
}

struct History {
    ended: Vec<EndedClaim>,
    released: Vec<ReleasedOffline>,
    lost: Vec<LostClaim>,
    stale: Vec<Stale>,
    reopen_notes: BTreeMap<EventId, ReopenNote>,
}

fn read_history(r: &mut Reader<'_>) -> Result<History, Unreadable> {
    let mut ended = Vec::new();
    for _ in 0..r.count()? {
        ended.push(EndedClaim {
            claim: read_claim(r)?,
            ending: r.id()?,
            ended_by: r.name()?,
            how: read_how(r)?,
            reason: r.optional_text()?,
        });
    }
    let mut released = Vec::new();
    for _ in 0..r.count()? {
        released.push(ReleasedOffline {
            claim: read_offline(r)?,
            ending: r.id()?,
            ended_by: r.name()?,
            reason: r.optional_text()?,
        });
    }
    let mut lost = Vec::new();
    for _ in 0..r.count()? {
        lost.push(LostClaim {
            by: r.name()?,
            held_by: r.name()?,
            event: r.id()?,
        });
    }
    let mut stale = Vec::new();
    for _ in 0..r.count()? {
        stale.push(Stale {
            op: r.op_name()?,
            by: r.name()?,
            event: r.id()?,
            claim: r.optional_target()?,
        });
    }
    let mut reopen_notes = BTreeMap::new();
    for _ in 0..r.count()? {
        let event = r.id()?;
        let note = ReopenNote {
            event,
            by: r.name()?,
            reason: r.text()?,
        };
        reopen_notes.insert(event, note);
    }
    Ok(History {
        ended,
        released,
        lost,
        stale,
        reopen_notes,
    })
}

pub(crate) fn read_texts(
    issue: &mut Issue,
    bytes: &[u8],
    place: TextPlace,
) -> Result<(), Unreadable> {
    let Texts::There(stored) = &issue.texts else {
        return Ok(());
    };
    if stored.place != place {
        return Err(Unreadable("texts of another place"));
    }
    let mut r = Reader::new(bytes);
    let mut order = Vec::new();
    let mut seen_order: u32 = 0;
    for _ in 0..r.count()? {
        let field = Field::ALL.get(r.index()?).copied();
        let field = field.ok_or(Unreadable("a field"))?;
        if field != Field::Status && ValueField::new(field).is_none() {
            return Err(Unreadable("a register field"));
        }
        let bit = 1_u32 << field.index();
        if seen_order & bit != 0 {
            return Err(Unreadable("a field twice"));
        }
        seen_order |= bit;
        let long = r.flag()?;
        if long != is_text(field) {
            return Err(Unreadable("a long field"));
        }
        let read = if long {
            let value_field = ValueField::new(field).ok_or(Unreadable("a long field"))?;
            Some((value_field, read_tags(&mut r)?))
        } else {
            None
        };
        order.push((field, read));
    }
    let mut comments = Vec::new();
    for _ in 0..r.count()? {
        comments.push(match r.byte()? {
            0 => Comment::Native {
                uid: r.id()?,
                seq: r.number()?,
                author: r.name()?,
                by: r.optional_name()?,
                text: r.text()?,
                where_: r.optional_shared()?,
            },
            1 => Comment::Imported(r.object()?),
            _ => return Err(Unreadable("a comment")),
        });
    }
    let extra = r.flag()?.then(|| r.object()).transpose()?.map(Box::new);
    let metadata = read_edge_metadata(&mut r)?;
    let history = read_history(&mut r)?;
    r.done()?;
    let tags: Vec<(Field, Vec<EventId>)> = (order.iter())
        .filter_map(|(field, tags)| {
            tags.as_ref()
                .map(|(_, tags)| (*field, tags.iter().map(|(id, _)| *id).collect()))
        })
        .collect();
    if tags != stored.tags
        || !of_edges(&metadata, &issue.dep_tags)
        || history.ended.last().map(EndedClaim::ending) != stored.ended
    {
        return Err(Unreadable("texts of another issue"));
    }
    if issue.reg.iter().any(|register| is_text(register.field())) {
        return Err(Unreadable("a field twice"));
    }
    let mut held = std::mem::take(&mut issue.reg).into_entries();
    let mut reg = Vec::with_capacity(order.len() + held.len());
    for (field, tags) in order {
        match tags {
            Some((value_field, tags)) => reg.push(Register::Value(value_field, tags)),
            None => {
                if let Some(at) = held.iter().position(|was| was.field() == field) {
                    reg.push(held.remove(at));
                }
            }
        }
    }
    reg.extend(held);
    issue.reg = Registers::from_distinct(reg).ok_or(Unreadable("a field twice"))?;
    issue.comments = comments;
    issue.extra = extra;
    for (tags, read) in issue.dep_tags.values_mut().zip(metadata) {
        for (meta, (_, members)) in tags.values_mut().zip(read) {
            *meta = Meta::of(members);
        }
    }
    issue.claim_history = history.ended;
    issue.reopen_notes = history.reopen_notes;
    issue.released_offline = history.released;
    issue.lost_claims = history.lost;
    issue.stale = history.stale;
    issue.texts = Texts::Read(place);
    Ok(())
}

pub(super) fn write_offline(w: &mut Writer, offline: &Provisional) {
    w.id(offline.id);
    w.name(&offline.owner);
    w.name(&offline.machine);
    w.optional_name(offline.agent.as_ref());
    w.optional_name(offline.thread.as_ref());
    w.optional_shared(offline.where_.as_ref());
}

pub(super) fn read_offline(r: &mut Reader<'_>) -> Result<Provisional, Unreadable> {
    Ok(Provisional {
        id: r.id()?,
        owner: r.name()?,
        machine: r.name()?,
        agent: r.optional_name()?,
        thread: r.optional_name()?,
        where_: r.optional_shared()?,
    })
}
