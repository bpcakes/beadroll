use super::choice::ChoiceReport;
use super::fixtures::{
    ans_delta, ask_ev, ev_id, msg_ev, open_ev, plain_fyi, plain_reply, rep, retract_ev, status_ev,
};
use super::tests_awaiting::assert_all_orders_converge;
use super::*;
use crate::id::EventId;

fn id(n: u64) -> EventId {
    // Deliberately reverse wall time to distinguish causality from timestamp order.
    ev_id(1_700_000_000_000 - n, u128::from(n))
}

fn replay(events: &[BoardEvent]) -> BoardProjection {
    let proj = assert_all_orders_converge(events);
    assert!(proj.diagnostics().is_empty(), "{:?}", proj.diagnostics());
    oracle::assert_projection(&proj, "choice");
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
    proj
}

fn nested_question(parent: u64, ancestor: u64) -> Vec<BoardEvent> {
    let a = (rep("11111111"), "alice");
    let mut details = MessageDetails::default();
    for (key, label) in [("yes", "Release"), ("no", "Wait")] {
        details.options.push(QuestionOption {
            key: key.to_owned(),
            label: label.to_owned(),
        });
    }
    let body = details
        .append_to("Proceed with this one?".to_owned())
        .unwrap();
    vec![
        plain_fyi(id(1), a, vec![], "qa", "Review"),
        plain_reply(id(2), a, vec![id(1)], id(1), "Blue", Some(id(1))),
        plain_reply(id(3), a, vec![id(2)], id(1), "Green", Some(id(1))),
        plain_reply(
            id(4),
            a,
            vec![id(3)],
            id(1),
            "This deployment",
            Some(id(ancestor)),
        ),
        msg_ev(
            id(5),
            a,
            vec![id(4)],
            id(1),
            &body,
            Some(id(parent)),
            MessageAwaitDelta {
                await_add: vec!["bob".to_owned()],
                ..MessageAwaitDelta::default()
            },
        ),
    ]
}

fn answer(proj: &BoardProjection, n: u64) -> BoardEvent {
    let tag = &proj.actionable_for(id(1), "bob").tags[0];
    let question = proj.question_for(proj.thread(id(1)).unwrap(), tag).unwrap();
    let body = question.answer(&question.details.options[0]);
    msg_ev(
        id(n),
        (rep("11111111"), "bob"),
        vec![id(n - 1)],
        id(1),
        &body,
        Some(id(5)),
        ans_delta(AwaitAnswerKind::Explicit, &[]),
    )
}

#[test]
fn choice_tracks_the_questions_parent_and_its_ancestors_across_snapshot_replay() {
    let mut original = nested_question(4, 2);
    let response = answer(&replay(&original), 6);
    original.push(response.clone());
    let proj = replay(&original);
    let thread = proj.thread(id(1)).unwrap();
    assert!(matches!(
        proj.choices(thread)[&id(6)],
        ChoiceReport::Matched { .. }
    ));
    assert!(thread.awaiting.auto["alice"].contains_key(&id(6)));

    for mut events in [nested_question(3, 2), nested_question(4, 3)] {
        events.push(response.clone());
        let changed = replay(&events);
        let thread = changed.thread(id(1)).unwrap();
        assert_eq!(changed.choices(thread)[&id(6)], ChoiceReport::Mismatch);
        assert!(thread.awaiting.auto.is_empty());
        assert!(thread.awaiting.explicit["bob"].contains_key(&id(5)));

        events.push(answer(&changed, 7));
        let repaired = replay(&events);
        let thread = repaired.thread(id(1)).unwrap();
        assert!(thread.awaiting.auto["alice"].contains_key(&id(7)));
        assert!(!repaired.has_other_auto_request(thread, "alice", id(7)));
    }
}

#[test]
fn cyclic_parent_context_cannot_validate_a_choice_or_its_snapshot() {
    let mut events = nested_question(4, 2);
    events.push(answer(&replay(&events), 6));
    let mut proj = replay(&events);
    proj.messages.get_mut(&id(4)).unwrap().reply_to = Some(id(5));
    let thread = proj.thread(id(1)).unwrap();
    assert_eq!(proj.choices(thread)[&id(6)], ChoiceReport::Mismatch);
    assert!(BoardProjection::decode(&proj.encode()).is_err());
}

#[test]
fn quoted_choice_without_an_answer_operation_is_literal_even_when_its_digest_matches() {
    let mut events = nested_question(4, 2);
    let mut quoted = answer(&replay(&events), 6);
    let BoardOp::MessageAdd { await_delta, .. } = &mut quoted.op else {
        unreachable!()
    };
    *await_delta = MessageAwaitDelta::default();
    events.push(quoted);
    let proj = replay(&events);
    let thread = proj.thread(id(1)).unwrap();
    assert!(proj.choices(thread).is_empty());
    assert!(thread.awaiting.explicit["bob"].contains_key(&id(5)));
    assert!(thread.awaiting.auto.is_empty());
}

fn ask_bob() -> BoardEvent {
    open_ev(
        id(1),
        (rep("11111111"), "alice"),
        vec![],
        "qa",
        "Review",
        "question",
        &["bob"],
    )
}

fn clear_bob() -> BoardEvent {
    BoardEvent {
        id: id(2),
        replica: rep("11111111"),
        deps: vec![id(1)],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadAwait {
            thread_uid: id(1),
            delta: ThreadAwaitDelta {
                await_clear: ClearAwaiting::Clear,
                ..ThreadAwaitDelta::default()
            },
        },
    }
}

fn return_to_alice(events: &mut Vec<BoardEvent>) -> BoardProjection {
    let r = rep("11111111");
    let previous = events.last().unwrap().id;
    events.push(ask_ev(
        id(8),
        r,
        vec![previous],
        "alice",
        id(1),
        None,
        &["carol"],
    ));
    events.push(msg_ev(
        id(9),
        (r, "carol"),
        vec![id(8)],
        id(1),
        "Done",
        None,
        ans_delta(AwaitAnswerKind::Explicit, &[]),
    ));
    let proj = replay(events);
    let summary = proj.actionable_for(id(1), "alice");
    assert_eq!(summary.answer_kind, Some(AwaitAnswerKind::Auto));
    assert_eq!(summary.tags.len(), 1);
    assert_eq!(summary.tags[0].event_id, id(9));
    proj
}

#[test]
fn replacement_only_removes_earlier_asks_for_omitted_handles() {
    let r = rep("11111111");
    for keep in ["bob", "carol"] {
        let ask = ask_ev(
            id(2),
            r,
            vec![id(1)],
            "alice",
            id(1),
            Some(&[keep]),
            &["bob"],
        );
        let proj = replay(&[ask_bob(), ask]);
        let thread = proj.thread(id(1)).unwrap();
        assert_eq!(
            proj.has_other_explicit_request(thread, "bob", id(2)),
            keep == "bob"
        );
        assert!(proj.has_other_explicit_request(thread, "bob", id(1)));
    }
}

#[test]
fn permanent_clear_replacement_or_close_separates_a_later_answer_to_someone_else() {
    let r = rep("11111111");
    let replace = ask_ev(
        id(2),
        r,
        vec![id(1)],
        "alice",
        id(1),
        Some(&["carol"]),
        &["carol"],
    );
    let close = status_ev(
        id(2),
        (r, "alice"),
        vec![id(1)],
        id(1),
        ThreadStatus::Resolved,
        None,
    );
    for remover in [clear_bob(), replace, close] {
        let mut events = vec![
            ask_bob(),
            remover,
            status_ev(
                id(3),
                (r, "alice"),
                vec![id(2)],
                id(1),
                ThreadStatus::Open,
                None,
            ),
            ask_ev(id(4), r, vec![id(3)], "dave", id(1), None, &["bob"]),
            msg_ev(
                id(5),
                (r, "bob"),
                vec![id(4)],
                id(1),
                "For Dave",
                None,
                ans_delta(AwaitAnswerKind::Explicit, &[]),
            ),
        ];
        let proj = return_to_alice(&mut events);
        let thread = proj.thread(id(1)).unwrap();
        assert!(thread.awaiting.auto["dave"].contains_key(&id(5)));
        assert!(!proj.has_other_explicit_request(thread, "bob", id(4)));
        assert!(!proj.has_other_auto_request(thread, "alice", id(9)));
    }
}

#[test]
fn a_clear_concurrent_with_a_retracted_answer_does_not_retire_its_return() {
    let r = rep("22222222");
    let mut events = vec![
        ask_bob(),
        clear_bob(),
        msg_ev(
            id(3),
            (r, "bob"),
            vec![id(1)],
            id(1),
            "For Alice",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        retract_ev(
            id(4),
            (r, "bob"),
            vec![id(2), id(3)],
            id(3),
            RetractState::Retracted,
            None,
        ),
    ];
    let proj = return_to_alice(&mut events);
    assert!(proj.has_other_auto_request(proj.thread(id(1)).unwrap(), "alice", id(9)));
    events.push(retract_ev(
        id(10),
        (r, "bob"),
        vec![id(9)],
        id(3),
        RetractState::Active,
        None,
    ));
    let restored = replay(&events);
    assert_eq!(restored.actionable_for(id(1), "alice").tags.len(), 2);
}

#[test]
fn a_retired_answer_does_not_mask_a_restorable_return_when_a_replacement_keeps_bob() {
    let r = rep("11111111");
    let mut events = vec![
        ask_bob(),
        msg_ev(
            id(2),
            (r, "bob"),
            vec![id(1)],
            id(1),
            "First",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        ask_ev(id(3), r, vec![id(2)], "alice", id(1), Some(&["bob"]), &[]),
        ask_ev(id(4), r, vec![id(3)], "dave", id(1), None, &["bob"]),
        msg_ev(
            id(5),
            (r, "bob"),
            vec![id(4)],
            id(1),
            "Second",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
    ];
    let proj = return_to_alice(&mut events);
    assert!(proj.has_other_auto_request(proj.thread(id(1)).unwrap(), "alice", id(9)));
    events.push(retract_ev(
        id(10),
        (r, "bob"),
        vec![id(9)],
        id(2),
        RetractState::Retracted,
        None,
    ));
    let restored = replay(&events);
    let thread = restored.thread(id(1)).unwrap();
    assert!(thread.awaiting.auto["alice"].contains_key(&id(5)));
}

#[test]
fn a_message_clear_or_acknowledgment_can_be_retracted_to_restore_a_return() {
    let r = rep("11111111");
    let clear = msg_ev(
        id(2),
        (r, "alice"),
        vec![id(1)],
        id(1),
        "All clear",
        None,
        MessageAwaitDelta {
            await_clear: ClearAwaiting::Clear,
            ..MessageAwaitDelta::default()
        },
    );
    let answer = |n| {
        msg_ev(
            id(n),
            (r, "bob"),
            vec![id(n - 1)],
            id(1),
            "Reviewed",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        )
    };
    let ack = msg_ev(
        id(3),
        (r, "alice"),
        vec![id(2)],
        id(1),
        "Thanks",
        None,
        ans_delta(AwaitAnswerKind::Auto, &[]),
    );
    for (mut events, hidden_by) in [
        (vec![ask_bob(), clear, answer(3)], id(2)),
        (vec![ask_bob(), answer(2), ack], id(3)),
    ] {
        let proj = return_to_alice(&mut events);
        assert!(proj.has_other_auto_request(proj.thread(id(1)).unwrap(), "alice", id(9)));
        events.push(retract_ev(
            id(10),
            (r, "alice"),
            vec![id(9)],
            hidden_by,
            RetractState::Retracted,
            None,
        ));
        assert_eq!(replay(&events).actionable_for(id(1), "alice").tags.len(), 2);
    }
}
