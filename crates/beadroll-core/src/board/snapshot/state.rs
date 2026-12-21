use std::collections::BTreeMap;

use super::super::ancestry::{BoardAncestry, PlacedKind};
use super::super::awaiting::{AwaitOpKind, AwaitOpRecord, AwaitTag, ThreadAwaiting};
use super::super::event::{ActorMeta, AwaitAnswerKind, ClearAwaiting, RetractState, ThreadStatus};
use super::super::grammar::is_valid_board_channel;
use super::super::manifest::is_valid_board_handle;
use super::super::state::{BoardThread, KindHead, MessageRetraction, StatusHead};
use crate::id::EventId;
use crate::projection::codec::{Reader, Unreadable, Writer};
use crate::state::IdMap;

#[derive(Clone, Copy)]
pub(super) enum TargetRelation {
    AtOrAfter,
    StrictlyAfter,
}

pub(super) fn write_thread(w: &mut Writer, thread: &BoardThread) {
    w.id(thread.uid);
    w.text(&thread.channel);
    w.text(&thread.opening_kind);
    w.ids(thread.message_order.iter());
    w.byte(u8::from(thread.had_branch));
    w.count(thread.retractions.len());
    for op in &thread.retractions {
        w.id(op.event_id);
        w.id(op.message_uid);
        w.byte(u8::from(op.state.is_retracted()));
    }

    write_id_map(w, &thread.status_heads, |w, head| {
        w.byte(match head.status {
            ThreadStatus::Open => 0,
            ThreadStatus::Resolved => 1,
            ThreadStatus::Archived => 2,
        });
        w.optional_text(head.reason.as_deref());
        w.text(&head.by);
        w.number(head.at_ms);
    });

    write_id_map(w, &thread.kind_heads, |w, head| {
        w.text(&head.kind);
        w.text(&head.by);
        w.number(head.at_ms);
    });

    write_await_map(w, &thread.awaiting.explicit);
    write_await_map(w, &thread.awaiting.auto);

    w.count(thread.await_ops.len());
    for op in &thread.await_ops {
        w.id(op.event_id);
        write_actor(w, &op.actor);
        w.number(op.at_ms);
        match &op.kind {
            AwaitOpKind::ThreadOpen { awaiting } => {
                w.byte(0);
                write_strings(w, awaiting);
            }
            AwaitOpKind::MessageAdd {
                await_answer,
                await_add,
                await_clear,
            } => {
                w.byte(1);
                write_answer_kind(w, *await_answer);
                write_strings(w, await_add);
                w.byte(u8::from(await_clear.is_clear()));
            }
            AwaitOpKind::ThreadAwait {
                await_replace,
                await_add,
                await_clear,
                kind,
            } => {
                w.byte(2);
                match await_replace {
                    None => w.byte(0),
                    Some(keep) => {
                        w.byte(1);
                        write_strings(w, keep);
                    }
                }
                write_strings(w, await_add);
                w.byte(u8::from(await_clear.is_clear()));
                w.optional_text(kind.as_deref());
            }
            AwaitOpKind::ThreadClose => w.byte(3),
        }
    }
}

pub(super) fn read_thread(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
) -> Result<BoardThread, Unreadable> {
    let uid = r.id()?;
    if !is_applied(ancestry, uid) {
        return Err(Unreadable("board thread uid"));
    }
    let channel = r.text()?;
    if !is_valid_board_channel(&channel) {
        return Err(Unreadable("board thread channel"));
    }
    let opening_kind = r.text()?;
    if opening_kind.is_empty() {
        return Err(Unreadable("empty board opening kind"));
    }
    let message_order = r.ids()?;
    if message_order.first() != Some(&uid) {
        return Err(Unreadable("board thread root order"));
    }
    let had_branch = r.flag()?;
    let retractions = r.list(|r| {
        let event_id = r.id()?;
        let message_uid = r.id()?;
        if !is_applied(ancestry, event_id) || !ancestry.reaches(event_id, message_uid) {
            return Err(Unreadable("board retraction event"));
        }
        Ok(MessageRetraction {
            event_id,
            message_uid,
            state: read_retract_state(r)?,
        })
    })?;

    let status_heads =
        read_register_heads(r, ancestry, uid, TargetRelation::AtOrAfter, |r, id| {
            let status = match r.byte()? {
                0 => ThreadStatus::Open,
                1 => ThreadStatus::Resolved,
                2 => ThreadStatus::Archived,
                _ => return Err(Unreadable("board thread status")),
            };
            let reason = r.optional_text()?;
            let by = read_handle(r)?;
            let at_ms = r.number()?;
            if at_ms != id.millis() {
                return Err(Unreadable("board status at_ms"));
            }
            Ok(StatusHead {
                status,
                reason,
                by,
                at_ms,
            })
        })?;
    if status_heads.is_empty() {
        return Err(Unreadable("empty board status heads"));
    }

    let kind_heads = read_register_heads(r, ancestry, uid, TargetRelation::AtOrAfter, |r, id| {
        let kind = r.text()?;
        if kind.is_empty() {
            return Err(Unreadable("empty board thread kind"));
        }
        let by = read_handle(r)?;
        let at_ms = r.number()?;
        if at_ms != id.millis() {
            return Err(Unreadable("board kind at_ms"));
        }
        Ok(KindHead { kind, by, at_ms })
    })?;
    if kind_heads.is_empty() {
        return Err(Unreadable("empty board kind heads"));
    }

    let awaiting = ThreadAwaiting {
        explicit: read_await_map(r, ancestry, uid)?,
        auto: read_await_map(r, ancestry, uid)?,
    };
    let await_ops = read_await_ops(r, ancestry, uid)?;

    Ok(BoardThread {
        uid,
        channel,
        opening_kind,
        message_order,
        retractions,
        had_branch,
        status_heads,
        kind_heads,
        awaiting,
        await_ops,
    })
}

pub(super) fn read_retract_state(r: &mut Reader<'_>) -> Result<RetractState, Unreadable> {
    Ok(if r.flag()? {
        RetractState::Retracted
    } else {
        RetractState::Active
    })
}

fn read_await_ops(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
    thread_uid: EventId,
) -> Result<Vec<AwaitOpRecord>, Unreadable> {
    r.list_with_previous(|r, prev: Option<&AwaitOpRecord>| {
        let event_id = r.id()?;
        if !is_applied(ancestry, event_id)
            || !ancestry.reaches_or_eq(event_id, thread_uid)
            || prev.is_some_and(|op| op.event_id >= event_id)
        {
            return Err(Unreadable("board await op event"));
        }
        let actor = read_actor(r)?;
        let at_ms = r.number()?;
        if at_ms != event_id.millis() {
            return Err(Unreadable("board await op at_ms"));
        }
        let kind = match r.byte()? {
            0 => {
                if event_id != thread_uid {
                    return Err(Unreadable("board thread_open await op"));
                }
                let awaiting = read_handles(r)?;
                if awaiting.is_empty() {
                    return Err(Unreadable("empty board thread_open await op"));
                }
                AwaitOpKind::ThreadOpen { awaiting }
            }
            1 => {
                if event_id == thread_uid {
                    return Err(Unreadable("board message_add await op"));
                }
                let await_answer = read_answer_kind(r)?;
                let await_add = read_handles(r)?;
                let await_clear = read_clear_awaiting(r)?;
                if await_answer.is_none() && await_add.is_empty() && !await_clear.is_clear() {
                    return Err(Unreadable("empty board message_add await op"));
                }
                AwaitOpKind::MessageAdd {
                    await_answer,
                    await_add,
                    await_clear,
                }
            }
            2 => {
                if event_id == thread_uid {
                    return Err(Unreadable("board thread_await op"));
                }
                let await_replace = r.optional(read_handles)?;
                let await_add = read_handles(r)?;
                let await_clear = read_clear_awaiting(r)?;
                let kind = r.optional_text()?;
                if kind.as_ref().is_some_and(String::is_empty) {
                    return Err(Unreadable("empty board thread_await kind"));
                }
                if await_replace.is_none()
                    && await_add.is_empty()
                    && !await_clear.is_clear()
                    && kind.is_none()
                {
                    return Err(Unreadable("empty board thread_await op"));
                }
                AwaitOpKind::ThreadAwait {
                    await_replace,
                    await_add,
                    await_clear,
                    kind,
                }
            }
            3 => {
                if event_id == thread_uid {
                    return Err(Unreadable("board thread_close await op"));
                }
                AwaitOpKind::ThreadClose
            }
            _ => return Err(Unreadable("board await op kind")),
        };
        Ok(AwaitOpRecord {
            event_id,
            actor,
            at_ms,
            kind,
        })
    })
}

pub(super) fn is_applied(ancestry: &BoardAncestry, id: EventId) -> bool {
    matches!(ancestry.get(id).map(|e| e.kind), Some(PlacedKind::Applied))
}

pub(super) fn write_actor(w: &mut Writer, actor: &ActorMeta) {
    w.text(&actor.name);
    w.optional_text(actor.agent.as_deref());
    w.optional_text(actor.thread.as_deref());
    w.optional_text(actor.project.as_deref());
}

pub(super) fn read_actor(r: &mut Reader<'_>) -> Result<ActorMeta, Unreadable> {
    let name = read_handle(r)?;
    let agent = read_optional_non_empty(r)?;
    let thread = read_optional_non_empty(r)?;
    let project = read_optional_non_empty(r)?;
    Ok(ActorMeta {
        name,
        agent,
        thread,
        project,
    })
}

fn read_optional_non_empty(r: &mut Reader<'_>) -> Result<Option<String>, Unreadable> {
    let val = r.optional_text()?;
    if val.as_ref().is_some_and(String::is_empty) {
        return Err(Unreadable("empty board actor field"));
    }
    Ok(val)
}

pub(super) fn read_handle(r: &mut Reader<'_>) -> Result<String, Unreadable> {
    let handle = r.text()?;
    if !is_valid_board_handle(&handle) {
        return Err(Unreadable("board handle"));
    }
    Ok(handle)
}

fn read_handles(r: &mut Reader<'_>) -> Result<Vec<String>, Unreadable> {
    r.list_with_previous(|r, previous| {
        let handle = read_handle(r)?;
        if previous.is_some_and(|prev| prev >= &handle) {
            return Err(Unreadable("unsorted board handles"));
        }
        Ok(handle)
    })
}

pub(super) fn write_strings(w: &mut Writer, items: &[String]) {
    w.count(items.len());
    for item in items {
        w.text(item);
    }
}

pub(super) fn write_id_map<V>(
    w: &mut Writer,
    map: &IdMap<V>,
    mut write_val: impl FnMut(&mut Writer, &V),
) {
    w.count(map.len());
    for (&id, val) in map {
        w.id(id);
        write_val(w, val);
    }
}

pub(super) fn read_register_heads<V>(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
    target_uid: EventId,
    relation: TargetRelation,
    mut read_val: impl FnMut(&mut Reader<'_>, EventId) -> Result<V, Unreadable>,
) -> Result<IdMap<V>, Unreadable> {
    let entries = r.list(|r| {
        let id = r.id()?;
        let causal = match relation {
            TargetRelation::AtOrAfter => ancestry.reaches_or_eq(id, target_uid),
            TargetRelation::StrictlyAfter => ancestry.reaches(id, target_uid),
        };
        if !is_applied(ancestry, id) || !causal {
            return Err(Unreadable("board head event"));
        }
        Ok((id, read_val(r, id)?))
    })?;
    if entries.len() > 1 && entries.len() <= 8 {
        for (i, &(id_a, _)) in entries.iter().enumerate() {
            for &(id_b, _) in &entries[i + 1..] {
                if ancestry.reaches(id_a, id_b) || ancestry.reaches(id_b, id_a) {
                    return Err(Unreadable("board register heads not maximal"));
                }
            }
        }
    } else if entries.len() > 8 {
        let mut seen_chains = BTreeMap::new();
        for &(id, _) in &entries {
            let Some(node) = ancestry.get(id) else {
                return Err(Unreadable("board head event"));
            };
            if seen_chains.insert(node.chain, node.pos).is_some() {
                return Err(Unreadable("board register heads not maximal"));
            }
        }
        let cover = ancestry.strict_past_clock(entries.iter().map(|&(id, _)| id));
        if seen_chains
            .iter()
            .any(|(&chain, &pos)| cover.reaches_chain_pos(ancestry, chain, pos))
        {
            return Err(Unreadable("board register heads not maximal"));
        }
    }
    IdMap::from_ascending(entries).ok_or(Unreadable("unsorted board id map"))
}

fn write_await_map(w: &mut Writer, map: &BTreeMap<String, IdMap<AwaitTag>>) {
    w.count(map.len());
    for (handle, tags) in map {
        w.text(handle);
        write_id_map(w, tags, |w, tag| {
            w.text(&tag.by);
            w.number(tag.at_ms);
            w.optional_id(tag.origin_msg);
        });
    }
}

fn read_await_map(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
    thread_uid: EventId,
) -> Result<BTreeMap<String, IdMap<AwaitTag>>, Unreadable> {
    let count = r.count()?;
    let mut out = BTreeMap::new();
    for _ in 0..count {
        let handle = read_handle(r)?;
        let entries = r.list(|r| {
            let id = r.id()?;
            if !is_applied(ancestry, id) || !ancestry.reaches_or_eq(id, thread_uid) {
                return Err(Unreadable("board awaiting tag event"));
            }
            let by = read_handle(r)?;
            let at_ms = r.number()?;
            let origin_msg = r.optional_id()?;
            if let Some(origin) = origin_msg
                && (!is_applied(ancestry, origin) || !ancestry.reaches_or_eq(origin, thread_uid))
            {
                return Err(Unreadable("board awaiting origin_msg"));
            }
            Ok((
                id,
                AwaitTag {
                    by,
                    at_ms,
                    origin_msg,
                },
            ))
        })?;
        let tags = IdMap::from_ascending(entries).ok_or(Unreadable("unsorted board awaiting"))?;
        if tags.is_empty() || out.insert(handle, tags).is_some() {
            return Err(Unreadable("board awaiting map"));
        }
    }
    Ok(out)
}

fn write_answer_kind(w: &mut Writer, answer: Option<AwaitAnswerKind>) {
    w.byte(match answer {
        None => 0,
        Some(AwaitAnswerKind::Explicit) => 1,
        Some(AwaitAnswerKind::Auto) => 2,
        Some(AwaitAnswerKind::Both) => 3,
    });
}

fn read_answer_kind(r: &mut Reader<'_>) -> Result<Option<AwaitAnswerKind>, Unreadable> {
    match r.byte()? {
        0 => Ok(None),
        1 => Ok(Some(AwaitAnswerKind::Explicit)),
        2 => Ok(Some(AwaitAnswerKind::Auto)),
        3 => Ok(Some(AwaitAnswerKind::Both)),
        _ => Err(Unreadable("board await answer kind")),
    }
}

fn read_clear_awaiting(r: &mut Reader<'_>) -> Result<ClearAwaiting, Unreadable> {
    Ok(if r.flag()? {
        ClearAwaiting::Clear
    } else {
        ClearAwaiting::Keep
    })
}
