use super::fixtures::{
    checkpoint_by, checkpoint_ev, encode_all, ev_id, msg_ev, open_ev, plain_fyi, plain_reply, rep,
    retract_ev, status_ev,
};
use super::*;
use crate::id::EventId;
use crate::state::IdMap;

fn build_complex_snapshot_projection()
-> (BoardProjection, EventId, EventId, EventId, EventId, EventId) {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let (t1, m1, m2, st1, st2, cp, ret, missing_parent, pending_ev) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_150, 3),
        ev_id(1_700_000_000_200, 4),
        ev_id(1_700_000_000_250, 5),
        ev_id(1_700_000_000_300, 6),
        ev_id(1_700_000_000_350, 7),
        ev_id(1_700_000_000_000, 999),
        ev_id(1_700_000_000_400, 8),
    );
    let ans = MessageAwaitDelta {
        await_answer: Some(AwaitAnswerKind::Explicit),
        await_add: vec![],
        await_clear: ClearAwaiting::Keep,
    };
    let mut open = open_ev(
        t1,
        (r1, "orch-alpha"),
        vec![],
        "alpha/decisions",
        "Need @georg and @anna",
        "approval",
        &["anna", "georg"],
    );
    open.actor.agent = Some("claude".to_owned());
    open.actor.thread = Some("sess-1".to_owned());
    open.actor.project = Some("alpha".to_owned());
    let mut seg1 = encode_all(&[
        open,
        msg_ev(
            m1,
            (r1, "anna"),
            vec![t1],
            t1,
            "Approved by Anna",
            Some(t1),
            ans.clone(),
        ),
        status_ev(
            st1,
            (r1, "anna"),
            vec![m1],
            t1,
            ThreadStatus::Open,
            Some("open"),
        ),
        checkpoint_by(cp, r1, vec![st1], "orch-alpha"),
        retract_ev(
            ret,
            (r1, "anna"),
            vec![cp],
            m1,
            RetractState::Retracted,
            Some("typo"),
        ),
    ]);
    seg1.extend_from_slice(b"not-valid-json\n");
    let seg2 = encode_all(&[
        msg_ev(
            m2,
            (r2, "georg"),
            vec![t1],
            t1,
            "Approved by Georg",
            None,
            ans,
        ),
        status_ev(
            st2,
            (r2, "georg"),
            vec![m2],
            t1,
            ThreadStatus::Resolved,
            None,
        ),
        checkpoint_by(pending_ev, r2, vec![missing_parent], "georg"),
    ]);
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg1, r1, "r1/000001.jsonl");
    journal.add_segment(&seg2, r2, "r2/000001.jsonl");
    (journal.replay(), t1, m1, m2, cp, pending_ev)
}

#[test]
fn snapshot_round_trip_preserves_full_projection_and_rejects_corruption() {
    let (proj, t1, m1, _, _, pending_ev) = build_complex_snapshot_projection();
    let encoded = proj.encode();
    let decoded = BoardProjection::decode(&encoded).unwrap();
    assert_eq!(decoded, proj);
    assert_eq!(decoded.pending(), &[pending_ev]);
    assert_eq!(decoded.thread(t1).unwrap().status_heads.len(), 2);
    assert!(decoded.thread(t1).unwrap().had_branch);
    assert!(decoded.message(m1).unwrap().is_retracted());
    assert_eq!(decoded.message(m1).unwrap().visible_body(), None);
    assert!(decoded.message(m1).unwrap().visible_mentions().is_empty());

    let mut bad_magic = encoded.clone();
    bad_magic[0] ^= 0xff;
    assert!(BoardProjection::decode(&bad_magic).is_err());

    let mut bad_ver = encoded.clone();
    bad_ver[4] ^= 1;
    assert!(BoardProjection::decode(&bad_ver).is_err());

    let mut bad_body = encoded.clone();
    *bad_body.last_mut().unwrap() ^= 1;
    assert!(BoardProjection::decode(&bad_body).is_err());

    assert!(BoardProjection::decode(&encoded[..encoded.len() - 1]).is_err());
    let mut trailing = encoded;
    trailing.push(0);
    assert!(BoardProjection::decode(&trailing).is_err());
}

#[test]
fn snapshot_rejects_retraction_history_inconsistent_with_causality_roles_or_heads() {
    let (projection, root, reply, other, checkpoint, _) = build_complex_snapshot_projection();
    let reject = |change: fn(&mut Vec<MessageRetraction>)| {
        let mut bad = projection.clone();
        change(&mut bad.threads.get_mut(&root).unwrap().retractions);
        assert!(BoardProjection::decode(&bad.encode()).is_err());
    };
    reject(Vec::clear);
    reject(|ops| ops.push(ops[0]));
    reject(|ops| ops[0].state = RetractState::Active);
    for (event_id, message_uid) in [(reply, root), (checkpoint, reply), (other, reply)] {
        let mut bad = projection.clone();
        let ops = &mut bad.threads.get_mut(&root).unwrap().retractions;
        ops.insert(
            0,
            MessageRetraction {
                event_id,
                message_uid,
                state: RetractState::Retracted,
            },
        );
        assert!(BoardProjection::decode(&bad.encode()).is_err());
    }
}

#[test]
fn snapshot_rejects_tampered_valid_checksum_ancestry_clocks_frontier_and_digest() {
    let (proj, t1, _, _, _, _) = build_complex_snapshot_projection();

    // 1. Tampered clock position in arena (with valid recomputed checksum).
    let mut bad_clock = proj.clone();
    assert!(!bad_clock.ancestry.positions.is_empty());
    bad_clock.ancestry.positions[0] += 1;
    assert!(BoardProjection::decode(&bad_clock.encode()).is_err());

    // 2. Tampered placed_frontier (omitting a real frontier head).
    let mut bad_frontier = proj.clone();
    bad_frontier.ancestry.placed_frontier.pop();
    assert!(BoardProjection::decode(&bad_frontier.encode()).is_err());

    // 3. Tampered history_digest.
    let mut bad_digest = proj.clone();
    let mut bytes = bad_digest.history_digest.into_bytes();
    bytes[0] ^= 0x01;
    bad_digest.history_digest = Digest128::from_bytes(bytes);
    assert!(BoardProjection::decode(&bad_digest.encode()).is_err());

    // 4. Empty chain_breaks entry.
    let mut bad_breaks = proj.clone();
    bad_breaks.chain_breaks.insert(rep("11111111"), Vec::new());
    assert!(BoardProjection::decode(&bad_breaks.encode()).is_err());

    // 5. Chain length mismatch (extra unused chain count).
    let mut bad_chains = proj.clone();
    bad_chains.ancestry.chain_lengths.push(1);
    assert!(BoardProjection::decode(&bad_chains.encode()).is_err());

    // 6. Forged event chain pos breaking causality on a linear chain.
    let mut bad_pos = proj;
    bad_pos.ancestry.events.get_mut(&t1).unwrap().pos = 1;
    assert!(BoardProjection::decode(&bad_pos.encode()).is_err());
}

#[test]
fn snapshot_rejects_tampered_valid_checksum_state_awaiting_registers_and_causality() {
    let (proj, t1, m1, m2, cp, _) = build_complex_snapshot_projection();

    let mut bad_kind = proj.clone();
    bad_kind.threads.get_mut(&t1).unwrap().opening_kind = "fyi".to_owned();
    assert!(BoardProjection::decode(&bad_kind.encode()).is_err());

    // 1. Awaiting map disagrees with await_ops (forged "eve" request).
    let mut bad_await = proj.clone();
    let forged = AwaitTag {
        by: "orch-alpha".to_owned(),
        at_ms: 1_700_000_000_000,
        origin_msg: Some(t1),
    };
    bad_await
        .threads
        .get_mut(&t1)
        .unwrap()
        .awaiting
        .explicit
        .insert("eve".to_owned(), IdMap::of(t1, forged));
    assert!(BoardProjection::decode(&bad_await.encode()).is_err());

    // 2. Register head pointing to a Checkpoint instead of an Applied event.
    let mut bad_head_kind = proj.clone();
    bad_head_kind
        .threads
        .get_mut(&t1)
        .unwrap()
        .status_heads
        .insert(
            cp,
            StatusHead {
                status: ThreadStatus::Open,
                reason: None,
                by: "orch-alpha".to_owned(),
                at_ms: cp.millis(),
            },
        );
    assert!(BoardProjection::decode(&bad_head_kind.encode()).is_err());

    // 3. Non-maximal register heads (t1 is causally reached by st1/st2).
    let mut non_maximal = proj.clone();
    non_maximal
        .threads
        .get_mut(&t1)
        .unwrap()
        .status_heads
        .insert(
            t1,
            StatusHead {
                status: ThreadStatus::Open,
                reason: None,
                by: "orch-alpha".to_owned(),
                at_ms: t1.millis(),
            },
        );
    assert!(BoardProjection::decode(&non_maximal.encode()).is_err());

    // 4. reply_to pointing to a causally concurrent message (m2 does not reach m1).
    let mut bad_reply_to = proj.clone();
    bad_reply_to.messages.get_mut(&m2).unwrap().reply_to = Some(m1);
    assert!(BoardProjection::decode(&bad_reply_to.encode()).is_err());

    // 5. Invalid channel grammar, invalid actor handle, and empty message body.
    let mut bad_channel = proj.clone();
    bad_channel.threads.get_mut(&t1).unwrap().channel = "#bad".to_owned();
    assert!(BoardProjection::decode(&bad_channel.encode()).is_err());

    let mut bad_actor = proj.clone();
    bad_actor.messages.get_mut(&m1).unwrap().actor.name = "all".to_owned();
    assert!(BoardProjection::decode(&bad_actor.encode()).is_err());

    let mut empty_body = proj.clone();
    empty_body.messages.get_mut(&m1).unwrap().body.clear();
    assert!(BoardProjection::decode(&empty_body.encode()).is_err());

    // 6. Tampered branched message_order (swapping m1 and m2).
    let mut bad_order = proj;
    bad_order
        .threads
        .get_mut(&t1)
        .unwrap()
        .message_order
        .swap(1, 2);
    assert!(BoardProjection::decode(&bad_order.encode()).is_err());
}

#[test]
fn snapshot_rejects_forged_mentions_timestamps_actor_fields_and_missing_replica_last() {
    let (proj, t1, m1, _, _, _) = build_complex_snapshot_projection();

    let mut bad_mentions = proj.clone();
    bad_mentions.messages.get_mut(&t1).unwrap().mentions.clear();
    assert!(BoardProjection::decode(&bad_mentions.encode()).is_err());

    let mut bad_at_ms = proj.clone();
    bad_at_ms.messages.get_mut(&m1).unwrap().at_ms = 0;
    assert!(BoardProjection::decode(&bad_at_ms.encode()).is_err());

    let mut bad_actor_field = proj.clone();
    bad_actor_field.messages.get_mut(&t1).unwrap().actor.agent = Some(String::new());
    assert!(BoardProjection::decode(&bad_actor_field.encode()).is_err());

    let mut missing_rep_last = proj;
    missing_rep_last.replica_last.remove(&rep("11111111"));
    assert!(BoardProjection::decode(&missing_rep_last.encode()).is_err());
}

#[test]
fn snapshot_rejects_op_role_aliasing_and_unsorted_duplicate_handles() {
    let r = rep("11111111");
    let (t1, m1, ask1) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_200, 3),
    );
    let seg = encode_all(&[
        open_ev(
            t1,
            (r, "q"),
            vec![],
            "general",
            "root",
            "approval",
            &["anna"],
        ),
        plain_reply(m1, (r, "anna"), vec![t1], t1, "ordinary reply", None),
        BoardEvent {
            id: ask1,
            replica: r,
            deps: vec![m1],
            actor: ActorMeta::named("q"),
            op: BoardOp::ThreadAwait {
                thread_uid: t1,
                delta: ThreadAwaitDelta {
                    await_replace: Some(vec!["anna".to_owned()]),
                    await_add: vec![],
                    await_clear: ClearAwaiting::Keep,
                    kind: None,
                },
            },
        },
    ]);
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);

    // 1. Reply m1 forged as a retraction head on root t1.
    let mut alias_retract = proj.clone();
    alias_retract
        .messages
        .get_mut(&t1)
        .unwrap()
        .retract_heads
        .insert(
            m1,
            RetractHead {
                state: RetractState::Retracted,
                reason: None,
                by: "anna".to_owned(),
                at_ms: m1.millis(),
            },
        );
    assert!(BoardProjection::decode(&alias_retract.encode()).is_err());

    // 2. Reply m1 forged as a ThreadClose op in await_ops.
    let mut alias_close = proj.clone();
    alias_close.threads.get_mut(&t1).unwrap().await_ops.insert(
        1,
        AwaitOpRecord {
            event_id: m1,
            actor: ActorMeta::named("anna"),
            at_ms: m1.millis(),
            kind: AwaitOpKind::ThreadClose,
        },
    );
    alias_close.threads.get_mut(&t1).unwrap().awaiting = ThreadAwaiting::default();
    assert!(BoardProjection::decode(&alias_close.encode()).is_err());

    // 3. Duplicate handle in await_replace.
    let mut dup_keep = proj;
    if let AwaitOpKind::ThreadAwait { await_replace, .. } =
        &mut dup_keep.threads.get_mut(&t1).unwrap().await_ops[1].kind
    {
        *await_replace = Some(vec!["anna".to_owned(), "anna".to_owned()]);
    }
    assert!(BoardProjection::decode(&dup_keep.encode()).is_err());
}

#[test]
fn snapshot_rejects_contradictory_register_values_and_stale_unbroken_replica_last() {
    let r = rep("11111111");
    let (t1, st_close, k_change, ck_after) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_200, 3),
        ev_id(1_700_000_000_300, 4),
    );
    let seg = encode_all(&[
        plain_fyi(t1, (r, "georg"), vec![], "general", "root"),
        status_ev(
            st_close,
            (r, "georg"),
            vec![t1],
            t1,
            ThreadStatus::Resolved,
            Some("done"),
        ),
        BoardEvent {
            id: k_change,
            replica: r,
            deps: vec![st_close],
            actor: ActorMeta::named("anna"),
            op: BoardOp::ThreadAwait {
                thread_uid: t1,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec![],
                    await_clear: ClearAwaiting::Keep,
                    kind: Some("blocker".to_owned()),
                },
            },
        },
        checkpoint_ev(ck_after, r, vec![k_change]),
    ]);
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);

    // 1. Open status head sharing ID with a ThreadClose op.
    let mut open_close_conflict = proj.clone();
    open_close_conflict
        .threads
        .get_mut(&t1)
        .unwrap()
        .status_heads = IdMap::of(
        st_close,
        StatusHead {
            status: ThreadStatus::Open,
            reason: None,
            by: "georg".to_owned(),
            at_ms: st_close.millis(),
        },
    );
    assert!(BoardProjection::decode(&open_close_conflict.encode()).is_err());

    // 2. Kind head disagreeing with its ThreadAwait op's kind string.
    let mut bad_kind = proj.clone();
    bad_kind.threads.get_mut(&t1).unwrap().kind_heads = IdMap::of(
        k_change,
        KindHead {
            kind: "changed".to_owned(),
            by: "anna".to_owned(),
            at_ms: k_change.millis(),
        },
    );
    assert!(BoardProjection::decode(&bad_kind.encode()).is_err());

    // 3. Stale replica_last on an unbroken replica.
    let mut stale_tip = proj;
    stale_tip.replica_last.insert(r, t1);
    assert!(BoardProjection::decode(&stale_tip.encode()).is_err());

    // 4. Root status head mutated from Open to Resolved with no ThreadClose op.
    let mut open_only = BoardJournal::new();
    open_only.add_event(
        &plain_fyi(t1, (r, "georg"), vec![], "general", "root"),
        "seg",
    );
    let mut bad_root_status = open_only.replay();
    bad_root_status.threads.get_mut(&t1).unwrap().status_heads = IdMap::of(
        t1,
        StatusHead {
            status: ThreadStatus::Resolved,
            reason: None,
            by: "georg".to_owned(),
            at_ms: t1.millis(),
        },
    );
    assert!(BoardProjection::decode(&bad_root_status.encode()).is_err());
}
