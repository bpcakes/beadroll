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

#[test]
fn content_sums_and_texts_generations_preserve_bytes_and_ended_claims_render_ending_names() {
    use crate::json::Int;
    use crate::state::{Claim, ClaimEnding, ContentSum, Ended, EndedClaim, TextsGeneration};

    let raw = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let sum = ContentSum::from_bytes(raw);
    assert_eq!(*sum.as_bytes(), raw);
    assert_eq!(sum.into_bytes(), raw);
    assert_eq!(ContentSum::default(), ContentSum::ZERO);
    assert_ne!(ContentSum::of(b"alpha"), ContentSum::of(b"beta"));

    let generation = TextsGeneration::from_bytes(raw);
    assert_eq!(*generation.as_bytes(), raw);
    assert_eq!(generation.into_bytes(), raw);
    assert_eq!(TextsGeneration::default(), TextsGeneration::ZERO);
    assert_ne!(TextsGeneration::of(b"alpha"), TextsGeneration::of(b"beta"));

    let claim_id = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let ending_id = EventId::parse("01950000-0002-7000-8000-000000000002").unwrap();
    for how in ClaimEnding::ALL {
        let ended = EndedClaim {
            claim: Claim {
                id: claim_id,
                owner: "human@m".into(),
                machine: "m".into(),
                agent: None,
                thread: None,
                generation: Int::from(1),
                mode: "online".into(),
                where_: None,
                assignee_before: Value::Null,
            },
            ending: ending_id,
            ended_by: "human@m".into(),
            how,
            reason: None,
        };
        assert_eq!(
            ended.ending(),
            Ended {
                by: "human@m".into(),
                how,
            }
        );
        assert_eq!(
            ended.to_value().get("how"),
            Some(&Value::from(how.as_str()))
        );
    }
}

#[test]
fn a_text_place_requires_the_whole_range_in_the_file() {
    use super::{ContentSum, TextPlace};

    let mut place = TextPlace {
        at: 1,
        len: 2,
        sum: ContentSum::of(b"bc"),
    };
    assert_eq!(place.bytes_in(b"abc"), Some(&b"bc"[..]));
    assert_eq!(place.bytes_in(b"ab"), None);
    place.at = u64::MAX;
    assert_eq!(place.bytes_in(b"abc"), None);
    place.at = 3;
    place.len = 0;
    assert_eq!(place.bytes_in(b"abc"), Some(&b""[..]));
}

#[test]
fn each_checksum_pass_hashes_the_whole_input_with_its_own_prefix_in_order() {
    use super::{ContentSum, TextsGeneration};
    use std::hash::{DefaultHasher, Hasher as _};
    let bytes: Vec<_> = (0..=255).collect();
    for end in 0..=bytes.len() {
        let bytes = &bytes[..end];
        let reference: Vec<_> = [0, 1]
            .into_iter()
            .flat_map(|start| {
                let mut hasher = DefaultHasher::new();
                hasher.write_u8(start);
                hasher.write(bytes);
                hasher.finish().to_le_bytes()
            })
            .collect();
        let [first, second] = ContentSum::passes(bytes);
        let high = second();
        let sum = ContentSum::from_passes(first(), high);
        assert_eq!(sum.as_bytes().as_slice(), reference);
        assert_eq!(sum, ContentSum::of(bytes));
        assert_eq!(sum.as_bytes(), TextsGeneration::of(bytes).as_bytes());
    }
}
