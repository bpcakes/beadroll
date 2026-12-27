mod admission;
mod prepared;

use std::collections::BTreeSet;
use std::sync::Arc;

use super::*;
use crate::journal::JournalOrder;
use crate::json::{self, Format, parse};
use crate::projection::Record;
use crate::projection::tests::{HistoryKind, history};

use crate::testing::{journal_event_id as eid, journal_id as id};

fn line(n: u64, op: &str, issue: Option<u64>, data: &str) -> String {
    let event = id(n);
    let issue = issue.map_or_else(|| event.clone(), id);
    format!(
        r#"{{"v":1,"id":"{event}","replica":"a","deps":[],"actor":{{"agent":"t"}},"op":"{op}","issue":"{issue}","data":{data}}}"#
    )
}

fn segment(lines: &[&str]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|l| format!("{l}\n").into_bytes())
        .collect()
}

fn problems(journal: &Journal) -> Vec<(String, String)> {
    (journal.invalid.iter())
        .map(|p| (p.origin.clone(), p.problem.clone()))
        .collect()
}

fn same_journal(a: &Journal, b: &Journal) {
    assert_eq!(a.counter, b.counter);
    assert_eq!(a.raw, b.raw);
    assert_eq!(a.settled, b.settled);
    assert!(a.events.iter().eq(b.events.iter()));
    assert!(a.order.iter().eq(b.order.iter()));
    assert_eq!(a.unplaced, b.unplaced);
    assert_eq!(a.invalid, b.invalid);
    assert!(a.quarantined.iter().eq(b.quarantined.iter()));
}

fn both_ways(records: &[Record]) -> Parts {
    let origins: Vec<&str> = {
        let mut seen = BTreeSet::new();
        (records.iter().map(|r| r.origin.as_str()))
            .filter(|origin| seen.insert(*origin))
            .collect()
    };
    let mut values = Journal::new();
    let mut lines = values.clone();
    for origin in origins {
        let of_file: Vec<&Record> = records.iter().filter(|r| r.origin == origin).collect();
        let replica = &of_file[0].replica;
        let order = of_file[0].order;
        let mut text = Vec::new();
        for record in &of_file {
            assert_eq!(record.order, order);
            values.add(record.value.clone(), replica, origin, order);
            text.extend(
                json::write(&record.value, Format::COMPACT)
                    .unwrap()
                    .into_bytes(),
            );
            text.push(b'\n');
        }
        match order {
            JournalOrder::Sequenced => lines.add_segment(&text, replica, origin),
            JournalOrder::Attempt => lines.add_attempt(&text, replica, origin),
        }
    }
    assert_eq!(values.heads(), lines.heads());
    let (values, lines) = (values.into_parts(), lines.into_parts());
    assert!(values.events.iter().eq(lines.events.iter()));
    assert_eq!(values.order, lines.order);
    assert_eq!(values.quarantined, lines.quarantined);
    assert_eq!(values.invalid, lines.invalid);
    lines
}

#[test]
fn a_journal_read_from_lines_is_the_journal_of_the_values_read_from_them() {
    for seed in 0..6 {
        let parts = both_ways(&history(20_261_022 + seed, 12, HistoryKind::Valid));
        assert!(parts.events.len() > 12, "seed {seed}");
        assert!(parts.invalid.is_empty(), "seed {seed}");
    }
}

#[test]
fn a_journal_of_what_replay_reports_reads_alike_either_way() {
    let mut reported = 0;
    for seed in 0..6 {
        let parts = both_ways(&history(20_261_022 + seed, 12, HistoryKind::Flawed));
        reported += parts.invalid.len() + parts.quarantined.len();
    }
    assert!(reported > 0, "the flawed histories report nothing");
}

#[test]
fn settled_views_include_records_added_after_a_duplicate() {
    let mut journal = Journal::new();
    journal.add_segment(
        &segment(&[&line(1, "init", None, r#"{"prefix":"ex"}"#)]),
        "a",
        "first",
    );
    assert!(
        journal.is_settled(),
        "a fresh own record installs immediately"
    );
    journal.add_segment(
        &segment(&[
            &line(1, "init", None, r#"{"prefix":"other"}"#),
            &line(
                2,
                "create",
                None,
                r#"{"key":"ex-two","fields":{"title":"two"}}"#,
            ),
        ]),
        "a",
        "later",
    );
    assert!(!journal.is_settled());
    assert!(
        journal.settled().is_none(),
        "dirty collections cannot be borrowed"
    );
    let mut expected = journal.clone();
    let expected = expected.settled_view();
    let view = journal.settled_view();
    assert_eq!(
        crate::order::causal_order(view),
        crate::order::causal_order(expected)
    );
    assert_eq!(
        crate::recap::unseen(view, crate::recap::Window::All),
        crate::recap::unseen(expected, crate::recap::Window::All),
    );
    assert_eq!(view.events().len(), 2);
    assert_eq!(view.quarantined().len(), 1);
    assert_eq!(view.frontier(), expected.frontier());
    assert!(journal.is_settled());
}

#[test]
fn a_segment_skips_a_last_line_not_yet_whole_and_reports_any_other() {
    let mut data = segment(&[
        &line(1, "init", None, r#"{"prefix":"ex"}"#),
        r#"{"v":1,"id":"#,
        &line(
            2,
            "create",
            None,
            r#"{"key":"ex-1","fields":{"title":"t"}}"#,
        ),
    ]);
    data.extend_from_slice(br#"{"v":1,"id":"0190"#);
    let mut journal = Journal::new();
    journal.add_segment(&data, "a", "events/a/000001.jsonl");
    assert_eq!(
        problems(&journal),
        [(
            "events/a/000001.jsonl:2".to_owned(),
            "line is not valid JSON".to_owned()
        )]
    );
    assert_eq!(journal.events().len(), 2);
    assert_eq!(journal.order()["a"].len(), 2);
    let mut reported = Vec::new();
    let values = read_segment(&data, "events/a/000001.jsonl", Some(&mut reported));
    assert_eq!(values.len(), 2);
    assert_eq!(reported, journal.invalid);
}

#[test]
fn a_segment_line_that_is_no_event_is_reported_with_its_file() {
    let data = segment(&[
        "[1, 2]",
        r#"{"id": "x", "op": "init"}"#,
        &line(1, "init", None, "{}"),
    ]);
    let mut journal = Journal::new();
    journal.add_segment(&data, "a", "events/a/000001.jsonl");
    assert_eq!(
        problems(&journal),
        [
            (
                "events/a/000001.jsonl".to_owned(),
                "event is not an object".to_owned()
            ),
            (
                "events/a/000001.jsonl".to_owned(),
                "id is not a UUID".to_owned()
            ),
        ]
    );
    assert_eq!(journal.events().len(), 1);
}

#[test]
fn a_staged_attempt_record_fits_in_the_space_of_its_parsed_line() {
    assert!(size_of::<super::Admitted>() <= size_of::<crate::event::Envelope>());
}

#[test]
fn an_unfamiliar_operation_still_identifies_its_attempt() {
    let writer = crate::id::ReplicaId::from_u32(17);
    let first = line(1, "future_op", None, "{}").replace("\"a\"", &format!("\"{writer}\""));
    let batch = segment(&[" ", &first, &line(2, "init", None, "{}")]);
    assert_eq!(attempt_identity(&batch), Some((writer, eid(1))));
    assert!(read_attempt(&batch, "attempt", None).is_empty());
    assert_eq!(attempt_identity(&segment(&["{", &first])), None);
    assert_eq!(attempt_identity(&segment(&[&first, "{"])), None);
}

#[test]
fn an_attempt_is_read_whole_or_not_at_all() {
    let good = segment(&[
        &line(1, "init", None, r#"{"prefix":"ex"}"#),
        &line(
            2,
            "create",
            None,
            r#"{"key":"ex-1","fields":{"title":"t"}}"#,
        ),
    ]);
    let mut journal = Journal::new();
    journal.add_attempt(&good, "a", "events/a/claims/x.json");
    journal.settle();
    assert!(journal.invalid.is_empty());
    assert_eq!(journal.events().len(), 2);
    assert!(
        journal.order().is_empty(),
        "an attempt's events have no place in the order"
    );

    let first = line(1, "init", None, "{}");
    let wanted = BTreeSet::from([eid(1)]);
    let digester = journal.legacy_digester();
    let retained = digester.scan_segment(first.as_bytes(), &wanted);
    assert_eq!(retained.len(), 1);
    let cases = [
        (r#"{"v":"#.to_owned(), "line is not valid JSON"),
        ("[]".to_owned(), "attempt line is not an event"),
        (
            r#"{"id":"x","op":"frobnicate","data":null}"#.to_owned(),
            "id is not a UUID",
        ),
        (
            line(2, "create", None, "{}"),
            "create event has no valid 'key'",
        ),
        (
            line(2, "frobnicate", None, "{}"),
            "unknown operation 'frobnicate'",
        ),
    ];
    for (bad, problem) in cases {
        let data = segment(&[&first, &bad]);
        assert_eq!(digester.scan_segment(&data, &wanted), retained, "{problem}");
        assert_eq!(
            digester.scan_attempt(&data, &wanted),
            [LegacyRecordMatch {
                id: eid(1),
                kind: LegacyRecordKind::Unadmitted
            }],
            "{problem}"
        );
        let mut journal = Journal::new();
        journal.add_attempt(&data, "a", "events/a/claims/x.json");
        assert_eq!(
            problems(&journal),
            [(
                "events/a/claims/x.json:2".to_owned(),
                format!("{problem}; the whole attempt is ignored")
            )]
        );
        assert!(journal.events().is_empty(), "{problem}");
        let mut reported = Vec::new();
        assert!(read_attempt(&data, "events/a/claims/x.json", Some(&mut reported)).is_empty());
        assert_eq!(reported, journal.invalid, "{problem}");
    }
}

#[test]
fn an_attempt_keeps_members_it_does_not_validate() {
    let mut value = parse(line(1, "init", None, r#"{"prefix":"ex"}"#).as_bytes())
        .unwrap()
        .value;
    let Value::Object(object) = &mut value else {
        panic!("an event is an object");
    };
    object.insert(
        "future".to_owned(),
        parse(br#"{"nested":[{"text":"kept","count":3}]}"#)
            .unwrap()
            .value,
    );
    let bytes = json::write(&value, Format::COMPACT).unwrap();
    let mut reported = Vec::new();
    assert_eq!(
        read_attempt(bytes.as_bytes(), "attempt", Some(&mut reported)),
        vec![value]
    );
    assert!(reported.is_empty());
}

#[test]
fn a_line_is_one_content_whatever_the_whitespace_around_it() {
    let text = line(1, "init", None, r#"{"prefix":"ex"}"#);
    let mut journal = Journal::new();
    journal.add_segment(format!("{text}\n").as_bytes(), "a", "events/a/000001.jsonl");
    journal.add_segment(
        format!("  {text}\r\n").as_bytes(),
        "a",
        "events/a/000002.jsonl",
    );
    journal.add(
        parse(text.as_bytes()).unwrap().value,
        "a",
        "events/a/000003.jsonl",
        JournalOrder::Sequenced,
    );
    journal.settle();
    assert!(journal.quarantined().is_empty());
    assert_eq!(journal.events().len(), 1);
    assert!(journal.invalid.is_empty());
}

#[test]
fn a_copy_written_otherwise_is_another_content() {
    let text = line(1, "init", None, r#"{"prefix":"ex"}"#);
    let spaced = text.replace("\"v\":1,", "\"v\": 1, ");
    assert_eq!(
        parse(text.as_bytes()).unwrap(),
        parse(spaced.as_bytes()).unwrap()
    );
    let mut journal = Journal::new();
    journal.add_segment(format!("{text}\n").as_bytes(), "a", "events/a/000001.jsonl");
    journal.add_segment(
        format!("{spaced}\n").as_bytes(),
        "a",
        "events/a/000002.jsonl",
    );
    journal.settle();
    assert_eq!(journal.quarantined().len(), 1);
    assert_eq!(journal.events().len(), 1);
    assert_eq!(journal.events()[0].op_name(), "quarantined");
}

#[test]
fn causal_past_of_excludes_concurrent_and_later_events_and_rejects_missing_deps() {
    let e1 = eid(1);
    let e2 = eid(2);
    let e3 = eid(3);
    let mut journal = Journal::new();
    let make = |n: u64, deps: &[EventId], replica: &str| {
        let deps: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
        let text = format!(
            "{{\"v\":1,\"id\":\"{}\",\"replica\":\"{replica}\",\"deps\":[{}],\
             \"actor\":{{\"agent\":\"test\",\"thread\":\"t\"}},\"op\":\"init\",\"data\":{{}}}}",
            id(n),
            deps.join(",")
        );
        parse(text.as_bytes()).unwrap().value
    };
    let add = |journal: &mut Journal, n: u64, deps: &[EventId], replica: &str| {
        journal.add(
            make(n, deps, replica),
            replica,
            &format!("events/{replica}/000001.jsonl"),
            JournalOrder::Sequenced,
        );
    };
    add(&mut journal, 1, &[], "a");
    add(&mut journal, 2, &[e1], "a"); // ancestor of e3
    add(&mut journal, 6, &[e1], "b"); // concurrent with e3
    add(&mut journal, 3, &[e2], "a"); // target event
    add(&mut journal, 4, &[e3], "a"); // after target

    let mut past = journal.clone().causal_past_of(e3).expect("causal past");
    assert_eq!(past.events().keys().copied().collect::<Vec<_>>(), [e1, e2]);
    // Re-adding a duplicate of one retained event and resettling must preserve all ancestors.
    past.add(
        make(2, &[e1], "a"),
        "a",
        "events/a/000002.jsonl",
        JournalOrder::Sequenced,
    );
    past.settle();
    assert_eq!(past.events().keys().copied().collect::<Vec<_>>(), [e1, e2]);
    assert!(journal.clone().causal_past_of(eid(99)).is_none());

    // Event depending on a missing ancestor cannot produce a complete causal past.
    add(&mut journal, 5, &[eid(88)], "a");
    assert!(journal.clone().causal_past_of(eid(5)).is_none());

    // Diamond DAGs are acyclic and include every ancestor once.
    add(&mut journal, 7, &[e1], "c");
    add(&mut journal, 8, &[e2, eid(7)], "c");
    let diamond = journal.clone().causal_past_of(eid(8)).expect("diamond DAG");
    let mut kept: Vec<_> = diamond.events().keys().copied().collect();
    kept.sort();
    assert_eq!(kept, [e1, e2, eid(7)]);

    // Direct self-dependency and transitive cycles must be rejected as invalid history.
    add(&mut journal, 9, &[eid(9)], "d");
    assert!(journal.clone().causal_past_of(eid(9)).is_none());

    add(&mut journal, 10, &[eid(11)], "e");
    add(&mut journal, 11, &[eid(10)], "e");
    add(&mut journal, 12, &[eid(10)], "e");
    assert!(journal.clone().causal_past_of(eid(10)).is_none());
    assert!(journal.causal_past_of(eid(12)).is_none());
}

#[test]
fn settled_problems_and_causal_past_keep_typed_event_ids_and_targets() {
    use crate::state::Target;

    let mut journal = Journal::new();
    let malformed_ancestor = format!(
        "{{\"v\":1,\"id\":\"{}\",\"replica\":\"a\",\"deps\":[],\"op\":\"init\",\"data\":\"bad\"}}\n",
        id(1)
    );
    let valid_child = format!(
        "{{\"v\":1,\"id\":\"{}\",\"replica\":\"a\",\"deps\":[\"{}\"],\"op\":\"comment\",\"issue\":\"{}\",\"data\":{{\"text\":\"ok\"}}}}\n",
        id(2),
        id(1),
        id(9)
    );
    let text_target = format!(
        "{{\"v\":1,\"id\":\"{}\",\"replica\":\"a\",\"deps\":[\"{}\"],\"op\":\"comment\",\"issue\":\"ex-legacy\",\"data\":{{\"text\":\"legacy\"}}}}\n",
        id(3),
        id(2)
    );
    let concurrent_misplaced = format!(
        "{{\"v\":1,\"id\":\"{}\",\"replica\":\"b\",\"deps\":[],\"op\":\"init\",\"data\":{{}}}}\n",
        id(4)
    );
    let data =
        format!("not-json\n{malformed_ancestor}{valid_child}{text_target}{concurrent_misplaced}");
    journal.add_segment(data.as_bytes(), "a", "events/a/000001.jsonl");
    let report = Problem::new(Some(eid(2)), "reader".into(), "problem with the child");
    journal.report(report.clone());
    let settled = journal.settled_view();
    assert_eq!(
        settled.event(eid(2)).unwrap().issue(),
        Some(&Target::Id(eid(9)))
    );
    assert_eq!(
        settled.event(eid(3)).unwrap().issue(),
        Some(&Target::of("ex-legacy"))
    );
    let events: Vec<Option<EventId>> = settled.invalid().iter().map(|p| p.event).collect();
    assert_eq!(events, [None, Some(eid(2)), Some(eid(1)), Some(eid(4))]);
    assert!(settled.unplaced_event(eid(4)).is_some());
    let derived = settled.invalid()[2].clone();
    let later = Problem::new(Some(eid(1)), "reader".into(), "problem with the ancestor");
    journal.report(later.clone());
    journal.report(Problem::new(
        Some(eid(3)),
        "reader".into(),
        "problem with the target",
    ));

    let mut past = journal.causal_past_of(eid(3)).unwrap();
    let settled_past = past.settled_view();
    assert!(settled_past.unplaced_event(eid(4)).is_none());
    assert_eq!(
        settled_past.invalid(),
        [report.clone(), derived.clone(), later.clone()]
    );
    past.add_segment(valid_child.as_bytes(), "a", "child copy");
    assert_eq!(past.settled_view().invalid(), [report, later, derived]);
}
