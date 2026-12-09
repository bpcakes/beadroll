use super::actor_label;
use crate::id::EventId;
use crate::json::{Fields, Object, Value};
use crate::op::OpName;
use crate::state::{Integrity, Stale, Target, Unconfirmed};
use crate::time::event_time;

#[test]
fn an_actor_that_names_nobody_is_the_machines_human() {
    let empty = Value::Object(Box::default());
    for actor in [
        None,
        Some(&Value::Bool(false)),
        Some(&Value::from("")),
        Some(&empty),
    ] {
        assert_eq!(actor_label(actor, "m"), "human@m", "{actor:?}");
    }
    let mut named = Object::new();
    named.insert("agent".into(), Value::from("codex"));
    named.insert("thread".into(), Value::from("t1"));
    assert_eq!(actor_label(Some(&Value::from(named)), "m"), "codex:t1@m");
}

#[test]
fn stale_unconfirmed_and_integrity_entries_derive_json_fields_from_typed_ids() {
    let event = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let claim = EventId::parse("01950000-0002-7000-8000-000000000002").unwrap();
    let at = event_time(event.millis());

    let integrity = Integrity {
        event: Some(event),
        issue: Some("ex-1".to_owned()),
        problem: "problem".to_owned(),
        origin: None,
    };
    assert_eq!(integrity.to_value(), integrity.clone().into_value());
    assert_eq!(
        integrity.into_value(),
        Fields::new()
            .with("event", event.to_string())
            .with("issue", "ex-1")
            .with("problem", "problem")
            .into_object()
    );

    let stale = Stale {
        op: OpName::Close,
        by: "human@m".into(),
        event,
        claim: Some(Target::Id(claim)),
    };
    assert_eq!(stale.at(), at);
    assert_eq!(stale.to_value(), stale.clone().into_value());
    assert_eq!(
        stale.into_value(),
        Fields::new()
            .with("op", "close")
            .with("by", "human@m")
            .with("at", at.as_str())
            .with("claim", claim.to_string())
            .into_object()
    );

    let unconfirmed = Unconfirmed {
        event,
        op: OpName::Release,
        by: "human@m".to_owned(),
        where_: None,
    };
    assert_eq!(unconfirmed.at(), at);
    assert_eq!(
        unconfirmed.into_value(),
        Fields::new()
            .with("event", event.to_string())
            .with("op", "release")
            .with("by", "human@m")
            .with("at", at)
            .into_object()
    );
}
