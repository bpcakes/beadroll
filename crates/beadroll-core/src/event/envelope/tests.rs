use super::*;
use crate::json::{Format, MAX_DEPTH, parse, write};

fn both_ways(text: &str) -> Envelope {
    let as_line: Envelope = serde_json::from_slice(text.as_bytes()).unwrap();
    let as_value = Envelope::from_value(parse(text.as_bytes()).unwrap().value);
    assert_eq!(as_line, as_value, "{text}");
    as_line
}

const ID: &str = "01a11621-e285-7398-ab1c-b9af4864eaa2";
const OTHER: &str = "01a11621-e285-7398-ab1c-b9af4864eaa3";

#[test]
fn every_member_is_read_as_the_value_reads_it() {
    let text = format!(
        r#"{{"v": 1, "id": "{ID}", "replica": "a", "deps": ["{OTHER}"], "actor": {{"agent": "x"}}, "op": "set", "issue": "{ID}", "data": {{"fields": {{"title": "t"}}}}, "where": {{"branch": "main"}}, "extra": [1, {{}}]}}"#
    );
    let read = both_ways(&text);
    assert!(read.object);
    assert_eq!(read.id, EventId::parse(ID));
    assert_eq!(read.op.as_deref(), Some("set"));
    assert_eq!(read.replica.as_deref(), Some("a"));
    assert_eq!(read.deps, [EventId::parse(OTHER).unwrap()]);
    assert!(read.deps_valid);
    assert_eq!(read.v, Some(Value::from(1)));
    assert_eq!(read.issue, Text::Str(ID.to_owned()));
    assert_eq!(
        read.data.as_object().and_then(|d| d.get("fields")),
        parse(br#"{"title": "t"}"#).ok().map(|p| p.value).as_ref()
    );
    assert_eq!(
        read.actor,
        parse(br#"{"agent": "x"}"#).ok().map(|p| p.value)
    );
    assert_eq!(
        read.place,
        parse(br#"{"branch": "main"}"#).ok().map(|p| p.value)
    );
    assert_eq!(read.problem(), None);
    assert_eq!(read.payload_problem(), None);
}

#[test]
fn members_of_other_kinds_are_noted_not_kept() {
    let read = both_ways(
        r#"{"id": 5, "op": null, "replica": [1, 2], "deps": {"a": [1]}, "data": "x", "issue": {"k": null}, "v": "1"}"#,
    );
    assert!(read.object);
    assert_eq!(read.id, None);
    assert_eq!(read.op, None);
    assert_eq!(read.replica, None);
    assert!(read.deps.is_empty() && !read.deps_valid);
    assert_eq!(read.data, Data::Other);
    assert_eq!(read.issue, Text::Other);
    for scalar in [r#""x""#, "null", "true", "-1", "1", "1.5"] {
        let deps = both_ways(&format!(r#"{{"deps": {scalar}}}"#));
        assert!(deps.deps.is_empty() && !deps.deps_valid, "{scalar}");
    }
    assert_eq!(read.v, Some(Value::from("1")));
    let read = both_ways(r#"{"deps": [true, 1.5, null, "x"], "issue": null, "data": null}"#);
    assert!(!read.deps_valid);
    assert_eq!(read.issue, Text::Null);
    assert_eq!(read.data, Data::Null);
    assert_eq!(read.problem().as_deref(), Some("id is not a UUID"));
}

#[test]
fn the_ids_among_the_deps_are_kept_when_another_item_is_not_one() {
    let read = both_ways(&format!(r#"{{"deps": ["{ID}", 7, "{OTHER}"]}}"#));
    assert_eq!(
        read.deps,
        [EventId::parse(ID).unwrap(), EventId::parse(OTHER).unwrap()]
    );
    assert!(!read.deps_valid);
}

#[test]
fn escaped_ids_and_invalid_elements_preserve_dependency_order_and_multiplicity() {
    let escaped = ID.replace('-', r"\u002d");
    let read = both_ways(&format!(
        r#"{{"id": "bad", "id": "{escaped}", "op": "s\u0065t", "replica": "m\u00e9", "deps": ["{escaped}", null, [1], {{"x": true}}, "{OTHER}", "{ID}"]}}"#
    ));
    let id = EventId::parse(ID).unwrap();
    assert_eq!(read.id, Some(id));
    assert_eq!(read.op.as_deref(), Some("set"));
    assert_eq!(read.replica.as_deref(), Some("mé"));
    assert_eq!(read.deps, [id, EventId::parse(OTHER).unwrap(), id]);
    assert!(!read.deps_valid);
}

#[test]
fn a_line_that_is_no_object_is_no_event() {
    for text in [
        "[1, 2]",
        "\"x\"",
        "null",
        "true",
        "7",
        "-1.5",
        "18446744073709551615",
    ] {
        let read = both_ways(text);
        assert!(!read.object, "{text}");
        assert_eq!(
            read.problem().as_deref(),
            Some("event is not an object"),
            "{text}"
        );
    }
}

#[test]
fn a_repeated_member_keeps_its_last_value() {
    let read = both_ways(&format!(
        r#"{{"id": "{ID}", "id": "x", "op": 1, "op": "set", "deps": [1], "deps": []}}"#
    ));
    assert_eq!(read.id, None);
    assert_eq!(read.op.as_deref(), Some("set"));
    assert!(read.deps.is_empty() && read.deps_valid);
}

#[test]
fn an_envelope_read_from_a_value_is_the_one_read_from_its_line() {
    let texts = [
        format!(
            r#"{{"v": true, "id": "{ID}", "replica": "mé", "deps": [], "actor": null, "op": "claim", "issue": null, "data": {{"generation": 3, "mode": "offline", "x": [1, {{"y": 2.5}}]}}, "where": null, "where": {{"commit": "c"}}}}"#
        ),
        r#"{"v": 1.0, "data": {"a": {"b": {"c": [[[]]]}}, "a": 1}, "unknown": {"deep": [1, 2]}}"#
            .to_owned(),
        r#"{}"#.to_owned(),
    ];
    for text in texts {
        let read = both_ways(&text);
        let written = write(&parse(text.as_bytes()).unwrap().value, Format::COMPACT).unwrap();
        assert_eq!(both_ways(&written), read, "{text}");
    }
}

#[test]
fn a_line_nested_too_deep_is_refused_wherever_the_nesting_is() {
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    let (deep, fine) = (nested(MAX_DEPTH), nested(MAX_DEPTH - 1));
    let lines = [
        format!(r#"{{"unknown": {deep}}}"#),
        format!(r#"{{"id": {deep}}}"#),
        format!(r#"{{"deps": [{deep}]}}"#),
        format!(r#"{{"issue": {deep}}}"#),
        format!(r#"{{"deps": {{"a": {deep}}}}}"#),
        format!(r#"{{"data": {{"a": {deep}}}}}"#),
        format!(r#"{{"actor": {{"a": {deep}}}}}"#),
        deep.clone(),
        format!(r#"{{"unknown": {fine}}}"#),
        format!(r#"{{"issue": {fine}}}"#),
        format!(r#"{{"id": 1, "unknown": {fine}}}"#),
    ];
    for line in lines {
        let as_value = parse(line.as_bytes()).is_ok();
        let as_envelope = crate::json::deserialize::<Envelope>(line.as_bytes()).is_ok();
        assert_eq!(as_value, as_envelope, "{line}");
    }
    assert!(parse(format!(r#"{{"unknown": {deep}}}"#).as_bytes()).is_err());
    assert!(parse(format!(r#"{{"unknown": {fine}}}"#).as_bytes()).is_ok());
}
