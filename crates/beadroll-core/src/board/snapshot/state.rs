use std::collections::BTreeMap;

use super::super::ancestry::{BoardAncestry, PlacedKind};
use super::super::awaiting::{AwaitOpKind, AwaitOpRecord, AwaitTag, ThreadAwaiting};
use super::super::event::{ActorMeta, AwaitAnswerKind, ClearAwaiting, RetractState, ThreadStatus};
use super::super::state::{BoardMessage, BoardThread, KindHead, RetractHead, StatusHead};
use crate::id::EventId;
use crate::projection::codec::{Reader, Unreadable, Writer};
use crate::state::IdMap;

pub(super) fn write_thread(w: &mut Writer, thread: &BoardThread) {
    w.id(thread.uid);
    w.text(&thread.channel);
    w.ids(thread.message_order.iter());
    w.byte(u8::from(thread.had_branch));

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
        w.text(&op.actor);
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
    if !matches!(ancestry.get(uid).map(|e| e.kind), Some(PlacedKind::Applied)) {
        return Err(Unreadable("board thread uid"));
    }
    let channel = r.text()?;
    let message_order = r.ids()?;
    if message_order.first() != Some(&uid) {
        return Err(Unreadable("board thread root order"));
    }
    let had_branch = r.flag()?;

    let status_heads = read_id_map(r, ancestry, |r| {
        let status = match r.byte()? {
            0 => ThreadStatus::Open,
            1 => ThreadStatus::Resolved,
            2 => ThreadStatus::Archived,
            _ => return Err(Unreadable("board thread status")),
        };
        Ok(StatusHead {
            status,
            reason: r.optional_text()?,
            by: r.text()?,
            at_ms: r.number()?,
        })
    })?;
    if status_heads.is_empty() {
        return Err(Unreadable("empty board status heads"));
    }

    let kind_heads = read_id_map(r, ancestry, |r| {
        Ok(KindHead {
            kind: r.text()?,
            by: r.text()?,
            at_ms: r.number()?,
        })
    })?;
    if kind_heads.is_empty() {
        return Err(Unreadable("empty board kind heads"));
    }

    let awaiting = ThreadAwaiting {
        explicit: read_await_map(r, ancestry)?,
        auto: read_await_map(r, ancestry)?,
    };

    let op_count = r.count()?;
    let mut await_ops = Vec::with_capacity(op_count.min(8));
    let mut prev_op: Option<EventId> = None;
    for _ in 0..op_count {
        let event_id = r.id()?;
        if !ancestry.contains(event_id) || prev_op.is_some_and(|p| p >= event_id) {
            return Err(Unreadable("board await op event"));
        }
        prev_op = Some(event_id);
        let actor = r.text()?;
        let at_ms = r.number()?;
        let kind = match r.byte()? {
            0 => AwaitOpKind::ThreadOpen {
                awaiting: read_strings(r)?,
            },
            1 => AwaitOpKind::MessageAdd {
                await_answer: read_answer_kind(r)?,
                await_add: read_strings(r)?,
                await_clear: read_clear_awaiting(r)?,
            },
            2 => {
                let await_replace = if r.flag()? {
                    Some(read_strings(r)?)
                } else {
                    None
                };
                let await_add = read_strings(r)?;
                let await_clear = read_clear_awaiting(r)?;
                AwaitOpKind::ThreadAwait {
                    await_replace,
                    await_add,
                    await_clear,
                }
            }
            3 => AwaitOpKind::ThreadClose,
            _ => return Err(Unreadable("board await op kind")),
        };
        await_ops.push(AwaitOpRecord {
            event_id,
            actor,
            at_ms,
            kind,
        });
    }

    Ok(BoardThread {
        uid,
        channel,
        message_order,
        had_branch,
        status_heads,
        kind_heads,
        awaiting,
        await_ops,
    })
}

pub(super) fn write_message(w: &mut Writer, msg: &BoardMessage) {
    w.id(msg.uid);
    w.id(msg.thread_uid);
    w.optional_id(msg.reply_to);
    w.text(&msg.actor.name);
    w.optional_text(msg.actor.agent.as_deref());
    w.optional_text(msg.actor.thread.as_deref());
    w.optional_text(msg.actor.project.as_deref());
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
    if !matches!(ancestry.get(uid).map(|e| e.kind), Some(PlacedKind::Applied)) {
        return Err(Unreadable("board message uid"));
    }
    let thread_uid = r.id()?;
    if !threads.contains_key(&thread_uid) {
        return Err(Unreadable("board message thread"));
    }
    let reply_to = r.optional_id()?;
    if uid == thread_uid && reply_to.is_some() {
        return Err(Unreadable("board root reply_to"));
    }
    let actor = ActorMeta {
        name: r.text()?,
        agent: r.optional_text()?,
        thread: r.optional_text()?,
        project: r.optional_text()?,
    };
    let at_ms = r.number()?;
    let body = r.text()?;
    let mentions = read_strings(r)?;
    let retract_heads = read_id_map(r, ancestry, |r| {
        Ok(RetractHead {
            state: if r.flag()? {
                RetractState::Retracted
            } else {
                RetractState::Active
            },
            reason: r.optional_text()?,
            by: r.text()?,
            at_ms: r.number()?,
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

fn write_strings(w: &mut Writer, items: &[String]) {
    w.count(items.len());
    for item in items {
        w.text(item);
    }
}

fn read_strings(r: &mut Reader<'_>) -> Result<Vec<String>, Unreadable> {
    let count = r.count()?;
    let mut out = Vec::with_capacity(count.min(8));
    for _ in 0..count {
        out.push(r.text()?);
    }
    Ok(out)
}

fn write_id_map<V>(w: &mut Writer, map: &IdMap<V>, mut write_val: impl FnMut(&mut Writer, &V)) {
    w.count(map.len());
    for (&id, val) in map {
        w.id(id);
        write_val(w, val);
    }
}

fn read_id_map<V>(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
    mut read_val: impl FnMut(&mut Reader<'_>) -> Result<V, Unreadable>,
) -> Result<IdMap<V>, Unreadable> {
    let count = r.count()?;
    let mut entries = Vec::with_capacity(count.min(8));
    for _ in 0..count {
        let id = r.id()?;
        if !ancestry.contains(id) {
            return Err(Unreadable("board head event"));
        }
        entries.push((id, read_val(r)?));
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
) -> Result<BTreeMap<String, IdMap<AwaitTag>>, Unreadable> {
    let count = r.count()?;
    let mut out = BTreeMap::new();
    for _ in 0..count {
        let handle = r.text()?;
        let tags = read_id_map(r, ancestry, |r| {
            Ok(AwaitTag {
                by: r.text()?,
                at_ms: r.number()?,
                origin_msg: r.optional_id()?,
            })
        })?;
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
