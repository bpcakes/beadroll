use super::tests::{actor, id_at, open_ev, rep, replay_events, retract_ev};
use super::*;
use crate::board::event::{
    BoardEvent, BoardOp, ClearAwaiting, MessageAwaitDelta, RetractState, ThreadAwaitDelta,
};

struct ClearingReply {
    caller: BoardCaller,
    thread: EventId,
    ask: EventId,
    reply: EventId,
    events: Vec<BoardEvent>,
}

impl ClearingReply {
    fn new(kind: Option<&str>) -> Self {
        let r = rep("aaaaaaaa");
        let [thread, ask, reply] = [1, 2, 3].map(|n| id_at(100, n));
        let events = vec![
            open_ev(thread, r, vec![], actor("bob"), "dev", "request"),
            BoardEvent {
                id: ask,
                replica: r,
                deps: vec![thread],
                actor: actor("bob"),
                op: BoardOp::ThreadAwait {
                    thread_uid: thread,
                    delta: ThreadAwaitDelta {
                        await_replace: Some(Vec::new()),
                        await_add: vec!["alice".to_owned()],
                        kind: kind.map(str::to_owned),
                        ..ThreadAwaitDelta::default()
                    },
                },
            },
            BoardEvent {
                id: reply,
                replica: r,
                deps: vec![ask],
                actor: actor("bob"),
                op: BoardOp::MessageAdd {
                    thread_uid: thread,
                    reply_to: None,
                    body: "done".to_owned(),
                    await_delta: MessageAwaitDelta {
                        await_clear: ClearAwaiting::Clear,
                        ..MessageAwaitDelta::default()
                    },
                },
            },
        ];
        Self {
            caller: BoardCaller::by_handle("alice").unwrap(),
            thread,
            ask,
            reply,
            events,
        }
    }

    fn set_reply_state(&mut self, state: RetractState) {
        let last = self.events.last().unwrap();
        self.events.push(retract_ev(
            id_at(100, self.events.len() as u16 + 1),
            last.replica,
            vec![last.id],
            actor("bob"),
            self.reply,
            state,
        ));
    }

    fn deliver(&self, cursor: &mut BoardCursor, caps: DeliveryCaps) -> Vec<EventId> {
        let projection = replay_events(&self.events);
        let plan = plan_board_inbox(
            "main",
            &projection,
            cursor,
            &self.caller,
            None,
            InboxOptions::default(),
        );
        cursor.apply_delivery_delta_with_caps(
            &projection,
            &self.caller,
            &plan.deltas["main"],
            100,
            caps,
        );
        plan.items.into_iter().map(|item| item.event_id).collect()
    }
}

#[test]
fn retracting_a_clearing_reply_resurfaces_only_an_undelivered_ask_once() {
    let mut case = ClearingReply::new(None);
    let mut cursor = BoardCursor::empty(&case.caller, 100);
    let caps = DeliveryCaps::default();
    assert_eq!(case.deliver(&mut cursor, caps), [case.thread, case.reply]);
    let mut cursor = BoardCursor::decode(&cursor.encode().unwrap()).unwrap();
    assert!(case.deliver(&mut cursor, caps).is_empty());
    case.set_reply_state(RetractState::Retracted);
    assert_eq!(case.deliver(&mut cursor, caps), [case.ask]);
    case.set_reply_state(RetractState::Active);
    assert!(case.deliver(&mut cursor, caps).is_empty());
    case.set_reply_state(RetractState::Retracted);
    assert!(case.deliver(&mut cursor, caps).is_empty());
}

#[test]
fn hidden_ask_overflow_keeps_the_cursor_quiet_until_the_reply_is_retracted() {
    for kind in [None, Some("urgent")] {
        let mut case = ClearingReply::new(kind);
        let mut cursor = BoardCursor::empty(&case.caller, 100);
        let caps = DeliveryCaps {
            max_deferred_per_thread: 0,
            ..DeliveryCaps::default()
        };
        assert_eq!(case.deliver(&mut cursor, caps), [case.thread, case.reply]);
        assert!(cursor.threads[&case.thread].deferred_unknown.is_empty());
        assert!(case.deliver(&mut cursor, caps).is_empty());
        case.set_reply_state(RetractState::Retracted);
        assert!(case.deliver(&mut cursor, caps).contains(&case.ask));
        assert!(case.deliver(&mut cursor, caps).is_empty());
    }
}

#[test]
fn permanent_clear_releases_the_deferred_standalone_ask() {
    let mut case = ClearingReply::new(None);
    let mut cursor = BoardCursor::empty(&case.caller, 100);
    let caps = DeliveryCaps::default();
    case.deliver(&mut cursor, caps);
    assert!(
        cursor.threads[&case.thread]
            .deferred_unknown
            .contains(&case.ask)
    );
    case.events.push(BoardEvent {
        id: id_at(100, 4),
        replica: rep("aaaaaaaa"),
        deps: vec![case.reply],
        actor: actor("bob"),
        op: BoardOp::ThreadAwait {
            thread_uid: case.thread,
            delta: ThreadAwaitDelta {
                await_clear: ClearAwaiting::Clear,
                ..ThreadAwaitDelta::default()
            },
        },
    });
    assert!(case.deliver(&mut cursor, caps).is_empty());
    assert!(cursor.threads[&case.thread].deferred_unknown.is_empty());
    case.set_reply_state(RetractState::Retracted);
    assert!(case.deliver(&mut cursor, caps).is_empty());
}

#[test]
fn an_ask_delivered_before_the_clearing_reply_stays_read() {
    let mut case = ClearingReply::new(None);
    let mut cursor = BoardCursor::empty(&case.caller, 100);
    let caps = DeliveryCaps::default();
    let clearing_reply = case.events.pop().unwrap();
    assert_eq!(case.deliver(&mut cursor, caps), [case.thread, case.ask]);
    case.events.push(clearing_reply);
    assert_eq!(case.deliver(&mut cursor, caps), [case.reply]);
    assert!(cursor.threads[&case.thread].deferred_unknown.is_empty());
    case.set_reply_state(RetractState::Retracted);
    assert!(case.deliver(&mut cursor, caps).is_empty());
}
