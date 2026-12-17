use super::tests::{
    DAY_MS, HOUR_MS, actor, encode, id_at, open_ev, rep, replay_events, reply_ev, retract_ev,
};
use super::*;
use crate::board::event::{
    ActorMeta, BoardEvent, BoardOp, ClearAwaiting, MessageAwaitDelta, RetractState,
};
use crate::board::journal::BoardJournal;
use crate::board::state::BoardProjection;
use crate::id::EventId;

fn ids_of(plan: &InboxPlan) -> Vec<EventId> {
    plan.items.iter().map(|item| item.event_id).collect()
}

#[test]
fn unseen_retract_undo_delivers_once_without_double_delivery() {
    let r = rep("aaaaaaaa");
    let now_ms = 30 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let t1 = id_at(now_ms - 5 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 4 * HOUR_MS, 2);
    let ret1 = id_at(now_ms - 3 * HOUR_MS, 3);
    let undo1 = id_at(now_ms - 2 * HOUR_MS, 4);

    let while_retracted = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "secret"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
    ]);
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let p1 = plan_board_inbox(
        "main",
        &while_retracted,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p1), vec![t1]);
    cursor.apply_delivery_delta(&while_retracted, &georg, &p1.deltas["main"], now_ms);
    assert!(cursor.threads[&t1].deferred_retracted.is_empty());

    let after_undo = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "secret"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        retract_ev(undo1, r, vec![ret1], actor("bob"), m1, RetractState::Active),
    ]);
    let p2 = plan_board_inbox(
        "main",
        &after_undo,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p2), vec![m1]);
    cursor.apply_delivery_delta(&after_undo, &georg, &p2.deltas["main"], now_ms);
    assert!(
        plan_board_inbox(
            "main",
            &after_undo,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );
}

#[test]
fn read_past_retracted_message_delivers_once_on_undo_via_deferred_retracted() {
    let r = rep("aaaaaaaa");
    let now_ms = 30 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let t1 = id_at(now_ms - 5 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 4 * HOUR_MS, 2);
    let ret1 = id_at(now_ms - 3 * HOUR_MS, 3);
    let m2 = id_at(now_ms - 2 * HOUR_MS - 1_000, 5);
    let undo1 = id_at(now_ms - 2 * HOUR_MS, 4);

    let passed_over = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "hidden"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        reply_ev(m2, r, vec![ret1], actor("carol"), t1, "after hidden"),
    ]);
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let p1 = plan_board_inbox(
        "main",
        &passed_over,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p1), vec![t1, m2]);
    cursor.apply_delivery_delta(&passed_over, &georg, &p1.deltas["main"], now_ms);
    assert!(cursor.threads[&t1].deferred_retracted.contains(&m1));

    let undone = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "hidden"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        reply_ev(m2, r, vec![ret1], actor("carol"), t1, "after hidden"),
        retract_ev(undo1, r, vec![m2], actor("bob"), m1, RetractState::Active),
    ]);
    let p2 = plan_board_inbox(
        "main",
        &undone,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p2), vec![m1]);
    cursor.apply_delivery_delta(&undone, &georg, &p2.deltas["main"], now_ms);
    assert!(cursor.threads[&t1].deferred_retracted.is_empty());
    assert!(
        plan_board_inbox(
            "main",
            &undone,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );
}

struct UpgradeFixture {
    t1: EventId,
    flaw_thread: EventId,
    flaw_msg: EventId,
    flaw_unassigned: EventId,
    m2: EventId,
    pre_proj: BoardProjection,
    upgraded_proj: BoardProjection,
}

fn build_upgrade_fixture(now_ms: u64) -> UpgradeFixture {
    let r = rep("aaaaaaaa");
    let t1 = id_at(now_ms - 5 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 4 * HOUR_MS, 2);
    let flaw_thread = id_at(now_ms - 3 * HOUR_MS, 3);
    let flaw_msg = id_at(now_ms - 3 * HOUR_MS + 1_000, 4);
    let flaw_unassigned = id_at(now_ms - 3 * HOUR_MS + 2_000, 5);
    let m2 = id_at(now_ms - 2 * HOUR_MS, 6);

    let mut pre = BoardJournal::new();
    for ev in [
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "first reply"),
    ] {
        pre.add_segment(&encode(&ev), r, "seg");
    }
    for (id, dep, target) in [
        (flaw_thread, m1, format!("\"{t1}\"")),
        (flaw_msg, flaw_thread, format!("\"{m1}\"")),
        (flaw_unassigned, flaw_msg, "null".to_owned()),
    ] {
        let raw = format!(
            "{{\"v\":2,\"id\":\"{id}\",\"replica\":\"{r}\",\"deps\":[\"{dep}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":{target},\"data\":{{}}}}\n"
        );
        pre.add_segment(raw.as_bytes(), r, "seg");
    }
    pre.add_segment(
        &encode(&reply_ev(
            m2,
            r,
            vec![flaw_unassigned],
            actor("carol"),
            t1,
            "after flaws",
        )),
        r,
        "seg",
    );

    let upgraded_proj = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "first reply"),
        reply_ev(flaw_thread, r, vec![m1], actor("bob"), t1, "upgraded 1"),
        reply_ev(
            flaw_msg,
            r,
            vec![flaw_thread],
            actor("bob"),
            t1,
            "upgraded 2",
        ),
        reply_ev(
            flaw_unassigned,
            r,
            vec![flaw_msg],
            actor("bob"),
            t1,
            "upgraded 3",
        ),
        BoardEvent {
            id: m2,
            replica: r,
            deps: vec![flaw_unassigned],
            actor: actor("carol"),
            op: BoardOp::MessageAdd {
                thread_uid: t1,
                body: "after flaws".to_owned(),
                reply_to: None,
                await_delta: MessageAwaitDelta {
                    await_answer: None,
                    await_add: Vec::new(),
                    await_clear: ClearAwaiting::Keep,
                },
            },
        },
    ]);

    UpgradeFixture {
        t1,
        flaw_thread,
        flaw_msg,
        flaw_unassigned,
        m2,
        pre_proj: pre.replay(),
        upgraded_proj,
    }
}

#[test]
fn deferred_unknown_and_unassigned_unknown_deliver_once_after_upgrade() {
    let now_ms = 40 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let fx = build_upgrade_fixture(now_ms);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let p1 = plan_board_inbox(
        "main",
        &fx.pre_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    cursor.apply_delivery_delta(&fx.pre_proj, &georg, &p1.deltas["main"], now_ms);
    assert!(
        cursor.threads[&fx.t1]
            .deferred_unknown
            .contains(&fx.flaw_thread)
    );
    assert!(
        cursor.threads[&fx.t1]
            .deferred_unknown
            .contains(&fx.flaw_msg)
    );
    assert!(cursor.unassigned_unknown.contains(&fx.flaw_unassigned));

    // Preserve matching head digest across simulated upgrade so delivery relies strictly on
    // deferred_unknown + unassigned_unknown rather than digest invalidation.
    cursor.threads.get_mut(&fx.t1).unwrap().heads =
        vec![HeadRef::from_ancestry(fx.upgraded_proj.ancestry(), fx.m2).unwrap()];

    let p2 = plan_board_inbox(
        "main",
        &fx.upgraded_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(
        ids_of(&p2),
        vec![fx.flaw_thread, fx.flaw_msg, fx.flaw_unassigned]
    );

    cursor.apply_delivery_delta(&fx.upgraded_proj, &georg, &p2.deltas["main"], now_ms);
    assert!(cursor.unassigned_unknown.is_empty());
    assert!(cursor.threads[&fx.t1].deferred_unknown.is_empty());
    assert!(
        plan_board_inbox(
            "main",
            &fx.upgraded_proj,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );
}

#[test]
fn concurrent_undo_between_plan_and_commit_delivers_message_without_loss() {
    let r = rep("aaaaaaaa");
    let now_ms = 35 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let t1 = id_at(now_ms - 5 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 4 * HOUR_MS, 2);
    let ret1 = id_at(now_ms - 3 * HOUR_MS, 3);
    let m2 = id_at(now_ms - 2 * HOUR_MS, 4);
    let undo1 = id_at(now_ms - HOUR_MS, 5);

    let at_plan = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "temporarily hidden"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        reply_ev(m2, r, vec![ret1], actor("carol"), t1, "after hidden"),
    ]);
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_board_inbox(
        "main",
        &at_plan,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&plan), vec![t1, m2]);

    // Between plan and commit, m1 is restored (undo1 comes after m2 so m2's digest is unchanged).
    let at_commit = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "temporarily hidden"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        reply_ev(m2, r, vec![ret1], actor("carol"), t1, "after hidden"),
        retract_ev(undo1, r, vec![m2], actor("bob"), m1, RetractState::Active),
    ]);
    cursor.apply_delivery_delta(&at_commit, &georg, &plan.deltas["main"], now_ms);
    assert!(cursor.threads[&t1].deferred_retracted.contains(&m1));

    let follow_up = plan_board_inbox(
        "main",
        &at_commit,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&follow_up), vec![m1]);
    cursor.apply_delivery_delta(&at_commit, &georg, &follow_up.deltas["main"], now_ms);
    assert!(cursor.threads[&t1].deferred_retracted.is_empty());
    assert!(
        plan_board_inbox(
            "main",
            &at_commit,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );
}

#[test]
fn seeded_from_handle_preserves_retracted_sibling_messages_and_overflow_digests() {
    let r = rep("aaaaaaaa");
    let now_ms = 65 * DAY_MS;
    let handle = BoardCaller::by_handle("claude-beadroll").unwrap();
    let sess_b = BoardCaller::by_session("claude", "s2", "claude-beadroll").unwrap();
    let sibling_actor = ActorMeta {
        name: "claude-beadroll".to_owned(),
        agent: Some("claude".to_owned()),
        thread: Some("s1".to_owned()),
        project: Some("beadroll".to_owned()),
    };
    let tr = id_at(now_ms - 2 * HOUR_MS, 50);
    let sr = id_at(now_ms - HOUR_MS, 51);
    let sret = id_at(now_ms - HOUR_MS + 10, 52);
    let snext = id_at(now_ms - 30 * 60 * 1_000, 53);
    let sundo = id_at(now_ms - 10 * 60 * 1_000, 54);
    let base_evs = vec![
        open_ev(tr, r, vec![], actor("alice"), "dev", "root"),
        reply_ev(sr, r, vec![tr], sibling_actor, tr, "sibling secret"),
        retract_ev(
            sret,
            r,
            vec![sr],
            actor("alice"),
            sr,
            RetractState::Retracted,
        ),
        reply_ev(snext, r, vec![sret], actor("bob"), tr, "after"),
    ];
    let sproj = replay_events(&base_evs);

    // 1. Default caps: handle cursor records sibling's retracted message in deferred_retracted,
    // so session s2 seeded from handle receives sr when undone (while handle still skips it).
    let mut hcur_norm = BoardCursor::empty(&handle, now_ms);
    let hp_norm = plan_board_inbox(
        "main",
        &sproj,
        &hcur_norm,
        &handle,
        None,
        InboxOptions::default(),
    );
    hcur_norm.apply_delivery_delta(&sproj, &handle, &hp_norm.deltas["main"], now_ms);
    assert!(hcur_norm.threads[&tr].deferred_retracted.contains(&sr));

    let scur_norm = BoardCursor::seeded_from_handle(&hcur_norm, &sess_b, now_ms);
    let mut undone_evs = base_evs;
    undone_evs.push(retract_ev(
        sundo,
        r,
        vec![snext],
        actor("alice"),
        sr,
        RetractState::Active,
    ));
    let undone_proj = replay_events(&undone_evs);
    let s_plan = plan_board_inbox(
        "main",
        &undone_proj,
        &scur_norm,
        &sess_b,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&s_plan), vec![sr]);
    assert!(
        plan_board_inbox(
            "main",
            &undone_proj,
            &hcur_norm,
            &handle,
            None,
            InboxOptions::default(),
        )
        .items
        .is_empty()
    );

    // 2. Overflow caps (cap 0): handle sets retracted_overflow_digest (non-vacuous!), and session
    // seeded from handle validates cleanly without spurious invalidation before undo.
    let mut hcur = BoardCursor::empty(&handle, now_ms);
    let hp = plan_board_inbox(
        "main",
        &sproj,
        &hcur,
        &handle,
        None,
        InboxOptions::default(),
    );
    hcur.apply_delivery_delta_with_caps(
        &sproj,
        &handle,
        &hp.deltas["main"],
        now_ms,
        DeliveryCaps {
            max_deferred_per_thread: 0,
            max_unassigned_unknown: 0,
        },
    );
    assert!(hcur.threads[&tr].retracted_overflow_digest.is_some());
    let scur = BoardCursor::seeded_from_handle(&hcur, &sess_b, now_ms);
    let cov = ValidatedCoverage::validate_with_projection(&scur, &sproj);
    assert!(cov.retracted_overflow_invalidated.is_empty());
}
