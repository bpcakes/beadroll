use beadroll_core::event::Field;
use beadroll_core::json::Value;
use beadroll_core::query::sort_for_listing;
use beadroll_core::state::Issue;
use beadroll_test_support::json;

use super::properties::fixture::{Fixture, fields};

fn reference(items: &mut [&Issue]) {
    let created = |issue: &Issue| {
        issue
            .hydrated()
            .unwrap()
            .get(Field::CreatedAt)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    items.sort_by(|a, b| {
        (a.priority().cmp(&b.priority()))
            .then_with(|| created(a).cmp(&created(b)))
            .then_with(|| a.key().cmp(b.key()))
    });
}

fn keys(items: &[&Issue]) -> Vec<String> {
    items.iter().map(|issue| issue.key().to_owned()).collect()
}

#[test]
fn small_and_large_listings_keep_the_same_order_at_every_length() {
    let mut fixture = Fixture::new();
    for n in 0..64 {
        let uid = fixture.create(&format!("au-{}", 64 - n));
        let last = fixture.last();
        fixture.event(
            "set",
            Some(&uid),
            "seed",
            &[&last],
            fields(Field::Priority, json!(n % 5)),
        );
    }
    let state = fixture.state();
    let mut all: Vec<_> = state.issues().collect();
    all.reverse();
    for n in 0..=all.len() {
        let mut actual = all[..n].to_vec();
        let mut expected = actual.clone();
        reference(&mut expected);
        sort_for_listing(&mut actual);
        assert_eq!(keys(&actual), keys(&expected), "length {n}");
    }
}

#[test]
fn issues_are_listed_by_priority_then_creation_in_whatever_order_they_come() {
    let mut f = Fixture::new();
    for (n, priority) in [2, 0, 1, 2, 0, 3, 1, 2, 0, 1, 2, 4].into_iter().enumerate() {
        let uid = f.create(&format!("au-{}", 20 - n));
        let last = f.last();
        f.event(
            "set",
            Some(&uid),
            "seed",
            &[&last],
            fields(Field::Priority, json!(priority)),
        );
    }
    let st = f.state();
    let all: Vec<&Issue> = st.issues().collect();
    let mut wanted = all.clone();
    reference(&mut wanted);
    assert_ne!(keys(&wanted), keys(&all));
    assert_eq!(
        wanted.first().map(|i| i.priority().to_string()).as_deref(),
        Some("0")
    );
    for rotation in 0..all.len() {
        for reversed in [false, true] {
            let mut given = all.clone();
            given.rotate_left(rotation);
            if reversed {
                given.reverse();
            }
            sort_for_listing(&mut given);
            assert_eq!(
                keys(&given),
                keys(&wanted),
                "rotated by {rotation}, reversed: {reversed}"
            );
        }
    }
}
