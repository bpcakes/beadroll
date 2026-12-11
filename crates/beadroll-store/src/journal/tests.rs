use super::*;

use beadroll_core::json::Object;

#[test]
fn events_encode_alike_given_by_value_or_by_reference() {
    let events: Vec<Value> = (1..=3)
        .map(|n| {
            let mut event = Object::new();
            event.insert("v".into(), Value::from(1));
            event.insert("op".into(), Value::from("comment"));
            event.insert("text".into(), Value::from(format!("line {n}: \u{e9}\n")));
            Value::from(event)
        })
        .collect();
    let by_reference = encode_events(&events).unwrap();
    assert_eq!(by_reference.iter().filter(|b| **b == b'\n').count(), 3);
    assert_eq!(encode_events(events).unwrap(), by_reference);
}
