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

#[test]
fn wide_coverage_matches_direct_reachability_with_global_and_thread_mismatches() {
    let mut journal = BoardJournal::new();
    let mut roots = Vec::new();
    let mut tips = Vec::new();
    for index in 0..48 {
        let r = ReplicaId::from_u32(index);
        let id = |seq| id_at(1_750_000_000_000 + u64::from(index), seq);
        let (root, tip) = (id(1), id(2));
        let deps = if index % 4 == 3 {
            vec![roots[0]]
        } else {
            Vec::new()
        };
        let mut bytes = encode(&open_ev(root, r, deps, actor("bob"), "ops", "root"));
        bytes.extend(encode(&reply_ev(
            tip,
            r,
            vec![root],
            actor("bob"),
            root,
            "reply",
        )));
        journal.add_segment(&bytes, r, "seg");
        roots.push(root);
        tips.push(tip);
    }
    let projection = journal.replay();
    let ancestry = projection.ancestry();
    let head = |id| HeadRef::from_ancestry(ancestry, id).unwrap();
    let stale = |id| HeadRef {
        ancestry_digest: head(tips[47]).ancestry_digest,
        ..head(id)
    };
    let mut cursor = BoardCursor::empty(&BoardCaller::by_handle("carol").unwrap(), 0);
    cursor.baseline_heads = baseline::head_refs_from_ids(ancestry, &tips[..24]);
    let globally_bad = roots[2];
    let thread_bad = roots[0];
    cursor.baseline_heads.push(stale(globally_bad));
    let thread = roots[1];
    let tc = cursor.threads.entry(thread).or_default();
    tc.heads = baseline::head_refs_from_ids(ancestry, &tips[16..44]);
    tc.heads.extend([head(tips[2]), stale(thread_bad)]);
    let coverage = ValidatedCoverage::validate(&cursor, ancestry);
    let survives = |&id: &EventId| !ancestry.reaches_or_eq(id, globally_bad);
    let valid_for_thread = |&id: &EventId| !ancestry.reaches_or_eq(id, thread_bad);
    let baseline: Vec<_> = tips[..24].iter().copied().filter(survives).collect();
    let delivered: Vec<_> = tips[16..44]
        .iter()
        .copied()
        .filter(valid_for_thread)
        .collect();
    assert_eq!(coverage.baseline_heads(), baseline);
    assert_eq!(coverage.thread_heads(thread), delivered);
    let any_thread = coverage.thread_only_filter();
    for id in ancestry.placed_ids().chain([id_at(1, 1)]) {
        let reaches = |head| ancestry.reaches_or_eq(head, id);
        let global = baseline.iter().copied().any(reaches);
        let local = baseline
            .iter()
            .copied()
            .filter(valid_for_thread)
            .any(reaches);
        let seen = delivered.iter().copied().any(reaches);
        assert_eq!(coverage.covers_by_baseline(roots[4], id), global);
        assert_eq!(coverage.covers_by_baseline(thread, id), local);
        assert_eq!(coverage.covers(thread, id), local || seen);
        assert_eq!(coverage.covers_by_thread_only(thread, id), !local && seen);
        assert_eq!(any_thread(&id), !global && seen);
    }
}
