mod awaiting;
mod degree;
mod edges;
mod finished;
mod import;
mod renamed;

use beadroll_test_support::readiness::key;

use super::{Work, counted};
use crate::journal::{Journal, JournalOrder};
use crate::json::{Fields, Object, Value};
use crate::projection::{Extended, Projection, Record, project};
use crate::replay::replay;
use crate::state::State;
use crate::testing::{dependencies, imported, ordered_event};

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

use beadroll_test_support::events::ordered_id as id;

const MACHINE: &str = "a";

fn blockers(numbers: impl Iterator<Item = usize>) -> Vec<(String, &'static str)> {
    numbers.map(|n| (key(n), "blocks")).collect()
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
        let previous = (n > 1).then_some(n - 1);
        self.events.push(ordered_event(
            n,
            MACHINE,
            previous.as_slice(),
            op,
            issue.unwrap_or(n),
            data,
        ));
        n
    }

    fn create(&mut self, key: &str, linked: &[(String, &str)], labels: &[&str]) -> u64 {
        let deps = dependencies(linked.iter().map(|(key, kind)| (key.as_str(), *kind)));
        let data = imported(key, labels, deps);
        self.add("create", None, data)
    }

    fn remove_named(&mut self, issue: u64, key: String, kind: &str) {
        let data = Fields::new().with("key", key).with("type", kind);
        self.add("dep_remove", Some(issue), data.into_object());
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
