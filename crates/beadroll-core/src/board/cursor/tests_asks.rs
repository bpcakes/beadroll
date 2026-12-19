use super::tests::{actor, id_at, open_ev, rep, replay_events, reply_ev, retract_ev};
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
fn joining_a_thread_reveals_a_deferred_escalation_even_if_hidden_asks_overflow() {
    for caller in [
        BoardCaller::by_handle("alice").unwrap(),
        BoardCaller::by_session("claude", "agent:session", "alice").unwrap(),
    ] {
        let mut case = ClearingReply::new(Some("urgent"));
        case.caller = caller;
        let mut cursor = BoardCursor::empty(&case.caller, 100);
        let caps = DeliveryCaps {
            max_deferred_per_thread: 0,
            ..DeliveryCaps::default()
        };
        assert_eq!(case.deliver(&mut cursor, caps), [case.thread, case.reply]);
        let mut cursor = BoardCursor::decode(&cursor.encode().unwrap()).unwrap();
        assert!(case.deliver(&mut cursor, caps).is_empty());
        case.events.push(reply_ev(
            id_at(100, 4),
            rep("aaaaaaaa"),
            vec![case.reply],
            ActorMeta {
                agent: Some("claude".to_owned()),
                thread: Some("agent:session".to_owned()),
                ..actor("alice")
            },
            case.thread,
            "following",
        ));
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

#[test]
fn a_moved_ask_stays_deferred_until_its_delivery_digest_matches() {
    let case = ClearingReply::new(None);
    let mut cursor = BoardCursor::empty(&case.caller, 100);
    case.deliver(&mut cursor, DeliveryCaps::default());
    let other = id_at(90, 4);
    let r = rep("bbbbbbbb");
    let mut moved = case.events[1].clone();
    moved.replica = r;
    moved.deps = vec![other];
    if let BoardOp::ThreadAwait { thread_uid, .. } = &mut moved.op {
        *thread_uid = other;
    }
    let fresh = replay_events(&[
        case.events[0].clone(),
        open_ev(other, r, vec![], actor("bob"), "ops", "moved"),
        moved,
    ]);
    let old = replay_events(&case.events);
    let old_digest = old.ancestry().ancestry_digest(case.ask).unwrap();
    let mut delta = BoardInboxDelta::default();
    for root in [case.thread, other] {
        let digest = fresh.ancestry().ancestry_digest(root).unwrap();
        delta
            .threads
            .entry(root)
            .or_default()
            .delivered_events
            .push((root, digest));
    }
    delta
        .threads
        .entry(case.thread)
        .or_default()
        .delivered_events
        .push((case.ask, old_digest));
    cursor.apply_delivery_delta(&fresh, &case.caller, &delta, 100);
    assert!(cursor.threads[&case.thread].deferred_unknown.is_empty());
    assert_eq!(
        cursor.threads[&other].deferred_unknown,
        BTreeSet::from([case.ask])
    );

    // A fork can also leave an exception in the old thread's retracted set.
    let digest = fresh.ancestry().ancestry_digest(case.ask).unwrap();
    cursor
        .threads
        .get_mut(&case.thread)
        .unwrap()
        .deferred_retracted
        .insert(case.ask);
    delta
        .threads
        .entry(other)
        .or_default()
        .delivered_events
        .push((case.ask, digest));
    cursor.apply_delivery_delta(&fresh, &case.caller, &delta, 100);
    assert!(cursor.threads[&other].deferred_unknown.is_empty());
    assert!(cursor.threads[&case.thread].deferred_retracted.is_empty());
}

#[test]
fn seeded_from_handle_preserves_hidden_asks_for_sibling_sessions() {
    for limit in [DEFAULT_MAX_DEFERRED_PER_THREAD, 0] {
        let mut case = ClearingReply::new(None);
        case.events[1].actor = ActorMeta {
            agent: Some("claude".to_owned()),
            thread: Some("s1".to_owned()),
            ..actor("alice")
        };
        let mut handle = BoardCursor::empty(&case.caller, 100);
        let caps = DeliveryCaps {
            max_deferred_per_thread: limit,
            ..DeliveryCaps::default()
        };
        assert_eq!(case.deliver(&mut handle, caps), [case.thread, case.reply]);
        assert!(case.deliver(&mut handle, caps).is_empty());
        assert!(handle.threads[&case.thread].deferred_unknown.len() <= limit);

        let sibling = BoardCaller::by_session("claude", "s2", "alice").unwrap();
        let mut session = BoardCursor::seeded_from_handle(&handle, &sibling, 100);
        case.set_reply_state(RetractState::Retracted);
        assert!(!case.deliver(&mut handle, caps).contains(&case.ask));
        assert!(handle.threads[&case.thread].deferred_unknown.is_empty());
        case.caller = sibling;
        let delivered = case.deliver(&mut session, caps);
        if limit == 0 {
            assert!(delivered.contains(&case.ask));
        } else {
            assert_eq!(delivered, [case.ask]);
        }
        assert!(case.deliver(&mut session, caps).is_empty());
    }
}
