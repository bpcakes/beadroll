use std::collections::BTreeMap;

use super::super::ancestry::BoardAncestry;
use super::super::event::RetractState;
use super::super::grammar::extract_mentions;
use super::super::state::{BoardMessage, BoardThread, RetractHead};
use super::state::{
    TargetRelation, is_applied, read_actor, read_handle, read_register_heads, read_strings,
    write_actor, write_id_map, write_strings,
};
use crate::id::EventId;
use crate::projection::codec::{Reader, Unreadable, Writer};

pub(super) fn write_message(w: &mut Writer, msg: &BoardMessage) {
    w.id(msg.uid);
    w.id(msg.thread_uid);
    w.optional_id(msg.reply_to);
    write_actor(w, &msg.actor);
    w.number(msg.at_ms);
    w.text(&msg.body);
    write_strings(w, &msg.mentions);
    write_id_map(w, &msg.retract_heads, |w, head| {
        w.byte(u8::from(head.is_retracted()));
        w.optional_text(head.reason.as_deref());
        w.text(&head.by);
        w.number(head.at_ms);
    });
}

pub(super) fn read_message(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
    threads: &BTreeMap<EventId, BoardThread>,
) -> Result<BoardMessage, Unreadable> {
    let uid = r.id()?;
    if !is_applied(ancestry, uid) {
        return Err(Unreadable("board message uid"));
    }
    let thread_uid = r.id()?;
    if !threads.contains_key(&thread_uid) {
        return Err(Unreadable("board message thread"));
    }
    let reply_to = r.optional_id()?;
    if uid == thread_uid {
        if reply_to.is_some() {
            return Err(Unreadable("board root reply_to"));
        }
    } else if !ancestry.reaches(uid, thread_uid) {
        return Err(Unreadable("board message causality"));
    }
    let actor = read_actor(r)?;
    let at_ms = r.number()?;
    if at_ms != uid.millis() {
        return Err(Unreadable("board message at_ms"));
    }
    let body = r.text()?;
    if body.is_empty() {
        return Err(Unreadable("empty board message body"));
    }
    let mentions = read_strings(r)?;
    if mentions != extract_mentions(&body) {
        return Err(Unreadable("board message mentions"));
    }
    let retract_heads =
        read_register_heads(r, ancestry, uid, TargetRelation::StrictlyAfter, |r, id| {
            let state = if r.flag()? {
                RetractState::Retracted
            } else {
                RetractState::Active
            };
            let reason = r.optional_text()?;
            let by = read_handle(r)?;
            let at_ms = r.number()?;
            if at_ms != id.millis() {
                return Err(Unreadable("board retract at_ms"));
            }
            Ok(RetractHead {
                state,
                reason,
                by,
                at_ms,
            })
        })?;
    Ok(BoardMessage {
        uid,
        thread_uid,
        reply_to,
        actor,
        at_ms,
        body,
        mentions,
        retract_heads,
    })
}
