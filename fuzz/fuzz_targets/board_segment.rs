#![no_main]

use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    BASELINE_WINDOW_MS, BOARD_MAX_EVENT_BYTES, BOARD_PROJECTION_ENCODING, BoardCaller, BoardCursor,
    BoardJournal, BoardProjection, InboxLimit, InboxOptions, ValidatedCoverage, plan_board_inbox,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{self, Value};
use beadroll_core::projection::sum as projection_sum;
use beadroll_fuzz::{
    assert_antichain, assert_board_awaiting_matches_naive, assert_board_semantic_equal,
    naive_board_min_id_kahn, naive_board_strict_past, sorted_board_diagnostics,
};
use libfuzzer_sys::fuzz_target;

const MAX_CHUNKS: usize = 64;
const ORACLE_LIMIT: usize = 256;
const MAX_CURSOR_PAGES: usize = 16;
const PALETTE: [&str; 4] = ["0000aa01", "0000bb02", "0000cc03", "0000dd04"];

struct PhysicalSegment<'a> {
    replica: ReplicaId,
    seg_num: u32,
    chunk_idx: usize,
    origin: String,
    bytes: &'a [u8],
}

fn parse_chunk_header(chunk: &[u8]) -> Option<(ReplicaId, Option<u32>, &[u8])> {
    let newline = chunk.iter().position(|&b| b == b'\n')?;
    let header = std::str::from_utf8(&chunk[..newline]).ok()?;
    let (rep_text, seg_text) = match header.split_once('/') {
        Some((rep, seg)) => (rep, Some(seg)),
        None => (header, None),
    };
    let replica = ReplicaId::parse(rep_text)?;
    let seg_num = match seg_text {
        Some(text) => Some(text.parse::<u32>().ok()?),
        None => None,
    };
    Some((replica, seg_num, &chunk[newline + 1..]))
}

fn parse_segments(data: &[u8]) -> Vec<PhysicalSegment<'_>> {
    let mut segments = Vec::new();
    for (chunk_idx, chunk) in data.split(|&b| b == 0).take(MAX_CHUNKS).enumerate() {
        let fallback_seg = u32::try_from(chunk_idx + 1).unwrap_or(u32::MAX);
        let (replica, seg_num, bytes) = match parse_chunk_header(chunk) {
            Some((rep, seg, body)) => (rep, seg.unwrap_or(fallback_seg), body),
            None => {
                let rep = ReplicaId::parse(PALETTE[chunk_idx % PALETTE.len()]).expect("palette");
                (rep, fallback_seg, chunk)
            }
        };
        let origin = format!("events/{replica}/{seg_num:06}.jsonl");
        segments.push(PhysicalSegment {
            replica,
            seg_num,
            chunk_idx,
            origin,
            bytes,
        });
    }
    segments
}

fn collect_used_replicas(segments: &[PhysicalSegment<'_>]) -> BTreeSet<ReplicaId> {
    let mut used = BTreeSet::new();
    for seg in segments {
        used.insert(seg.replica);
        for line in seg.bytes.split(|&b| b == b'\n') {
            if line.len().saturating_add(1) > BOARD_MAX_EVENT_BYTES {
                continue;
            }
            if let Ok(parsed) = json::parse_strict(line)
                && let Some(rep) = parsed
                    .value
                    .get("replica")
                    .and_then(Value::as_str)
                    .and_then(ReplicaId::parse)
            {
                used.insert(rep);
            }
        }
    }
    used
}

fn unused_stray_replica(used: &BTreeSet<ReplicaId>) -> Option<ReplicaId> {
    for offset in 0u32..=u32::MAX {
        let raw = 0xffff_ff00u32.wrapping_add(offset);
        let rep = ReplicaId::parse(&format!("{raw:08x}")).expect("hex replica");
        if !used.contains(&rep) {
            return Some(rep);
        }
    }
    None
}

fn check_replay_order_and_stray(segments: &[PhysicalSegment<'_>]) -> BoardProjection {
    let mut by_replica: BTreeMap<ReplicaId, Vec<&PhysicalSegment<'_>>> = BTreeMap::new();
    for seg in segments {
        by_replica.entry(seg.replica).or_default().push(seg);
    }
    for group in by_replica.values_mut() {
        group.sort_unstable_by_key(|seg| (seg.seg_num, seg.chunk_idx));
    }

    let mut base_journal = BoardJournal::new();
    for (&rep, group) in &by_replica {
        for seg in group {
            base_journal.add_segment(seg.bytes, rep, &seg.origin);
        }
    }
    let proj = base_journal.replay();

    let mut rev_replica_journal = BoardJournal::new();
    for (&rep, group) in by_replica.iter().rev() {
        for seg in group {
            rev_replica_journal.add_segment(seg.bytes, rep, &seg.origin);
        }
    }
    let rev_proj = rev_replica_journal.replay();
    assert_board_semantic_equal(&proj, &rev_proj, "reversed replica order");
    assert_eq!(proj.replica_last(), rev_proj.replica_last());
    assert_eq!(proj.chain_breaks(), rev_proj.chain_breaks());
    assert_eq!(
        sorted_board_diagnostics(proj.diagnostics()),
        sorted_board_diagnostics(rev_proj.diagnostics())
    );

    let mut shuffled_journal = BoardJournal::new();
    for seg in segments.iter().rev() {
        shuffled_journal.add_segment(seg.bytes, seg.replica, &seg.origin);
    }
    let shuffled_proj = shuffled_journal.replay();
    assert_board_semantic_equal(&proj, &shuffled_proj, "reversed global segment order");

    if let Some(stray_rep) = unused_stray_replica(&collect_used_replicas(segments)) {
        let mut stray_journal = base_journal;
        for (idx, seg) in segments.iter().enumerate() {
            let origin = format!("events/{stray_rep}/{:06}.jsonl", idx + 1);
            stray_journal.add_segment(seg.bytes, stray_rep, &origin);
        }
        let stray_proj = stray_journal.replay();
        assert_board_semantic_equal(&proj, &stray_proj, "stray mismatched replica");
        assert_eq!(proj.replica_last(), stray_proj.replica_last());
        assert_eq!(proj.chain_breaks(), stray_proj.chain_breaks());
    }

    proj
}

fn check_short_ids(proj: &BoardProjection) {
    for &uid in proj.threads().keys() {
        let short = proj.thread_short_id("msg", uid).expect("thread short id");
        assert_eq!(proj.resolve_thread_id("msg", &short), Ok(uid));
    }
    for (&uid, msg) in proj.messages() {
        assert!(proj.threads().contains_key(&msg.thread_uid));
        if !msg.is_root() {
            let short = proj.reply_short_id(uid).expect("reply short id");
            assert_eq!(proj.resolve_message_id("msg", &short), Ok(uid));
        }
    }
}

fn check_ancestry_oracle(proj: &BoardProjection) {
    let ancestry = proj.ancestry();
    let past = naive_board_strict_past(ancestry);
    let ids: Vec<EventId> = ancestry.placed_ids().collect();
    for &desc in &ids {
        assert!(!ancestry.reaches(desc, desc));
        assert!(ancestry.reaches_or_eq(desc, desc));
        for &anc in &ids {
            let expected = past[&desc].contains(&anc);
            assert_eq!(ancestry.reaches(desc, anc), expected);
            assert_eq!(ancestry.reaches_or_eq(desc, anc), desc == anc || expected);
        }
    }

    let mut in_strict_past = BTreeSet::new();
    for ancestors in past.values() {
        in_strict_past.extend(ancestors.iter().copied());
    }
    let mut expected_frontier: Vec<EventId> = ids
        .iter()
        .copied()
        .filter(|id| !in_strict_past.contains(id))
        .collect();
    expected_frontier.sort_unstable();
    assert_eq!(ancestry.placed_frontier(), expected_frontier.as_slice());

    for thread in proj.threads().values() {
        assert_eq!(
            thread.message_order,
            naive_board_min_id_kahn(&thread.message_order, &past)
        );
        assert_antichain(ancestry, &thread.status_heads, "status_heads");
        assert_antichain(ancestry, &thread.kind_heads, "kind_heads");
        let mut retracted = BTreeSet::new();
        for &uid in &thread.message_order {
            let msg = proj.message(uid).expect("ordered message exists");
            assert_eq!(msg.thread_uid, thread.uid);
            assert_antichain(ancestry, &msg.retract_heads, "retract_heads");
            if msg.is_retracted() {
                retracted.insert(uid);
            }
        }
        assert_board_awaiting_matches_naive(&thread.awaiting, &thread.await_ops, &retracted, &past);
    }
}

fn check_ancestry_and_state(proj: &BoardProjection) {
    let ancestry = proj.ancestry();
    let pending = proj.pending();
    assert!(pending.windows(2).all(|w| w[0] < w[1]));
    for &id in pending {
        assert!(!ancestry.contains(id), "pending event {id} also placed");
    }

    let frontier = ancestry.placed_frontier();
    assert!(frontier.windows(2).all(|w| w[0] < w[1]));
    for &id in frontier {
        assert!(ancestry.contains(id));
    }

    check_short_ids(proj);

    if ancestry.len() <= ORACLE_LIMIT {
        check_ancestry_oracle(proj);
        return;
    }
    for id in ancestry.placed_ids() {
        assert!(!ancestry.reaches(id, id));
        assert!(ancestry.reaches_or_eq(id, id));
    }
}

fn check_snapshot_round_trip(proj: &BoardProjection) {
    let encoded = proj.encode();
    let decoded = BoardProjection::decode(&encoded).expect("board snapshot decodes");
    assert_eq!(decoded, *proj);
    assert_eq!(decoded.encode(), encoded);
}

fn has_overflow_digest(cursor: &BoardCursor) -> bool {
    cursor.unassigned_unknown_overflow_digest.is_some()
        || cursor.threads.values().any(|tc| {
            tc.retracted_overflow_digest.is_some() || tc.unknown_overflow_digest.is_some()
        })
}

fn check_delivered_page(
    proj: &BoardProjection,
    cursor: &BoardCursor,
    caller: &BoardCaller,
    items: &[beadroll_core::board::InboxItem],
    delivered_all: &mut BTreeSet<(EventId, EventId)>,
    delivered_by_thread: &mut BTreeMap<EventId, Vec<EventId>>,
) {
    let ancestry = proj.ancestry();
    let overflow = has_overflow_digest(cursor);
    let mut page_by_thread: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    for item in items {
        assert!(!caller.owns(&item.actor), "delivered own event");
        assert!(
            !proj.root_retracted(item.thread_uid),
            "delivered retracted thread"
        );
        if !overflow {
            assert!(
                delivered_all.insert((item.thread_uid, item.event_id)),
                "event {} re-delivered",
                item.event_id
            );
            let prior = delivered_by_thread.entry(item.thread_uid).or_default();
            for &earlier in prior.iter() {
                assert!(
                    !ancestry.reaches(earlier, item.event_id),
                    "cross-page causal order violated: {earlier} reaches {}",
                    item.event_id
                );
            }
            prior.push(item.event_id);
        }
        let page_events = page_by_thread.entry(item.thread_uid).or_default();
        for &earlier in page_events.iter() {
            assert!(
                !ancestry.reaches(earlier, item.event_id),
                "causal order violated: {earlier} reaches {}",
                item.event_id
            );
        }
        page_events.push(item.event_id);
    }
}

fn check_cursor_for_caller(proj: &BoardProjection, caller: &BoardCaller, now_ms: u64) {
    let ancestry = proj.ancestry();
    let mut cursor = BoardCursor::seed_initial(proj, caller, now_ms);
    let encoded = cursor.encode().expect("seeded cursor encodes");
    assert_eq!(BoardCursor::decode(&encoded).expect("decodes"), cursor);
    if let Ok((bounded, bytes)) = cursor.clone().encode_bounded(1 << 20) {
        assert_eq!(
            BoardCursor::decode(&bytes).expect("bounded decodes"),
            bounded
        );
    }

    let initial_cov = ValidatedCoverage::validate(&cursor, ancestry);
    for head in &cursor.baseline_heads {
        for dep in &head.deps {
            assert!(
                initial_cov
                    .baseline
                    .iter()
                    .any(|&h| ancestry.reaches_or_eq(h, dep.id)),
                "baseline head dep {} not covered",
                dep.id
            );
        }
    }

    let opts = InboxOptions {
        limit: InboxLimit::from_cli(3),
        body_budget_bytes: 256,
    };
    let mut delivered_all: BTreeSet<(EventId, EventId)> = BTreeSet::new();
    let mut delivered_by_thread: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    for _ in 0..MAX_CURSOR_PAGES {
        let plan = plan_board_inbox("fuzz", proj, &cursor, caller, None, opts);
        if plan.has_more {
            assert!(
                !plan.items.is_empty(),
                "inbox planner stalled with has_more=true and 0 items"
            );
        }
        check_delivered_page(
            proj,
            &cursor,
            caller,
            &plan.items,
            &mut delivered_all,
            &mut delivered_by_thread,
        );
        let delta = plan.deltas.get("fuzz").expect("board delta present");
        cursor.apply_delivery_delta(proj, caller, delta, now_ms);
        let reencoded = cursor.encode().expect("updated cursor encodes");
        assert_eq!(BoardCursor::decode(&reencoded).expect("decodes"), cursor);
        if !plan.has_more {
            if !has_overflow_digest(&cursor) {
                let empty = plan_board_inbox("fuzz", proj, &cursor, caller, None, opts);
                assert!(empty.items.is_empty(), "items remained after full drain");
                assert_eq!(empty.total_unseen, 0);
            }
            break;
        }
    }
}

fn check_cursors(proj: &BoardProjection, data: &[u8]) {
    let max_millis = proj
        .ancestry()
        .placed_ids()
        .map(EventId::millis)
        .max()
        .unwrap_or(0);
    let now_ms = match data.first().copied().unwrap_or(0) % 3 {
        0 => max_millis.saturating_add(1_000),
        1 => max_millis.saturating_add(BASELINE_WINDOW_MS.saturating_add(1_000)),
        _ => max_millis.saturating_sub(1_000),
    };
    let handle = proj
        .messages()
        .values()
        .next()
        .map_or("alice", |msg| msg.actor.name.as_str());
    if let Some(caller) = BoardCaller::by_handle(handle) {
        check_cursor_for_caller(proj, &caller, now_ms);
    }
    if let Some(session) = BoardCaller::by_session("codex", "fuzz-thread", "bob") {
        check_cursor_for_caller(proj, &session, now_ms);
    }
}

fn check_raw_snapshot_decode(data: &[u8]) {
    if let Ok(decoded_proj) = BoardProjection::decode(data) {
        check_snapshot_round_trip(&decoded_proj);
    }
    // Also exercise payload parsing when libFuzzer mutates bytes inside a BRBD snapshot.
    if data.len() >= 24 && &data[..4] == b"BRBD" {
        let mut patched = data.to_vec();
        patched[4..8].copy_from_slice(&BOARD_PROJECTION_ENCODING.to_le_bytes());
        let sum = projection_sum(&patched[24..]);
        patched[8..24].copy_from_slice(sum.as_bytes());
        if let Ok(decoded_proj) = BoardProjection::decode(&patched) {
            check_snapshot_round_trip(&decoded_proj);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    check_raw_snapshot_decode(data);
    if let Ok(decoded_cursor) = BoardCursor::decode(data) {
        let encoded = decoded_cursor.encode().expect("decoded cursor re-encodes");
        assert_eq!(
            BoardCursor::decode(&encoded).expect("re-encoded cursor decodes"),
            decoded_cursor
        );
    }

    let segments = parse_segments(data);
    let proj = check_replay_order_and_stray(&segments);
    check_ancestry_and_state(&proj);
    check_snapshot_round_trip(&proj);
    check_cursors(&proj, data);
});
