use beadroll_core::board::{BoardDiagnostic, BoardProjection};
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::query::{Edges, ReadyScope};
use beadroll_core::state::State;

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
