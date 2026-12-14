use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_test_support::events::{Event, id, journal};
use beadroll_test_support::json;

fn tracker(init: Option<Value>, key: &str) -> State {
    let mut events = Vec::new();
    if let Some(data) = init {
        events.push(Event::new(&id(0), "init").data(data).json());
    }
    let create = Event::new(&id(1), "create").data(json!({"key": key, "fields": {"title": "one"}}));
    let create = if events.is_empty() {
        create
    } else {
        create.deps(&[&id(0)])
    };
    events.push(create.json());
    replay(journal(&events)).unwrap()
}

#[track_caller]
fn assert_prefix(init: Option<Value>, prefix: &str) {
    let key = format!("{prefix}-one");
    let state = tracker(init, &key);
    assert_eq!(state.key_prefix(), prefix);
    assert_eq!(
        state.resolve("one").map(|issue| issue.key()),
        Some(key.as_str())
    );
    let minted = state.mint_key(EventId::from_u128(2), None).unwrap();
    assert!(minted.starts_with(&format!("{prefix}-")), "{minted}");
}

#[test]
fn a_bare_suffix_resolves_under_the_prefix_init_named() {
    assert_prefix(Some(json!({"prefix": "ex"})), "ex");
}

#[test]
fn a_prefix_that_is_not_text_is_rendered_as_str_of_renders_it() {
    assert_prefix(Some(json!({"prefix": 5})), "5");
}

#[test]
fn a_tracker_no_init_named_keys_its_issues_under_none() {
    assert_prefix(None, "None");
}
