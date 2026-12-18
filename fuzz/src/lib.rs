use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use beadroll_core::board::{
    AwaitOpKind, AwaitOpRecord, AwaitTag, BoardAncestry, BoardDiagnostic, BoardProjection,
    ClearAwaiting, ThreadAwaiting,
};
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::query::{Edges, ReadyScope};
use beadroll_core::state::{IdMap, State};

pub fn lines<V: std::borrow::Borrow<Value>>(values: impl IntoIterator<Item = V>) -> String {
    json::write_lines(values).expect("the values are written")
}

pub fn id(n: u64) -> String {
    let value = (1_790_000_000_000u128 << 80) | (7 << 76) | (2 << 62) | u128::from(n);
    EventId::from_u128(value).to_string()
}

pub const MACHINE: &str = "0000aa01";

pub fn segment_path(n: u32) -> String {
    format!("events/{MACHINE}/{n:06}.jsonl")
}

pub fn attempt_path() -> String {
    format!("events/{MACHINE}/claims/a.json")
}

pub fn event(id: &str, op: &str, issue: Option<&str>, deps: &[String], data: Object) -> Value {
    let mut actor = Object::new();
    actor.insert("agent".into(), Value::from("fuzz"));
    actor.insert("thread".into(), Value::from("t"));
    let mut event = Object::new();
    event.insert("v".into(), Value::from(1));
    event.insert("id".into(), Value::from(id));
    event.insert("replica".into(), Value::from(MACHINE));
    let deps = deps.iter().map(|dep| Value::from(dep.as_str())).collect();
    event.insert("deps".into(), Value::Array(deps));
    event.insert("actor".into(), Value::from(actor));
    event.insert("op".into(), Value::from(op));
    event.insert("issue".into(), Value::from(issue.unwrap_or(id)));
    event.insert("data".into(), Value::from(data));
    Value::from(event)
}

fn written(value: &Value) -> String {
    json::write(value, Format::CANONICAL).unwrap_or_else(|error| error.to_string())
}

pub fn answers(state: &State) -> Vec<(String, String)> {
    let mut said = Vec::new();
    let mut say = |asked: String, answer: String| said.push((asked, answer));
    let shown = |object: Object| written(&Value::from(object));
    say("keys".into(), format!("{:?}", state.keys()));
    let blockers = state.blocker_lists();
    for issue in state.issues() {
        let hydrated = issue.hydrated().unwrap();
        let key = issue.key();
        for field in Field::ALL {
            say(
                format!("{key} {field:?}"),
                format!("{:?}", hydrated.field(field)),
            );
        }
        say(
            format!("{key} brief"),
            shown(state.brief(issue).into_object()),
        );
        say(
            format!("{key} detail"),
            shown(state.detail(hydrated).into_object()),
        );
        say(format!("{key} line"), state.line(issue));
        say(
            format!("{key} conflicts"),
            format!("{:?}", state.conflicts(hydrated)),
        );
        let held: Vec<&str> = blockers.of(issue).iter().map(|i| i.key()).collect();
        say(format!("{key} blockers"), format!("{held:?}"));
    }
    let ready: Vec<&str> = state
        .ready(ReadyScope::All)
        .iter()
        .map(|i| i.key())
        .collect();
    say("ready".into(), format!("{ready:?}"));
    for edges in [Edges::WaitsFor, Edges::Blocking] {
        say(
            format!("cycles {edges:?}"),
            format!("{:?}", state.cycles(edges)),
        );
    }
    let export: Vec<String> = state
        .hydrated()
        .unwrap()
        .export_records()
        .into_iter()
        .map(shown)
        .collect();
    say("export".into(), export.join("\n"));
    say("renames".into(), format!("{:?}", state.renames()));
    let mut integrity: Vec<String> = state.integrity().iter().map(|r| format!("{r:?}")).collect();
    integrity.sort();
    say("integrity".into(), integrity.join("\n"));
    say("chain breaks".into(), format!("{:?}", state.chain_breaks()));
    said
}

pub fn first_difference(a: &[(String, String)], b: &[(String, String)]) -> Option<String> {
    match a.iter().zip(b).find(|(a, b)| a != b) {
        Some(((asked, one), (_, other))) => Some(format!("{asked}:\n  {one}\n  {other}")),
        None if a.len() != b.len() => Some(format!("{} answers, then {}", a.len(), b.len())),
        None => None,
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiagnosticKey {
    kind: u8,
    event: Option<EventId>,
    target: Option<EventId>,
    origin: Option<String>,
    problem: String,
}

pub fn sorted_board_diagnostics(diagnostics: &[BoardDiagnostic]) -> Vec<DiagnosticKey> {
    let mut rows: Vec<_> = diagnostics
        .iter()
        .map(|diag| {
            let kind = match diag.kind {
                beadroll_core::board::TroubleKind::Invalid => 0,
                beadroll_core::board::TroubleKind::Quarantined => 1,
                beadroll_core::board::TroubleKind::Flaw => 2,
            };
            DiagnosticKey {
                kind,
                event: diag.event,
                target: diag.target,
                origin: diag.origin.clone(),
                problem: diag.problem.clone(),
            }
        })
        .collect();
    rows.sort_unstable();
    rows
}

pub fn assert_board_semantic_equal(left: &BoardProjection, right: &BoardProjection, label: &str) {
    assert_eq!(left.ancestry(), right.ancestry(), "{label}: ancestry");
    assert_eq!(
        left.history_digest(),
        right.history_digest(),
        "{label}: history_digest"
    );
    assert_eq!(left.pending(), right.pending(), "{label}: pending");
    assert_eq!(left.threads(), right.threads(), "{label}: threads");
    assert_eq!(left.messages(), right.messages(), "{label}: messages");
}

pub fn naive_board_strict_past(ancestry: &BoardAncestry) -> BTreeMap<EventId, BTreeSet<EventId>> {
    let mut past = BTreeMap::new();
    for id in ancestry.placed_ids() {
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        if let Some(deps) = ancestry.deps_of(id) {
            for &dep in deps {
                if seen.insert(dep) {
                    queue.push_back(dep);
                }
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(deps) = ancestry.deps_of(cur) {
                for &dep in deps {
                    if seen.insert(dep) {
                        queue.push_back(dep);
                    }
                }
            }
        }
        past.insert(id, seen);
    }
    past
}

pub fn naive_board_min_id_kahn(
    nodes: &[EventId],
    past: &BTreeMap<EventId, BTreeSet<EventId>>,
) -> Vec<EventId> {
    let mut unique: Vec<EventId> = nodes.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let mut indeg = vec![0usize; unique.len()];
    let mut out = vec![Vec::new(); unique.len()];
    for (i, &u) in unique.iter().enumerate() {
        for (j, &v) in unique.iter().enumerate() {
            if i != j && past.get(&v).is_some_and(|set| set.contains(&u)) {
                out[i].push(j);
                indeg[j] += 1;
            }
        }
    }
    let mut ready = BinaryHeap::new();
    for (i, &deg) in indeg.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((unique[i], i)));
        }
    }
    let mut ordered = Vec::with_capacity(unique.len());
    while let Some(Reverse((id, u))) = ready.pop() {
        ordered.push(id);
        for &v in &out[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.push(Reverse((unique[v], v)));
            }
        }
    }
    ordered
}

fn is_global_clear(op: &AwaitOpRecord) -> bool {
    match &op.kind {
        AwaitOpKind::ThreadClose => true,
        AwaitOpKind::MessageAdd { await_clear, .. }
        | AwaitOpKind::ThreadAwait { await_clear, .. } => await_clear.is_clear(),
        AwaitOpKind::ThreadOpen { .. } => false,
    }
}

fn is_replace_op(op: &AwaitOpRecord) -> bool {
    matches!(
        &op.kind,
        AwaitOpKind::ThreadAwait {
            await_replace: Some(_),
            await_clear: ClearAwaiting::Keep,
            ..
        }
    )
}

fn is_explicit_answer(op: &AwaitOpRecord, handle: &str) -> bool {
    matches!(
        &op.kind,
        AwaitOpKind::MessageAdd {
            await_answer: Some(ans),
            ..
        } if ans.includes_explicit() && op.actor.name == handle
    )
}

fn is_explicit_remover(op: &AwaitOpRecord, handle: &str) -> bool {
    is_global_clear(op)
        || matches!(
            &op.kind,
            AwaitOpKind::ThreadAwait {
                await_replace: Some(keep),
                await_clear: ClearAwaiting::Keep,
                ..
            } if !keep.iter().any(|h| h == handle)
        )
        || is_explicit_answer(op, handle)
}

pub fn assert_board_awaiting_matches_naive(
    actual: &ThreadAwaiting,
    ops: &[AwaitOpRecord],
    retracted: &BTreeSet<EventId>,
    past: &BTreeMap<EventId, BTreeSet<EventId>>,
) {
    let live: Vec<&AwaitOpRecord> = ops
        .iter()
        .filter(|op| !retracted.contains(&op.event_id))
        .collect();
    let reaches = |desc: EventId, anc: EventId| past.get(&desc).is_some_and(|s| s.contains(&anc));

    let mut explicit: BTreeMap<String, BTreeMap<EventId, AwaitTag>> = BTreeMap::new();
    let mut auto: BTreeMap<String, BTreeMap<EventId, AwaitTag>> = BTreeMap::new();

    for &op in &live {
        let (handles, origin_msg): (&[String], Option<EventId>) = match &op.kind {
            AwaitOpKind::ThreadOpen { awaiting } => (awaiting, Some(op.event_id)),
            AwaitOpKind::MessageAdd { await_add, .. } => (await_add, Some(op.event_id)),
            AwaitOpKind::ThreadAwait { await_add, .. } => (await_add, None),
            AwaitOpKind::ThreadClose => continue,
        };
        for handle in handles {
            let removers: Vec<&AwaitOpRecord> = live
                .iter()
                .copied()
                .filter(|r| reaches(r.event_id, op.event_id) && is_explicit_remover(r, handle))
                .collect();
            if removers.is_empty() {
                explicit.entry(handle.clone()).or_default().insert(
                    op.event_id,
                    AwaitTag {
                        by: op.actor.name.clone(),
                        at_ms: op.at_ms,
                        origin_msg,
                    },
                );
                continue;
            }
            for &cand in &removers {
                if !is_explicit_answer(cand, handle) || cand.actor.name == op.actor.name {
                    continue;
                }
                if removers
                    .iter()
                    .any(|other| reaches(cand.event_id, other.event_id))
                {
                    continue;
                }
                let auto_removed = live.iter().any(|k| {
                    reaches(k.event_id, cand.event_id)
                        && (is_global_clear(k)
                            || is_replace_op(k)
                            || matches!(
                                &k.kind,
                                AwaitOpKind::MessageAdd {
                                    await_answer: Some(ans),
                                    ..
                                } if ans.includes_auto() && k.actor.name == op.actor.name
                            ))
                });
                if !auto_removed {
                    auto.entry(op.actor.name.clone()).or_default().insert(
                        cand.event_id,
                        AwaitTag {
                            by: cand.actor.name.clone(),
                            at_ms: cand.at_ms,
                            origin_msg: Some(cand.event_id),
                        },
                    );
                }
            }
        }
    }

    let as_btree = |map: &BTreeMap<String, IdMap<AwaitTag>>| {
        map.iter()
            .map(|(k, v)| {
                let inner: BTreeMap<EventId, AwaitTag> =
                    v.iter().map(|(&id, tag)| (id, tag.clone())).collect();
                (k.clone(), inner)
            })
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(as_btree(&actual.explicit), explicit, "explicit awaiting");
    assert_eq!(as_btree(&actual.auto), auto, "auto awaiting");
}

pub fn assert_antichain<H>(ancestry: &BoardAncestry, heads: &IdMap<H>, label: &str) {
    let ids: Vec<EventId> = heads.iter().map(|(&id, _)| id).collect();
    for &a in &ids {
        assert!(ancestry.contains(a), "{label}: head {a} not placed");
        for &b in &ids {
            if a != b {
                assert!(
                    !ancestry.reaches(a, b),
                    "{label}: {a} dominates {b} in register heads"
                );
            }
        }
    }
}
