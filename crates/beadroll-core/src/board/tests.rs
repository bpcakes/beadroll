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

pub(super) fn encode_all(events: &[BoardEvent]) -> Vec<u8> {
    let mut buf = Vec::new();
    for ev in events {
        buf.extend_from_slice(&encode_board_event(ev).unwrap());
    }
    buf
}

#[test]
fn frozen_b36_short_id_vector_matches_contract() {
    let frozen = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let digest = short_id_digest(frozen);
    assert!(digest.starts_with("kqyl96fw"), "digest was {digest}");
    assert!(digest.len() >= 50);

    let r = rep("a1b2c3d4");
    let reply_uid = ev_id(0x0195_0000_0002, 2);
    let seg = encode_all(&[
        open_ev(
            frozen,
            (r, "orch-alpha"),
            vec![],
            "alpha/decisions",
            "Ship?",
            "approval",
            &["georg"],
        ),
        msg_ev(
            reply_uid,
            (r, "georg"),
            vec![frozen],
            frozen,
            "Yes",
            Some(frozen),
            MessageAwaitDelta::default(),
        ),
    ]);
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
    let first = EventId::parse("01950000-0001-7000-8000-000000005f20").unwrap();
    let second = EventId::parse("01950000-0001-7000-8000-000000089db0").unwrap();
    assert!(short_id_digest(first).starts_with("hmh8btw"));
    assert!(short_id_digest(second).starts_with("hmh8btw"));

    let table = ShortIdTable::build([first, second], THREAD_SHORT_ID_MIN_LEN);
    let s1 = table.suffix_of(first).unwrap();
    let s2 = table.suffix_of(second).unwrap();
    assert!(s1.len() >= 8 && s2.len() >= 8);
    assert_ne!(s1, s2);
    assert_eq!(
        table.resolve_slug("hmh8btw"),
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
    let t1 = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let st = ev_id(0x0195_0000_0002, 2);
    let ch1 = ev_id(0x0195_0000_0003, 3);
    let seg = encode_all(&[
        open_ev(
            t1,
            (r, "georg"),
            vec![],
            "msg-backend",
            "Backend",
            "fyi",
            &[],
        ),
        BoardEvent {
            id: st,
            replica: r,
            deps: vec![t1],
            actor: ActorMeta::named("georg"),
            op: BoardOp::ThreadStatus {
                thread_uid: t1,
                status: ThreadStatus::Resolved,
                reason: Some("done".to_owned()),
            },
        },
        open_ev(
            ch1,
            (r, "georg"),
            vec![st],
            "msg-kqyl96f",
            "Overlap",
            "fyi",
            &[],
        ),
    ]);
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
            threads: vec![t1],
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
fn target_resolution_reports_ambiguous_target_when_colliding_threads_overlap_channel() {
    let r = rep("a1b2c3d4");
    let c1 = EventId::parse("01950000-0001-7000-8000-000000005f20").unwrap();
    let c2 = EventId::parse("01950000-0001-7000-8000-000000089db0").unwrap();
    let ch = ev_id(0x0195_0000_0004, 4);
    let seg = encode_all(&[
        open_ev(
            c1,
            (r, "georg"),
            vec![],
            "general",
            "Collision A",
            "fyi",
            &[],
        ),
        open_ev(
            c2,
            (r, "georg"),
            vec![c1],
            "general",
            "Collision B",
            "fyi",
            &[],
        ),
        open_ev(
            ch,
            (r, "georg"),
            vec![c2],
            "msg-hmh8btw",
            "Colliding channel",
            "fyi",
            &[],
        ),
    ]);
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();
    assert_eq!(
        proj.resolve_target("msg", "msg-hmh8btw"),
        Err(TargetError::AmbiguousTarget {
            threads: vec![c1, c2],
            channel: "msg-hmh8btw".to_owned(),
        })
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
fn encode_enforces_uuid_v7_dep_dedup_conflicting_await_and_envelope_limits() {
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

    let mut non_v7 = event.clone();
    non_v7.id = EventId::parse("00000000-0000-0000-0000-000000000001").unwrap();
    assert_eq!(encode_board_event(&non_v7), Err(EncodeError::NotUuidV7));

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

    // Duplicate deps collapse before BOARD_MAX_DEPS is checked.
    let mut dup_deps = event.clone();
    let mut deps: Vec<EventId> = (1u128..=BOARD_MAX_DEPS as u128)
        .map(|n| ev_id(1_000, n))
        .collect();
    deps.push(deps[0]);
    dup_deps.deps = deps;
    assert!(encode_board_event(&dup_deps).is_ok());

    let mut too_many_deps = event;
    too_many_deps.deps = (1u128..=1025).map(|n| ev_id(1_000, n)).collect();
    assert!(matches!(
        encode_board_event(&too_many_deps),
        Err(EncodeError::TooManyDeps { count: 1025, .. })
    ));

    let conflict_await = msg_ev(
        ev_id(2_000, 2),
        (r, "georg"),
        vec![id],
        id,
        "conflicting",
        None,
        MessageAwaitDelta {
            await_answer: Some(AwaitAnswerKind::Explicit),
            await_add: vec![],
            await_clear: ClearAwaiting::Clear,
        },
    );
    assert_eq!(
        encode_board_event(&conflict_await),
        Err(EncodeError::ConflictingAwaitMutation)
    );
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
    assert_eq!(
        encode_board_event(&open_ev(
            id,
            (r, "georg"),
            vec![],
            "general",
            "",
            "fyi",
            &[]
        )),
        Err(EncodeError::EmptyBody)
    );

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
    assert_eq!(
        encode_board_event(&open_ev(
            id,
            (r, "georg"),
            vec![],
            "general",
            "hi",
            "fyi",
            &["all"]
        )),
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
    assert_eq!(
        encode_board_event(&msg_ev(
            id,
            (r, "georg"),
            vec![],
            id,
            "self",
            None,
            MessageAwaitDelta::default(),
        )),
        Err(EncodeError::SelfTarget)
    );
    assert_eq!(
        encode_board_event(&BoardEvent {
            id: ev_id(2_000, 3),
            replica: r,
            deps: vec![id],
            actor: ActorMeta::named("georg"),
            op: BoardOp::ThreadAwait {
                thread_uid: id,
                delta: ThreadAwaitDelta::default(),
            },
        }),
        Err(EncodeError::EmptyThreadAwait)
    );
}
