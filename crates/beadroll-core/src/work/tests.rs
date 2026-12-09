mod awaiting;
mod degree;
mod edges;
mod finished;
mod import;
mod renamed;

use super::{Work, counted};
use crate::journal::{Journal, JournalOrder};
use crate::json::{Object, Value};
use crate::projection::{Extended, Projection, Record, project};
use crate::replay::replay;
use crate::state::State;

const SMALL: usize = 250;

const LARGER: usize = 8;

const GROWTH: usize = 2 * LARGER;

fn grows_linearly<T>(
    what: &str,
    work: &[Work],
    build: impl Fn(usize) -> T,
    mut call: impl FnMut(T),
) {
    let sizes = [SMALL, LARGER * SMALL];
    let [small, large] = sizes.map(|size| {
        let input = build(size);
        counted(|| call(input)).1
    });
    for &work in work {
        let (small, large) = (small.of(work), large.of(work));
        assert!(
            large <= GROWTH * small.max(1),
            "{what}: {small} of {work:?} on {}, {large} on {}, more than {GROWTH} times as much",
            sizes[0],
            sizes[1],
        );
    }
}

fn id(n: u64) -> String {
    beadroll_test_support::events::id_at(1_790_000_000_000 + n, n)
}

const MACHINE: &str = "a";

fn key(n: usize) -> String {
    format!("ex-{n}")
}

struct History {
    events: Vec<Value>,
}

impl History {
    fn new() -> History {
        let mut history = History { events: Vec::new() };
        let mut data = Object::new();
        data.insert("prefix".into(), Value::from("ex"));
        history.add("init", None, data);
        history
    }

    fn add(&mut self, op: &str, issue: Option<u64>, data: Object) -> u64 {
        let n = self.events.len() as u64 + 1;
        let mut event = Object::new();
        event.insert("v".into(), Value::from(1));
        event.insert("id".into(), Value::from(id(n)));
        event.insert("replica".into(), Value::from(MACHINE));
        let deps = (n > 1)
            .then(|| Value::from(id(n - 1)))
            .into_iter()
            .collect();
        event.insert("deps".into(), Value::Array(deps));
        event.insert("op".into(), Value::from(op));
        event.insert("issue".into(), Value::from(id(issue.unwrap_or(n))));
        event.insert("data".into(), Value::from(data));
        self.events.push(Value::from(event));
        n
    }

    fn create(&mut self, key: &str, linked: &[(String, &str)], labels: &[&str]) -> u64 {
        let mut fields = Object::new();
        fields.insert("title".into(), Value::from(key));
        let mut data = Object::new();
        data.insert("key".into(), Value::from(key));
        data.insert("fields".into(), Value::from(fields));
        data.insert("imported".into(), Value::from(true));
        if !labels.is_empty() {
            let labels = labels.iter().map(|label| Value::from(*label)).collect();
            data.insert("labels".into(), Value::Array(labels));
        }
        if !linked.is_empty() {
            let deps = (linked.iter())
                .map(|(named, kind)| Value::from(dependency(named, kind)))
                .collect();
            data.insert("dangling".into(), Value::Array(deps));
        }
        self.add("create", None, data)
    }

    fn journal(&self) -> Journal {
        let mut journal = Journal::new();
        for event in &self.events {
            journal.add(event.clone(), MACHINE, "", JournalOrder::Sequenced);
        }
        journal
    }

    fn state(&self) -> State {
        replay(self.journal()).unwrap()
    }

    fn projection(&self) -> Projection {
        project(self.journal()).unwrap()
    }

    fn after(&self, held: usize) -> Vec<Record> {
        (self.events[held..].iter())
            .map(|value| Record {
                value: value.clone(),
                replica: MACHINE.to_owned(),
                origin: String::new(),
                order: JournalOrder::Sequenced,
            })
            .collect()
    }
}

fn dependency(key: &str, kind: &str) -> Object {
    let mut dep = Object::new();
    dep.insert("depends_on_id".into(), Value::from(key));
    dep.insert("type".into(), Value::from(kind));
    dep
}

fn one_at_a_time(mut projection: Projection, records: Vec<Record>) -> Projection {
    for record in records {
        projection = applied(projection, vec![record]);
    }
    projection
}

fn applied(projection: Projection, records: Vec<Record>) -> Projection {
    match projection.extend(records).unwrap() {
        Extended::Applied(extended) => *extended,
        Extended::Replay => panic!("the guard's own events are declined"),
    }
}
