use super::*;
use crate::id::{EventId, ReplicaId};

pub(super) fn ev_id(ms: u64, seq: u128) -> EventId {
    let raw = (u128::from(ms) << 80) | (0x7000u128 << 64) | (0x8000u128 << 48) | seq;
    EventId::from_u128(raw)
}

pub(super) fn rep(hex: &str) -> ReplicaId {
    ReplicaId::parse(hex).unwrap()
}

pub(super) fn open_ev(
    id: EventId,
    who: (ReplicaId, &str),
    deps: Vec<EventId>,
    channel: &str,
    body: &str,
    kind: &str,
    awaiting: &[&str],
) -> BoardEvent {
    BoardEvent {
        id,
        replica: who.0,
        deps,
        actor: ActorMeta::named(who.1),
        op: BoardOp::ThreadOpen {
            channel: channel.to_owned(),
            body: body.to_owned(),
            kind: kind.to_owned(),
            awaiting: awaiting.iter().map(|s| (*s).to_owned()).collect(),
        },
    }
}

pub(super) fn msg_ev(
    id: EventId,
    who: (ReplicaId, &str),
    deps: Vec<EventId>,
    thread_uid: EventId,
    body: &str,
    reply_to: Option<EventId>,
    await_delta: MessageAwaitDelta,
) -> BoardEvent {
    BoardEvent {
        id,
        replica: who.0,
        deps,
        actor: ActorMeta::named(who.1),
        op: BoardOp::MessageAdd {
            thread_uid,
            body: body.to_owned(),
            reply_to,
            await_delta,
        },
    }
}

pub(super) fn encode_all(events: &[BoardEvent]) -> Vec<u8> {
    let mut buf = Vec::new();
    for ev in events {
        buf.extend(ev.encoded());
    }
    buf
}

pub(super) fn ans_delta(answer: AwaitAnswerKind, add: &[&str]) -> MessageAwaitDelta {
    MessageAwaitDelta {
        await_answer: Some(answer),
        await_add: add.iter().map(|s| (*s).to_owned()).collect(),
        await_clear: ClearAwaiting::Keep,
    }
}

pub(super) fn ask_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    actor: &str,
    thread_uid: EventId,
    replace: Option<&[&str]>,
    add: &[&str],
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: ActorMeta::named(actor),
        op: BoardOp::ThreadAwait {
            thread_uid,
            delta: ThreadAwaitDelta {
                await_replace: replace.map(|ks| ks.iter().map(|s| (*s).to_owned()).collect()),
                await_add: add.iter().map(|s| (*s).to_owned()).collect(),
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
    }
}

pub(super) fn checkpoint_ev(id: EventId, replica: ReplicaId, deps: Vec<EventId>) -> BoardEvent {
    checkpoint_by(id, replica, deps, "sync")
}

pub(super) fn checkpoint_by(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    actor: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: ActorMeta::named(actor),
        op: BoardOp::Checkpoint,
    }
}

pub(super) fn plain_fyi(
    id: EventId,
    who: (ReplicaId, &str),
    deps: Vec<EventId>,
    channel: &str,
    body: &str,
) -> BoardEvent {
    open_ev(id, who, deps, channel, body, "fyi", &[])
}

pub(super) fn plain_reply(
    id: EventId,
    who: (ReplicaId, &str),
    deps: Vec<EventId>,
    thread_uid: EventId,
    body: &str,
    reply_to: Option<EventId>,
) -> BoardEvent {
    msg_ev(
        id,
        who,
        deps,
        thread_uid,
        body,
        reply_to,
        MessageAwaitDelta::default(),
    )
}

pub(super) fn status_ev(
    id: EventId,
    who: (ReplicaId, &str),
    deps: Vec<EventId>,
    thread_uid: EventId,
    status: ThreadStatus,
    reason: Option<&str>,
) -> BoardEvent {
    BoardEvent {
        id,
        replica: who.0,
        deps,
        actor: ActorMeta::named(who.1),
        op: BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason: reason.map(str::to_owned),
        },
    }
}

pub(super) fn retract_ev(
    id: EventId,
    who: (ReplicaId, &str),
    deps: Vec<EventId>,
    message_uid: EventId,
    state: RetractState,
    reason: Option<&str>,
) -> BoardEvent {
    BoardEvent {
        id,
        replica: who.0,
        deps,
        actor: ActorMeta::named(who.1),
        op: BoardOp::MessageRetract {
            message_uid,
            state,
            reason: reason.map(str::to_owned),
        },
    }
}

impl BoardEvent {
    pub(super) fn encoded(&self) -> Vec<u8> {
        encode_board_event(self).unwrap()
    }
}

impl BoardJournal {
    pub(super) fn add_event(&mut self, ev: &BoardEvent, origin: &str) {
        self.add_segment(&ev.encoded(), ev.replica, origin);
    }
}
