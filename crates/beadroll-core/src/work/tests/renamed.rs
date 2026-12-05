use super::super::Work;
use super::{MACHINE, grows_linearly, id, key};
use crate::journal::{Journal, JournalOrder};
use crate::json::{Object, Value};
use crate::projection::tests::hostile;
use crate::replay::replay;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dependencies {
    Absent,
    Waiting,
}

const OTHER: &str = "b";

fn event(
    n: u64,
    machine: &str,
    after: Option<u64>,
    key: Option<&str>,
    awaited: Option<String>,
) -> Value {
    let mut data = Object::new();
    match key {
        None => data.insert("prefix".into(), Value::from("ex")),
        Some(key) => {
            let mut fields = Object::new();
            fields.insert("title".into(), Value::from(key));
            data.insert("key".into(), Value::from(key));
            data.insert("fields".into(), Value::from(fields));
            data.insert("imported".into(), Value::from(true))
        }
    };
    if let Some(awaited) = awaited {
        let mut dep = Object::new();
        dep.insert("depends_on_id".into(), Value::from(awaited));
        dep.insert("type".into(), Value::from("blocks"));
        data.insert("dangling".into(), Value::Array(vec![Value::from(dep)]));
    }
    let mut event = Object::new();
    event.insert("v".into(), Value::from(1));
    event.insert("id".into(), Value::from(id(n)));
    event.insert("replica".into(), Value::from(machine));
    let deps = after.map(|after| Value::from(id(after)));
    event.insert("deps".into(), Value::Array(deps.into_iter().collect()));
    event.insert("op".into(), Value::from(key.map_or("init", |_| "create")));
    event.insert("issue".into(), Value::from(id(n)));
    event.insert("data".into(), Value::from(data));
    Value::from(event)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keys {
    Plain,
    Numbered,
}

fn minted_twice(issues: usize, keys: Keys, waiting: Dependencies) -> Journal {
    let named = |n: usize| match keys {
        Keys::Plain => key(n),
        Keys::Numbered => format!("ex-1.{n}"),
    };
    let mut journal = Journal::new();
    journal.add(
        event(1, MACHINE, None, None, None),
        MACHINE,
        "",
        JournalOrder::Sequenced,
    );
    for (turn, machine) in [MACHINE, OTHER].into_iter().enumerate() {
        for n in 1..=issues {
            let number = (turn * issues + n) as u64 + 1;
            let after = if n == 1 { 1 } else { number - 1 };
            let awaited = (waiting == Dependencies::Waiting && turn == 0).then(|| match keys {
                Keys::Plain => format!("gone-{n}"),
                Keys::Numbered => named(issues + n),
            });
            let created = event(number, machine, Some(after), Some(&named(n)), awaited);
            journal.add(created, machine, "", JournalOrder::Sequenced);
        }
    }
    journal
}

#[test]
fn renaming_every_copy_of_keys_two_machines_minted_reads_a_bounded_number_of_keys() {
    for keys in [Keys::Plain, Keys::Numbered] {
        for waiting in [false, true] {
            grows_linearly(
                &format!(
                    "replaying two machines' creates of the same keys, {keys:?}, waiting: \
                     {waiting}"
                ),
                &[Work::Key, Work::Waiting],
                |issues| {
                    (
                        minted_twice(
                            issues,
                            keys,
                            if waiting {
                                Dependencies::Waiting
                            } else {
                                Dependencies::Absent
                            },
                        ),
                        issues,
                    )
                },
                |(journal, issues)| {
                    let state = replay(journal).unwrap();
                    assert_eq!(state.issues().count(), 2 * issues);
                    assert_eq!(state.renames().len(), issues);
                    if keys == Keys::Numbered {
                        let past = if waiting { 2 * issues } else { issues };
                        for (n, rename) in (1..).zip(state.renames()) {
                            assert_eq!(rename.to, format!("ex-1.{}", past + n));
                        }
                    }
                },
            );
        }
    }
}

fn doing(n: u64, machine: &str, deps: &[u64], op: &str, issue: u64, data: Object) -> Value {
    let deps: Vec<u128> = deps.iter().map(|dep| u128::from(*dep)).collect();
    hostile::event(n.into(), machine, &deps, op, issue.into(), data)
}

fn taken_back_one_at_a_time(issues: usize) -> Journal {
    let mut journal = Journal::new();
    journal.add(
        event(1, MACHINE, None, None, None),
        MACHINE,
        "",
        JournalOrder::Sequenced,
    );
    let mut n = 1;
    for number in 1..=issues {
        n += 1;
        journal.add(
            event(
                n,
                MACHINE,
                Some(n - 1),
                Some(&format!("ex-1.{number}")),
                None,
            ),
            MACHINE,
            "",
            JournalOrder::Sequenced,
        );
    }
    let named = (issues + 1..=2 * issues).map(|number| {
        let mut dep = Object::new();
        dep.insert(
            "depends_on_id".into(),
            Value::from(format!("ex-1.{number}")),
        );
        Value::from(dep)
    });
    let mut data = Object::new();
    data.insert("key".into(), Value::from("ex-y"));
    data.insert("imported".into(), Value::from(true));
    data.insert("dangling".into(), Value::Array(named.collect()));
    n += 1;
    let (waits, mut first) = (n, n);
    journal.add(
        doing(n, MACHINE, &[n - 1], "create", n, data),
        MACHINE,
        "",
        JournalOrder::Sequenced,
    );
    let copy = |n: u64, deps: &[u64]| {
        let mut data = Object::new();
        data.insert("key".into(), Value::from("ex-1.1"));
        data.insert("imported".into(), Value::from(true));
        doing(n, OTHER, deps, "create", n, data)
    };
    n += 1;
    let mut second = n;
    journal.add(copy(n, &[1]), OTHER, "", JournalOrder::Sequenced);
    for number in issues + 1..=2 * issues {
        n += 1;
        let mut data = Object::new();
        data.insert("key".into(), Value::from(format!("ex-1.{number}")));
        data.insert("type".into(), Value::Null);
        journal.add(
            doing(n, MACHINE, &[first], "dep_remove", waits, data),
            MACHINE,
            "",
            JournalOrder::Sequenced,
        );
        first = n;
        n += 1;
        journal.add(
            copy(n, &[second, first]),
            OTHER,
            "",
            JournalOrder::Sequenced,
        );
        second = n;
    }
    journal
}

#[test]
fn a_copy_of_a_numbered_key_taken_back_inside_a_run_reads_a_bounded_number_of_keys() {
    grows_linearly(
        "replaying a copy after each key an import waited for is taken back",
        &[Work::Key, Work::Waiting],
        |issues| (taken_back_one_at_a_time(issues), issues),
        |(journal, issues)| {
            let state = replay(journal).unwrap();
            assert_eq!(state.renames().len(), issues + 1);
            let (first, rest) = state.renames().split_first().unwrap();
            assert_eq!(first.to, format!("ex-1.{}", 2 * issues + 1));
            for (n, rename) in (1..).zip(rest) {
                assert_eq!(rename.to, format!("ex-1.{}", issues + n));
            }
        },
    );
}
