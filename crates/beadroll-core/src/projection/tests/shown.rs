use std::collections::HashMap;

use super::super::Record;
use super::hostile::journal;
use crate::event::Field;
use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::{Format, Value, from_text, write};
use crate::op::Op;
use crate::order::causal_order;
use crate::replay::replay;
use crate::state::{Issue, State, actor_label, is_text};
use crate::time::event_time;

#[derive(Debug)]
enum Shown {
    Exactly(Option<Value>),
    OneOf(Vec<Value>),
}

pub(super) fn agree(journal: &Journal, state: &State) {
    let mut journal = journal.clone();
    journal.settle();
    let (ordered, _) = causal_order(journal.settled().unwrap());
    let place: HashMap<EventId, usize> = (ordered.iter().enumerate())
        .map(|(at, id)| (*id, at))
        .collect();
    let order = Order {
        ordered: &ordered,
        place: &place,
    };
    for issue in state.issues() {
        for field in Field::ALL {
            let shown = issue.field(field);
            match model(&journal, &order, issue, field) {
                Shown::Exactly(expected) => assert_eq!(
                    shown,
                    expected.as_ref(),
                    "{} {}: {:?}",
                    issue.key(),
                    field.name(),
                    issue.registers()
                ),
                Shown::OneOf(times) => assert!(
                    shown.is_some_and(|shown| times.contains(shown)),
                    "{} {}: {shown:?} is none of {times:?}",
                    issue.key(),
                    field.name()
                ),
            }
        }
    }
}

struct Order<'a> {
    ordered: &'a [EventId],
    place: &'a HashMap<EventId, usize>,
}

fn model(journal: &Journal, order: &Order<'_>, issue: &Issue, field: Field) -> Shown {
    let uid = issue.uid();
    let made = journal.event(uid).expect("the create");
    let Op::Create(create) = made.op() else {
        panic!("{} was not made by a create", issue.key());
    };
    let given = |field: Field| {
        (create.fields.iter())
            .find(|(given, _)| *given == field)
            .map(|(_, value)| value.clone())
    };
    let registers = issue.registers();
    let latest = |field: Field| {
        let register = registers.get(&field)?;
        register.ids().map(|id| order.place[&id]).max()
    };
    let status = || {
        registers
            .get(&Field::Status)?
            .as_status()?
            .last()
            .map(|(_, entry)| entry)
    };
    let exactly = match field {
        Field::CreatedAt => given(field).or_else(|| Some(Value::from(event_time(uid.millis())))),
        Field::CreatedBy => given(field).or_else(|| {
            Some(if create.imported {
                Value::Null
            } else {
                let actor = made.actor().filter(|actor| actor.truthy());
                Value::from(actor_label(actor, made.replica()))
            })
        }),
        Field::UpdatedAt => {
            let created = given(field).unwrap_or_else(|| Value::from(event_time(uid.millis())));
            let mut times = vec![created];
            let about = crate::state::Target::Id(uid);
            for event in journal.events().values() {
                if event.issue() == Some(&about) && !event.imported() {
                    times.push(Value::from(event_time(event.id().millis())));
                }
            }
            return Shown::OneOf(times);
        }
        Field::Status => status().map(|entry| entry.status.clone()),
        Field::ClosedAt | Field::CloseReason => {
            let own = match (latest(field), latest(Field::Status)) {
                (Some(own), Some(status)) if own == status => {
                    let Op::Set(fields) = journal.events()[&order.ordered[own]].op() else {
                        panic!("only a set writes both");
                    };
                    let at = |wanted: Field| fields.iter().rposition(|(f, _)| *f == wanted);
                    at(field) > at(Field::Status)
                }
                (Some(own), status) => status.is_none_or(|status| own > status),
                (None, _) => false,
            };
            if own {
                let (_, value) = registers
                    .get(&field)
                    .and_then(|r| r.as_values())
                    .and_then(|r| r.last())
                    .expect("a value");
                (*value != Value::Null).then(|| value.clone())
            } else if field == Field::ClosedAt {
                status().and_then(|entry| entry.closed_at.clone())
            } else {
                status().and_then(|entry| entry.close_reason.clone())
            }
        }
        _ if is_text(field) => {
            let last = registers
                .get(&field)
                .and_then(|r| r.as_values())
                .and_then(|r| r.last());
            last.filter(|(id, value)| **value != Value::Null || **id == uid)
                .map(|(_, value)| value.clone())
        }
        _ => match registers.get(&field).and_then(|r| r.as_values()) {
            Some(register) if register.iter().all(|(id, _)| *id == uid) => {
                register.last().map(|(_, value)| value.clone())
            }
            Some(register) => (register.last())
                .map(|(_, value)| value.clone())
                .filter(|value| *value != Value::Null),
            None => match field {
                Field::Title => Some(Value::from("")),
                Field::Priority => Some(Value::from(2)),
                Field::IssueType => Some(Value::from("task")),
                _ => None,
            },
        },
    };
    Shown::Exactly(exactly)
}

pub(super) const FIXTURES: [(&str, &str, &str); 2] = [
    (
        "golden",
        include_str!("shown/golden.journal"),
        include_str!("shown/golden.fields"),
    ),
    (
        "fleet",
        include_str!("shown/fleet.journal"),
        include_str!("shown/fleet.fields"),
    ),
];

pub(super) fn fixture(lines: &str) -> Journal {
    let mut journal = Journal::new();
    for line in lines.lines() {
        let (file, record) = line.split_once('\t').expect("a file and a record");
        let replica = file.split('/').nth(1).expect("a machine's folder");
        let record = from_text(record).expect("a record");
        journal.add(
            record,
            replica,
            file,
            if file.ends_with(".jsonl") {
                JournalOrder::Sequenced
            } else {
                JournalOrder::Attempt
            },
        );
    }
    journal
}

fn fields(state: &State) -> String {
    let mut out = String::new();
    for issue in state.issues() {
        for field in Field::ALL {
            if let Some(value) = issue.field(field) {
                let value = write(value, Format::COMPACT).expect("a value");
                out.push_str(&format!("{}\t{}\t{value}\n", issue.key(), field.name()));
            }
        }
    }
    out
}

#[test]
fn every_field_of_the_stores_bead_built_shows_what_it_showed_and_the_model_says() {
    for (name, journal, recorded) in FIXTURES {
        let state = replay(fixture(journal)).unwrap();
        assert!(state.issues().count() > 5, "{name}");
        agree(&fixture(journal), &state);
        let shown = fields(&state);
        assert!(
            shown == recorded,
            "{name} shows otherwise than it did:\n{shown}"
        );
    }
}

pub(super) fn replayed(records: &[Record]) -> State {
    let state = replay(journal(records)).unwrap();
    agree(&journal(records), &state);
    state
}
