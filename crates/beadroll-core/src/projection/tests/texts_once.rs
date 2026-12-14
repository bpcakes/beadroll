use super::super::{Projection, Record, project};
use super::fixture::{HERE, THERE, at, event_id, journal};
use super::shown::replayed;
use crate::event::Field;
use crate::json::{Object, Value};
use crate::state::State;

fn describe(n: u128, replica: &str, deps: &[u128], value: Value) -> Record {
    let mut fields = Object::new();
    fields.insert("description".into(), value);
    let mut data = Object::new();
    data.insert("fields".into(), Value::from(fields));
    at(n, replica, deps, "set", 2, data)
}

fn created(description: Option<Value>) -> Vec<Record> {
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from("described"));
    if let Some(description) = description {
        fields.insert("description".into(), description);
    }
    let mut create = Object::new();
    create.insert("key".into(), Value::from("pr-a1"));
    create.insert("fields".into(), Value::from(fields));
    vec![
        at(1, HERE, &[], "init", 1, Object::new()),
        at(2, HERE, &[1], "create", 2, create),
    ]
}

fn description(state: &State) -> Option<Value> {
    let uid = event_id(2);
    let issue = state.issue(uid).unwrap();
    issue.field(Field::Description).cloned()
}

fn both(records: &[Record]) -> (State, State) {
    let replayed = replayed(records);
    let (encoded, _) = project(journal(records)).unwrap().encode(0);
    let mut projection = Projection::decode(encoded.clone()).unwrap();
    super::read_in(projection.state_mut(), &encoded.texts, None);
    (replayed, projection.state().clone())
}

#[test]
fn a_long_text_is_held_once_and_written_once() {
    let text = "d".repeat(100_000);
    let mut records = created(Some(Value::from(text.as_str())));
    let state = replayed(&records);
    let issue = state.issue(event_id(2)).unwrap();
    let register = issue.registers().values(Field::Description).unwrap();
    assert_eq!(
        register.last().map(|(_, value)| value),
        issue.field(Field::Description)
    );
    assert_eq!(description(&state), Some(Value::from(text.as_str())));
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    assert!(encoded.texts.len() < 101_000, "{}", encoded.texts.len());
    records.push(describe(3, HERE, &[2], Value::from("e".repeat(100_000))));
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    assert!(encoded.texts.len() < 101_000, "{}", encoded.texts.len());
}

#[test]
fn a_long_field_shows_what_replay_always_showed() {
    let (replayed, projected) = both(&created(None));
    assert_eq!(description(&replayed), None);
    assert_eq!(description(&projected), None);
    let mut records = created(Some(Value::Null));
    let (replayed, projected) = both(&records);
    assert_eq!(description(&replayed), Some(Value::Null));
    assert_eq!(description(&projected), Some(Value::Null));
    records.push(describe(3, HERE, &[2], Value::from("x")));
    let (replayed, projected) = both(&records);
    assert_eq!(description(&replayed), Some(Value::from("x")));
    assert_eq!(description(&projected), Some(Value::from("x")));
    records.push(describe(4, HERE, &[3], Value::Null));
    let (replayed, projected) = both(&records);
    assert_eq!(description(&replayed), None);
    assert_eq!(description(&projected), None);
    records.push(describe(5, HERE, &[4], Value::from("here")));
    records.push(describe(6, THERE, &[4], Value::from("there")));
    let (replayed, projected) = both(&records);
    assert_eq!(description(&replayed), Some(Value::from("there")));
    assert_eq!(description(&projected), Some(Value::from("there")));
    let issue = replayed.issue(event_id(2)).unwrap();
    assert_eq!(replayed.conflicts(issue.hydrated().unwrap()).len(), 1);
}
