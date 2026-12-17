use super::*;
use crate::id::{EventId, ReplicaId};
use crate::time::MAX_MILLIS;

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

#[test]
fn frozen_b36_short_id_vector_matches_contract() {
    let frozen = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let digest = short_id_digest(frozen);
    assert!(digest.starts_with("kqyl96fw"), "digest was {digest}");
    assert!(digest.len() >= 50);

    let r = rep("a1b2c3d4");
    let reply_uid = ev_id(0x0195_0000_0002, 2);
    let mut seg = encode_board_event(&open_ev(
        frozen,
        (r, "orch-alpha"),
        vec![],
        "alpha/decisions",
        "Ship?",
        "approval",
        &["georg"],
    ))
    .unwrap();
    seg.extend_from_slice(
        &encode_board_event(&msg_ev(
            reply_uid,
            (r, "georg"),
            vec![frozen],
            frozen,
            "Yes",
            Some(frozen),
            MessageAwaitDelta::default(),
        ))
        .unwrap(),
    );
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "events/a1b2c3d4/000001.jsonl");
    let proj = journal.replay();

    assert_eq!(
        proj.thread_short_id("msg", frozen).as_deref(),
        Some("msg-kqyl96f")
    );
    assert_eq!(
        proj.message_short_id("msg", frozen).as_deref(),
        Some("msg-kqyl96f")
    );
    let reply_short = proj.reply_short_id(reply_uid).unwrap();
    assert!(reply_short.starts_with("m-"));
    assert_eq!(reply_short.len(), 2 + REPLY_SHORT_ID_MIN_LEN);
    assert_eq!(proj.resolve_thread_id("msg", "msg-kqyl96f"), Ok(frozen));
    assert_eq!(proj.resolve_thread_id("msg", "msg-kqyl96fw"), Ok(frozen));
    assert_eq!(
        proj.resolve_thread_id("msg", &frozen.to_string()),
        Ok(frozen)
    );
    assert_eq!(
        proj.resolve_thread_id("msg", "msg-kqyl96"),
        Err(IdLookupError::NotFound)
    );
    assert_eq!(proj.resolve_message_id("msg", "msg-kqyl96f"), Ok(frozen));
    assert_eq!(proj.resolve_message_id("msg", &reply_short), Ok(reply_uid));
    assert_eq!(
        proj.resolve_message_id("msg", &reply_uid.to_string()),
        Ok(reply_uid)
    );
}

#[test]
fn short_id_collisions_extend_all_matching_prefixes_and_report_ambiguous() {
    let mut seen_prefix: std::collections::BTreeMap<String, EventId> = Default::default();
    let mut colliding = None;
    for seq in 1u128..10_000 {
        let candidate = ev_id(1_700_000_000_000, seq);
        let prefix2 = short_id_digest(candidate)[..2].to_owned();
        if let Some(first) = seen_prefix.insert(prefix2.clone(), candidate) {
            colliding = Some((prefix2, first, candidate));
            break;
        }
    }
    let (prefix2, first, second) = colliding.expect("birthday collision within 10k ids");
    let table = ShortIdTable::build([first, second], 2);
    let s1 = table.suffix_of(first).unwrap();
    let s2 = table.suffix_of(second).unwrap();
    assert!(s1.len() >= 3 && s2.len() >= 3);
    assert_ne!(s1, s2);
    assert_eq!(
        table.resolve_slug(&prefix2),
        Err(IdLookupError::Ambiguous(vec![first, second]))
    );
    assert_eq!(table.resolve_slug(s1), Ok(first));
    assert_eq!(table.resolve_slug(s2), Ok(second));
}

#[test]
fn channel_grammar_accepts_valid_paths_and_rejects_uuid_or_hash() {
    for good in [
        "general",
        "alpha/decisions",
        "msg-backend",
        "a.b_c-1/x-2/y.3",
        &"a".repeat(BOARD_MAX_CHANNEL_BYTES),
    ] {
        assert!(is_valid_board_channel(good), "{good}");
    }
    for bad in [
        "",
        "#general",
        "General",
        "/alpha",
        "alpha/",
        "alpha//beta",
        ".hidden",
        "-dash",
        "_under",
        "alpha/.dot",
        "01950000-0001-7000-8000-000000000001",
        "01950000-0001-7000-8000-000000000001/sub",
        &"a".repeat(BOARD_MAX_CHANNEL_BYTES + 1),
    ] {
        assert!(!is_valid_board_channel(bad), "{bad}");
    }
}

#[test]
fn target_resolution_disambiguates_threads_and_closed_channels() {
    let r = rep("a1b2c3d4");
    let t1 = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap(); // msg-kqyl96f
    let t2 = ev_id(0x0195_0000_0002, 2);
    let t3 = ev_id(0x0195_0000_0003, 3);
    let mut seg = Vec::new();
    seg.extend_from_slice(
        &encode_board_event(&open_ev(
            t1,
            (r, "georg"),
            vec![],
            "msg-backend",
            "Backend thread",
            "fyi",
            &[],
        ))
        .unwrap(),
    );
    seg.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: t2,
            replica: r,
            deps: vec![t1],
            actor: ActorMeta::named("georg"),
            op: BoardOp::ThreadStatus {
                thread_uid: t1,
                status: ThreadStatus::Resolved,
                reason: Some("done".to_owned()),
            },
        })
        .unwrap(),
    );
    seg.extend_from_slice(
        &encode_board_event(&open_ev(
            t3,
            (r, "georg"),
            vec![t2],
            "msg-kqyl96f",
            "Overlap channel",
            "fyi",
            &[],
        ))
        .unwrap(),
    );
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();

    assert_eq!(
        proj.resolve_target("msg", "msg-backend"),
        Ok(TargetMatch::Channel("msg-backend".to_owned()))
    );
    assert_eq!(
        proj.resolve_target("msg", "msg-kqyl96f"),
        Err(TargetError::AmbiguousTarget {
            thread: t1,
            channel: "msg-kqyl96f".to_owned(),
        })
    );
    assert_eq!(
        proj.resolve_target("msg", "msg-aaaaaaa"),
        Err(TargetError::ThreadNotFound)
    );
    assert_eq!(
        proj.resolve_target("msg", "alpha/decisions"),
        Ok(TargetMatch::Channel("alpha/decisions".to_owned()))
    );
    assert_eq!(
        proj.resolve_target("msg", "#general"),
        Err(TargetError::InvalidChannel)
    );
    assert_eq!(
        proj.resolve_target("msg", "Bad/Chan"),
        Err(TargetError::InvalidChannel)
    );
}

#[test]
fn unicode_mention_scanner_respects_symmetric_boundaries() {
    assert!(extract_mentions("café@bar.com and user@georg.com and _@georg and @@georg").is_empty());
    assert!(extract_mentions("hello @georgé and @georg.é and @georg_é and @georg-é").is_empty());
    assert!(extract_mentions("@.bad @-bad @_bad @ @. @-").is_empty());
    assert!(extract_mentions(&format!("@{}", "a".repeat(65))).is_empty());

    let found = extract_mentions(
        "@Georg, please review (@Anna.) and @ALL! Also @a.b-c_? @lead-- and @foo/bar and @ok's.",
    );
    assert_eq!(
        found,
        vec![
            "a.b-c_".to_owned(),
            "all".to_owned(),
            "anna".to_owned(),
            "foo".to_owned(),
            "georg".to_owned(),
            "lead".to_owned(),
            "ok".to_owned(),
        ]
    );
}

#[test]
fn encode_emits_fixed_envelope_key_order_and_rejects_bad_envelope_limits() {
    let r = rep("c3d4e5f6");
    let id = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let event = open_ev(
        id,
        (r, "orch-alpha"),
        vec![],
        "alpha/decisions",
        "Ship?",
        "approval",
        &["georg", "anna", "anna"],
    );
    let line = String::from_utf8(encode_board_event(&event).unwrap()).unwrap();
    assert_eq!(
        line,
        "{\"v\":2,\"id\":\"01950000-0001-7000-8000-000000000001\",\"replica\":\"c3d4e5f6\",\"deps\":[],\"actor\":{\"name\":\"orch-alpha\"},\"op\":\"thread_open\",\"target\":\"01950000-0001-7000-8000-000000000001\",\"data\":{\"channel\":\"alpha/decisions\",\"body\":\"Ship?\",\"kind\":\"approval\",\"awaiting\":[\"anna\",\"georg\"]}}\n"
    );

    let mut bad_time = event.clone();
    bad_time.id = ev_id(MAX_MILLIS + 1, 1);
    assert_eq!(
        encode_board_event(&bad_time),
        Err(EncodeError::TimestampOutOfRange)
    );

    let mut self_dep = event.clone();
    self_dep.deps = vec![id];
    assert_eq!(
        encode_board_event(&self_dep),
        Err(EncodeError::SelfDependency)
    );

    let mut too_many_deps = event;
    too_many_deps.deps = (1u128..=1025).map(|n| ev_id(1_000, n)).collect();
    assert!(matches!(
        encode_board_event(&too_many_deps),
        Err(EncodeError::TooManyDeps { count: 1025, .. })
    ));
}

#[test]
fn encode_rejects_oversized_body_reason_handles_self_target_and_empty_await() {
    let r = rep("c3d4e5f6");
    let id = ev_id(1_000, 1);
    let big_body = open_ev(
        id,
        (r, "georg"),
        vec![],
        "general",
        &"x".repeat(BOARD_MAX_BODY_BYTES + 1),
        "fyi",
        &[],
    );
    assert!(matches!(
        encode_board_event(&big_body),
        Err(EncodeError::BodyTooLarge { .. })
    ));

    let empty_body = open_ev(id, (r, "georg"), vec![], "general", "", "fyi", &[]);
    assert_eq!(encode_board_event(&empty_body), Err(EncodeError::EmptyBody));

    let handles: Vec<String> = (0..33).map(|i| format!("u{i}")).collect();
    let too_many_handles = BoardEvent {
        id,
        replica: r,
        deps: vec![],
        actor: ActorMeta::named("georg"),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: "hi".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: handles,
        },
    };
    assert!(matches!(
        encode_board_event(&too_many_handles),
        Err(EncodeError::TooManyHandles { count: 33, .. })
    ));

    let reserved_all = open_ev(id, (r, "georg"), vec![], "general", "hi", "fyi", &["all"]);
    assert_eq!(
        encode_board_event(&reserved_all),
        Err(EncodeError::InvalidHandle("all".to_owned()))
    );

    let bad_reason = BoardEvent {
        id: ev_id(2_000, 2),
        replica: r,
        deps: vec![id],
        actor: ActorMeta::named("georg"),
        op: BoardOp::ThreadStatus {
            thread_uid: id,
            status: ThreadStatus::Resolved,
            reason: Some("r".repeat(BOARD_MAX_REASON_BYTES + 1)),
        },
    };
    assert!(matches!(
        encode_board_event(&bad_reason),
        Err(EncodeError::ReasonTooLarge { .. })
    ));

    let self_target = msg_ev(
        id,
        (r, "georg"),
        vec![],
        id,
        "self",
        None,
        MessageAwaitDelta::default(),
    );
    assert_eq!(
        encode_board_event(&self_target),
        Err(EncodeError::SelfTarget)
    );

    let empty_await = BoardEvent {
        id: ev_id(2_000, 3),
        replica: r,
        deps: vec![id],
        actor: ActorMeta::named("georg"),
        op: BoardOp::ThreadAwait {
            thread_uid: id,
            delta: ThreadAwaitDelta::default(),
        },
    };
    assert_eq!(
        encode_board_event(&empty_await),
        Err(EncodeError::EmptyThreadAwait)
    );
}

fn encode_all(events: &[BoardEvent]) -> Vec<u8> {
    let mut buf = Vec::new();
    for ev in events {
        buf.extend_from_slice(&encode_board_event(ev).unwrap());
    }
    buf
}

fn build_complex_snapshot_projection() -> (BoardProjection, EventId, EventId, EventId) {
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
    let status_ev = |id, who: (ReplicaId, &str), deps, status, reason: Option<&str>| BoardEvent {
        id,
        replica: who.0,
        deps,
        actor: ActorMeta::named(who.1),
        op: BoardOp::ThreadStatus {
            thread_uid: t1,
            status,
            reason: reason.map(str::to_owned),
        },
    };
    let cp_ev = |id, who: (ReplicaId, &str), deps| BoardEvent {
        id,
        replica: who.0,
        deps,
        actor: ActorMeta::named(who.1),
        op: BoardOp::Checkpoint,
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
            ThreadStatus::Open,
            Some("open"),
        ),
        cp_ev(cp, (r1, "orch-alpha"), vec![st1]),
        BoardEvent {
            id: ret,
            replica: r1,
            deps: vec![cp],
            actor: ActorMeta::named("anna"),
            op: BoardOp::MessageRetract {
                message_uid: m1,
                state: RetractState::Retracted,
                reason: Some("typo".to_owned()),
            },
        },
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
        status_ev(st2, (r2, "georg"), vec![m2], ThreadStatus::Resolved, None),
        cp_ev(pending_ev, (r2, "georg"), vec![missing_parent]),
    ]);
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg1, r1, "r1/000001.jsonl");
    journal.add_segment(&seg2, r2, "r2/000001.jsonl");
    (journal.replay(), t1, m1, pending_ev)
}

#[test]
fn snapshot_round_trip_preserves_full_projection_and_rejects_corruption() {
    let (proj, t1, m1, pending_ev) = build_complex_snapshot_projection();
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
