use super::tests::{actor, encode, id_at, open_ev, reply_ev};
use super::*;
use crate::board::journal::BoardJournal;
use crate::id::ReplicaId;

#[test]
fn unknown_overflow_digests_are_scoped_to_the_resolved_thread() {
    let mut journal = BoardJournal::new();
    let mut expected = Vec::new();
    for index in 0..64 {
        let r = ReplicaId::from_u32(index);
        let id = |offset| id_at(1_750_000_000_000 + u64::from(index), offset);
        let (root, reply, flaw, tail) = (id(1), id(2), id(3), id(4));
        let target = if index % 2 == 0 { root } else { reply };
        let mut bytes = encode(&open_ev(root, r, vec![], actor("carol"), "ops", "root"));
        bytes.extend(encode(&reply_ev(
            reply,
            r,
            vec![root],
            actor("carol"),
            root,
            "reply",
        )));
        bytes.extend_from_slice(format!(
            r#"{{"v":2,"id":"{flaw}","replica":"{r}","deps":["{reply}"],"actor":{{"name":"a"}},"op":"future","target":"{target}","data":{{}}}}
"#
        ).as_bytes());
        bytes.extend(encode(&reply_ev(
            tail,
            r,
            vec![flaw],
            actor("bob"),
            root,
            "tail",
        )));
        journal.add_segment(&bytes, r, "seg");
        expected.push((root, flaw, tail));
    }
    let projection = journal.replay();
    let caller = BoardCaller::by_handle("carol").unwrap();
    let mut cursor = BoardCursor::empty(&caller, 0);
    let mut delta = BoardInboxDelta::default();
    for &(root, _, tail) in &expected {
        delta
            .threads
            .entry(root)
            .or_default()
            .delivered_events
            .push((tail, projection.ancestry().ancestry_digest(tail).unwrap()));
    }
    cursor.apply_delivery_delta_with_caps(
        &projection,
        &caller,
        &delta,
        0,
        DeliveryCaps {
            max_deferred_per_thread: 0,
            max_unassigned_unknown: 0,
        },
    );
    for &(root, flaw, _) in &expected {
        let digest = baseline::digest_sorted_ids(b"beadroll-board-deferred-unknown-v1", &[flaw]);
        assert_eq!(cursor.threads[&root].unknown_overflow_digest, Some(digest));
    }
    let affected = expected[0].0;
    cursor
        .threads
        .get_mut(&affected)
        .unwrap()
        .unknown_overflow_digest = cursor.threads[&expected[1].0].unknown_overflow_digest;
    let coverage = ValidatedCoverage::validate_with_projection(&cursor, &projection);
    assert_eq!(
        coverage.unknown_overflow_invalidated,
        BTreeSet::from([affected])
    );
    assert!(coverage.thread_heads(affected).is_empty());
    for &(root, _, tail) in &expected[1..] {
        assert_eq!(coverage.thread_heads(root), &[tail]);
    }
}
