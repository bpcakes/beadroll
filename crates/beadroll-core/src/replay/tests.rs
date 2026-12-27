use std::collections::BTreeSet;

use super::replay;
use crate::event::Field;
use crate::id::EventId;
use crate::json::{self, Format, Value};
use crate::projection::Record;
use crate::projection::tests::awaiting::fnv;
use crate::projection::tests::owned::{self, BASIS};
use crate::projection::tests::{HistoryKind, Rng, history};
use crate::query::{Edges, ReadyScope};
use crate::state::State;

pub(crate) const SEEDS: u64 = 12;
pub(crate) const BATCHES: usize = 30;
const ORDERS: usize = 6;

fn answers(state: &State, flawed: HistoryKind) -> Vec<(String, String)> {
    let mut said: Vec<(String, String)> = Vec::new();
    let mut say = |asked: String, answer: String| said.push((asked, answer));
    say("prefix".into(), format!("{:?}", state.prefix()));
    say("name".into(), format!("{:?}", state.name()));
    say("keys".into(), format!("{:?}", state.keys()));
    let readiness = state.readiness();
    let blockers = state.blocker_lists();
    let details = state.details_of(state.issues());
    for issue in state.issues() {
        let hydrated = issue.hydrated().unwrap();
        let key = issue.key();
        for field in Field::ALL {
            say(
                format!("{key} {field:?}"),
                format!("{:?}", issue.field(field)),
            );
        }
        say(format!("{key} uid"), issue.uid().to_string());
        say(format!("{key} labels"), format!("{:?}", issue.labels()));
        say(format!("{key} brief"), shown(state.brief(issue)));
        say(format!("{key} detail"), shown(state.detail(hydrated)));
        say(format!("{key} details_of"), shown(details.of(hydrated)));
        say(format!("{key} line"), state.line(issue));
        say(
            format!("{key} conflicts"),
            format!("{:?}", state.conflicts(hydrated)),
        );
        say(format!("{key} claim"), format!("{:?}", issue.claim()));
        say(
            format!("{key} claims"),
            format!(
                "{:?} {:?} {:?} {:?}",
                issue.claim_history(),
                issue.provisional_claims(),
                issue.lost_claims(),
                issue.stale()
            ),
        );
        let blocked = (readiness.is_blocked(issue), state.is_blocked(issue));
        say(format!("{key} blocked"), format!("{blocked:?}"));
        let keys = |issues: Vec<&crate::state::Issue>| -> Vec<String> {
            issues.iter().map(|issue| issue.key().to_owned()).collect()
        };
        say(
            format!("{key} blockers"),
            format!(
                "{:?} {:?}",
                keys(blockers.of(issue)),
                keys(state.open_blockers(issue))
            ),
        );
        say(
            format!("{key} children"),
            format!("{:?}", state.children(issue.uid())),
        );
    }
    let ready: Vec<&str> = (state.ready(ReadyScope::All).iter())
        .map(|issue| issue.key())
        .collect();
    say("ready".into(), format!("{ready:?}"));
    for edges in [Edges::WaitsFor, Edges::Blocking] {
        say(
            format!("cycles {edges:?}"),
            format!("{:?}", state.cycles(edges)),
        );
    }
    let records = state.hydrated().unwrap().export_records();
    let export: Vec<String> = records.into_iter().map(shown).collect();
    say("export".into(), export.join("\n"));
    say("renames".into(), format!("{:?}", state.renames()));
    let mut integrity: Vec<String> = (state.integrity().iter())
        .map(|row| format!("{row:?}"))
        .collect();
    if flawed == HistoryKind::Flawed {
        integrity.sort();
    }
    say("integrity".into(), integrity.join("\n"));
    let pending: BTreeSet<EventId> = state.pending().iter().copied().collect();
    say("pending".into(), format!("{pending:?}"));
    say("orphans".into(), format!("{:?}", state.orphans()));
    say("comments".into(), state.comment_count().to_string());
    say("by thread".into(), format!("{:?}", state.last_by_thread()));
    say("by owner".into(), format!("{:?}", state.last_by_owner()));
    say("chain breaks".into(), format!("{:?}", state.chain_breaks()));
    let events: Vec<EventId> = state
        .events()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    for (at, event) in events.iter().enumerate() {
        let seen: Vec<bool> = (events.iter().skip(at + 1).take(10))
            .map(|other| state.saw(*event, *other))
            .collect();
        say(
            format!("event {event}"),
            format!("{} {seen:?}", state.who(*event)),
        );
    }
    said
}

fn shown(value: impl Into<Value>) -> String {
    written(&value.into())
}

fn written(value: &Value) -> String {
    json::write(value, Format::CANONICAL).unwrap_or_else(|error| error.to_string())
}

fn delivered(records: &[Record], order: &[usize]) -> State {
    let journal = crate::projection::journal_of(order.iter().map(|at| records[*at].clone()));
    replay(journal).unwrap()
}

fn causes(record: &Record) -> Vec<String> {
    (record
        .value
        .get("deps")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter())
    .filter_map(|dep| dep.as_str().map(str::to_owned))
    .collect()
}

fn causal(records: &[Record], rng: &mut Rng) -> Vec<usize> {
    let ids: Vec<String> = (records.iter())
        .map(|record| {
            record
                .value
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let mut waiting: Vec<BTreeSet<String>> = (records.iter())
        .map(|record| {
            (causes(record).into_iter())
                .filter(|cause| ids.contains(cause))
                .collect()
        })
        .collect();
    let mut left: Vec<usize> = (0..records.len()).collect();
    let mut order = Vec::with_capacity(records.len());
    while !left.is_empty() {
        let free: Vec<usize> = (0..left.len())
            .filter(|at| waiting[left[*at]].is_empty())
            .collect();
        assert!(!free.is_empty(), "a history whose causes loop");
        let next = left.remove(free[rng.below(free.len())]);
        for wait in &mut waiting {
            wait.remove(&ids[next]);
        }
        order.push(next);
    }
    order
}

pub(crate) fn interleaved(records: &[Record], rng: &mut Rng) -> Vec<usize> {
    let mut queues: Vec<Vec<usize>> = Vec::new();
    let mut folders: Vec<&str> = Vec::new();
    for (at, record) in records.iter().enumerate() {
        if record.order == crate::journal::JournalOrder::Attempt {
            queues.push(vec![at]);
            folders.push("");
            continue;
        }
        match folders.iter().position(|folder| *folder == record.replica) {
            Some(queue) => queues[queue].push(at),
            None => {
                queues.push(vec![at]);
                folders.push(&record.replica);
            }
        }
    }
    let mut order = Vec::with_capacity(records.len());
    while !queues.is_empty() {
        let queue = rng.below(queues.len());
        order.push(queues[queue].remove(0));
        if queues[queue].is_empty() {
            queues.remove(queue);
        }
    }
    order
}

fn stored(records: &[Record]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..records.len()).collect();
    order.sort_by_key(|at| {
        let record = &records[*at];
        let attempt = record.order == crate::journal::JournalOrder::Attempt;
        let file = if attempt {
            record.origin.clone()
        } else {
            String::new()
        };
        (attempt, record.replica.clone(), file)
    });
    order
}

fn first_difference(expected: &[(String, String)], got: &[(String, String)]) -> Option<String> {
    let differs = expected.iter().zip(got).find(|(a, b)| a != b);
    match differs {
        Some(((asked, wanted), (_, given))) => Some(format!(
            "{asked}:\n  in order written: {wanted}\n  delivered: {given}"
        )),
        None if expected.len() != got.len() => {
            Some(format!("{} answers, then {}", expected.len(), got.len()))
        }
        None => None,
    }
}

#[derive(Default)]
struct Tally {
    machines: usize,
    records: usize,
    attempts: usize,
    renamed: usize,
    reported: usize,
    owned: u64,
}

fn delivered_alike(seeds: std::ops::Range<u64>, history_kind: HistoryKind) -> Tally {
    let flawed = matches!(history_kind, HistoryKind::Flawed);
    let mut tally = Tally {
        owned: BASIS,
        ..Tally::default()
    };
    for seed in seeds {
        let records = history(20_261_016 + seed, BATCHES, history_kind);
        tally.records += records.len();
        let machines: BTreeSet<&str> = records.iter().map(|r| r.replica.as_str()).collect();
        tally.machines = tally.machines.max(machines.len());
        tally.attempts += records
            .iter()
            .filter(|record| record.order == crate::journal::JournalOrder::Attempt)
            .count();
        let written: Vec<usize> = (0..records.len()).collect();
        let first = delivered(&records, &written);
        tally.renamed += first.renames().len();
        tally.reported += first.integrity().len();
        tally.owned = fnv(tally.owned, owned::answers(&first).as_bytes());
        let expected = answers(&first, history_kind);
        let mut rng = Rng::new(seed);
        let mut orders = vec![("as a store reads", stored(&records))];
        for _ in 0..ORDERS {
            if !flawed {
                orders.push(("in causal order", causal(&records, &mut rng)));
            }
            orders.push(("interleaved", interleaved(&records, &mut rng)));
        }
        for (kind, order) in orders {
            let got = answers(&delivered(&records, &order), history_kind);
            if let Some(difference) = first_difference(&expected, &got) {
                panic!("seed {seed}, {kind}: {difference}");
            }
        }
    }
    tally
}

#[test]
fn replay_answers_alike_in_any_order_the_causes_allow_and_as_a_store_reads() {
    let tally = delivered_alike(0..SEEDS, HistoryKind::Valid);
    assert_eq!(tally.machines, 3, "records of {} machines", tally.machines);
    assert!(tally.records > 1_500, "{} records", tally.records);
    assert!(tally.attempts > 200, "{} attempt records", tally.attempts);
    assert!(tally.renamed > 100, "{} renames", tally.renamed);
    assert_eq!(tally.reported, 0, "{} reported", tally.reported);
    assert_eq!(tally.owned, owned::DELIVERED, "{:#x}", tally.owned);
}

#[test]
fn replay_of_what_it_reports_answers_alike_in_any_order_that_keeps_each_journals() {
    let tally = delivered_alike(0..SEEDS, HistoryKind::Flawed);
    assert!(tally.records > 1_500, "{} records", tally.records);
    assert!(tally.reported > 200, "{} reported", tally.reported);
    assert_eq!(tally.owned, owned::DELIVERED_FLAWED, "{:#x}", tally.owned);
}

#[test]
fn stamps_follow_applied_edits_while_imports_keep_the_previous_time() {
    use crate::journal::{Journal, JournalOrder};
    use crate::json::{Fields, Object};
    use crate::testing::{creation, ordered_event, ordered_event_id, title};
    use crate::time::event_time;

    let machine = "00000001";
    let edit = || Fields::new().with("fields", title("changed"));
    let imported = edit().with("imported", true).into_object();
    let release = Fields::new()
        .with("claim", ordered_event_id(1))
        .into_object();
    let mut journal = Journal::new();
    for (mut event, branch) in [
        (
            ordered_event(1, machine, &[], "init", 1, Object::new()),
            None,
        ),
        (
            ordered_event(2, machine, &[1], "create", 2, creation("ex-1")),
            None,
        ),
        (
            ordered_event(3, machine, &[2], "set", 2, edit().into_object()),
            Some("local"),
        ),
        (
            ordered_event(4, machine, &[3], "set", 2, imported),
            Some("import"),
        ),
        (
            ordered_event(5, machine, &[4], "release", 2, release),
            Some("stale"),
        ),
        (
            ordered_event(6, machine, &[5], "set", 20, edit().into_object()),
            Some("missing"),
        ),
    ] {
        if let (Value::Object(fields), Some(branch)) = (&mut event, branch) {
            fields.insert(
                "where".into(),
                Fields::new().with("branch", branch).into_value(),
            );
        }
        journal.add(event, machine, "segment", JournalOrder::Sequenced);
    }
    let state = replay(journal).unwrap();
    assert!(state.integrity().is_empty(), "{:?}", state.integrity());
    assert_eq!(state.orphans(), &[ordered_event_id(6)]);
    assert_eq!(state.unapplied, [5, 6].map(ordered_event_id).into());
    let issue = state.issue(ordered_event_id(2)).unwrap();
    assert_eq!(issue.stale().len(), 1);
    assert_eq!(issue.updated_at(), event_time(ordered_event_id(3).millis()));
    assert_eq!(issue.where_branch().as_deref(), Some("import"));
}
