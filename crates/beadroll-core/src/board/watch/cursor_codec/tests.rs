use super::*;
use crate::board::{BoardCaller, DepDigest, HeadRef, ThreadCursor};

#[test]
fn private_cursor_canonicalizes_frontiers_and_caller_tags_before_comparison() {
    let a = EventId::from_u128(1);
    let b = EventId::from_u128(2);
    let ids = format!(r#"["{b}","{a}","{b}"]"#);
    let raw = format!(
        r#"{{
        "{a}": {{
            "status":"open", "status_frontier":{ids}, "kind":"question", "kind_frontier":{ids},
            "root_retracted":false, "known_active_messages":[], "retracted_messages":[],
            "message_retract_frontiers":{{"{a}":{ids}}},
            "actionable_handles":[], "caller_actionable":false, "caller_handoffs":[],
            "caller_tag_ids":{ids}, "caller_requesters":[], "await_frontier":{ids}
        }}
    }}"#
    );
    let parsed = json::parse_strict(raw.as_bytes()).unwrap();
    let states = decode_watched_threads(Some(&parsed.value)).unwrap();
    let state = &states[&a];
    assert_eq!(state.kind_frontier, [a, b]);
    assert_eq!(state.status_frontier, [a, b]);
    assert_eq!(state.message_retract_frontiers[&a], [a, b]);
    assert_eq!(state.awaiting.await_frontier, [a, b]);
    assert_eq!(state.awaiting.caller_tag_ids, [a, b]);
    let both = raw.replace(
        r#""caller_handoffs":[]"#,
        r#""caller_handoffs":["auto","explicit","auto"]"#,
    );
    let parsed = json::parse_strict(both.as_bytes()).unwrap();
    let states = decode_watched_threads(Some(&parsed.value)).unwrap();
    assert_eq!(
        states[&a].awaiting.caller_handoffs,
        Some(AwaitAnswerKind::Both)
    );
    for (names, expected) in [
        (
            r#"["other"]"#,
            r#"wait cursor has invalid caller_handoffs value "other""#,
        ),
        (
            r#"["other", true]"#,
            "wait cursor `caller_handoffs` must contain strings",
        ),
    ] {
        let raw = raw.replace(
            r#""caller_handoffs":[]"#,
            &format!(r#""caller_handoffs":{names}"#),
        );
        let parsed = json::parse_strict(raw.as_bytes()).unwrap();
        let err = decode_watched_threads(Some(&parsed.value)).unwrap_err();
        assert_eq!(err, WatchCursorError::Invalid(expected.to_owned()));
    }
}

#[test]
fn private_cursor_field_errors_identify_the_invalid_value() {
    for (raw, expected) in [
        ("{}", "wait cursor missing integer `version`"),
        (
            r#"{"version":-1}"#,
            "wait cursor `version` must be non-negative",
        ),
        (
            r#"{"version":1,"caller":false}"#,
            "wait cursor missing string `caller`",
        ),
        (
            r#"{"version":1,"caller":"handle:georg","filter":{"mode":"thread","store_id":"x","generation":"y","thread_uid":"bad"}}"#,
            r#"wait cursor invalid event id "bad" in `filter.thread_uid`"#,
        ),
    ] {
        let err = decode_wait_cursor_file(raw.as_bytes()).unwrap_err();
        assert_eq!(err, WatchCursorError::Invalid(expected.to_owned()));
    }
}

#[test]
fn private_cursor_compacts_all_boards_without_shedding_coverage() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let uid = EventId::from_u128(1);
    let mut file = WaitCursorFile {
        version: WAIT_CURSOR_VERSION,
        caller_binding: caller.key().to_owned(),
        filter: WaitFilter::Inbox,
        boards: BTreeMap::new(),
    };
    for store_id in ["alpha", "beta"] {
        let key = BoardKey {
            store_id: store_id.to_owned(),
            generation: "first".to_owned(),
        };
        let mut cursor = BoardCursor::empty(&caller, 123);
        let head = HeadRef {
            id: EventId::from_u128(2),
            deps: vec![DepDigest {
                id: uid,
                ancestry_digest: Digest128::from_bytes([1; 16]),
            }],
            ancestry_digest: Digest128::from_bytes([2; 16]),
        };
        cursor.baseline_heads.push(head.clone());
        cursor.threads.insert(
            uid,
            ThreadCursor {
                heads: vec![head],
                deferred_retracted: BTreeSet::from([uid]),
                unknown_overflow_digest: Some(Digest128::from_bytes([3; 16])),
                ..ThreadCursor::default()
            },
        );
        file.boards.insert(
            key.clone(),
            BoardWatchState {
                key,
                caller_key: caller.key().to_owned(),
                cursor,
                watched_threads: BTreeMap::new(),
            },
        );
    }

    let full = encode_wait_cursor_file(&file).unwrap();
    let compact = encode_wait_cursor_bounded(&file, full.len() - 1).unwrap();
    assert_eq!(decode_wait_cursor_file(&compact).unwrap(), file);

    let shed = encode_wait_cursor_bounded(&file, compact.len() - 1).unwrap();
    assert!(shed.len() < compact.len());
    for board in file.boards.values_mut() {
        board.cursor.baseline_heads[0].deps.clear();
        board.cursor.threads.get_mut(&uid).unwrap().heads[0]
            .deps
            .clear();
    }
    assert_eq!(decode_wait_cursor_file(&shed).unwrap(), file);
    let error = encode_wait_cursor_bounded(&file, 1).unwrap_err();
    assert_eq!(
        error,
        WatchCursorError::Invalid("wait cursor file exceeds maximum size of 1 bytes".to_owned())
    );
}
