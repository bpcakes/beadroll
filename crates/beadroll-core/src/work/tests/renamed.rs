use super::super::Work;
use super::{MACHINE, grows_linearly, key};
use crate::journal::{Journal, JournalOrder};
use crate::json::{Object, Value};
use crate::replay::replay;
use crate::testing::{dependency, imported, ordered_event};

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
    let (op, data) = match key {
        Some(key) => {
            let links = awaited
                .into_iter()
                .map(|name| Value::from(dependency(&name, Some("blocks"))))
                .collect();
            ("create", imported(key, &[], links))
        }
        None => (
            "init",
            crate::json::Fields::new()
                .with("prefix", "ex")
                .into_object(),
        ),
    };
    ordered_event(n, machine, after.as_slice(), op, n, data)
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
        ordered_event(n, MACHINE, &[n - 1], "create", n, data),
        MACHINE,
        "",
        JournalOrder::Sequenced,
    );
    let copy = |n: u64, deps: &[u64]| {
        let mut data = Object::new();
        data.insert("key".into(), Value::from("ex-1.1"));
        data.insert("imported".into(), Value::from(true));
        ordered_event(n, OTHER, deps, "create", n, data)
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
            ordered_event(n, MACHINE, &[first], "dep_remove", waits, data),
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
