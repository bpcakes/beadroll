use super::*;
use crate::journal::{Journal, JournalOrder};
use crate::json::{Fields, Object};

fn entries() -> Vec<HistoryEntry> {
    let id = |n: u64| EventId::parse(&format!("0190{n:04x}-0000-7000-8000-{n:012x}")).unwrap();
    vec![
        HistoryEntry {
            id: id(1),
            machine: "a".to_owned(),
            agent: None,
            thread: None,
            name: None,
            operation: HistoryOp::Known(OpName::Init),
            issue: None,
            branch: None,
            changed_fields: Vec::new(),
            takeover_of: None,
        },
        HistoryEntry {
            id: id(2),
            machine: "b".to_owned(),
            agent: Some("claude".to_owned()),
            thread: Some("t-1".to_owned()),
            name: Some("ünïcode".to_owned()),
            operation: HistoryOp::Known(OpName::Set),
            issue: Some(Target::Id(id(1))),
            branch: Some("main".to_owned()),
            changed_fields: vec![Field::Title, Field::Priority],
            takeover_of: Some(Target::Id(id(1))),
        },
        HistoryEntry {
            id: id(3),
            machine: "c".to_owned(),
            agent: Some(String::new()),
            thread: None,
            name: None,
            operation: HistoryOp::of("archive"),
            issue: Some(Target::of("ex-legacy")),
            branch: None,
            changed_fields: Vec::new(),
            takeover_of: Some(Target::of("non-uuid-claim")),
        },
    ]
}

#[test]
fn a_cache_reads_back_as_the_entries_written() {
    let entries = entries();
    assert_eq!(from_cached(&cached(&entries)), Some(entries));
    assert_eq!(from_cached(&cached(&[])), Some(Vec::new()));
}

#[test]
fn an_empty_history_can_have_a_redundant_count_byte() {
    assert_eq!(cached(&[]), [0]);
    assert_eq!(from_cached(&[0x80, 0]), Some(Vec::new()));
}

#[test]
fn history_entries_preserve_typed_operations_fields_targets_and_actor_strings() {
    let id = |n: u64| format!("0190{n:04x}-0000-7000-8000-{n:012x}");
    let eid = |n: u64| EventId::parse(&id(n)).unwrap();
    let mut journal = Journal::new();
    let set_event = Fields::new()
        .with("v", 1)
        .with("id", id(1))
        .with("replica", "aa000001")
        .with("deps", Vec::<String>::new())
        .with(
            "actor",
            Fields::new()
                .with("agent", "codex")
                .with("thread", "thr-1")
                .with("name", Value::Null),
        )
        .with("op", "set")
        .with("issue", id(9))
        .with(
            "data",
            Fields::new().with(
                "fields",
                Fields::new().with("title", "hello").with("priority", 1),
            ),
        )
        .with("where", Fields::new().with("branch", "feat/typed"))
        .into_value();
    let takeover_event = Fields::new()
        .with("v", 1)
        .with("id", id(2))
        .with("replica", "aa000001")
        .with("deps", vec![id(1)])
        .with("op", "claim")
        .with("issue", "ex-orphan")
        .with("data", Fields::new().with("takeover", id(1)))
        .into_value();
    let future_event = Fields::new()
        .with("v", 1)
        .with("id", id(3))
        .with("replica", "aa000001")
        .with("deps", vec![id(2)])
        .with("op", "archive")
        .with("issue", id(9))
        .with("data", Object::new())
        .into_value();
    for event in [set_event, takeover_event, future_event] {
        journal.add(event, "aa000001", "seg", JournalOrder::Sequenced);
    }
    let settled = journal.settled_view();
    let rows: Vec<HistoryEntry> = settled.events().values().map(HistoryEntry::from).collect();
    assert_eq!(rows.len(), 3);

    assert_eq!(rows[0].operation, OpName::Set);
    assert_eq!(rows[0].operation.known(), Some(OpName::Set));
    assert_eq!(rows[0].agent.as_deref(), Some("codex"));
    assert_eq!(rows[0].thread.as_deref(), Some("thr-1"));
    assert_eq!(rows[0].name, None);
    assert_eq!(rows[0].branch.as_deref(), Some("feat/typed"));
    assert_eq!(rows[0].issue, Some(Target::Id(eid(9))));
    assert_eq!(rows[0].changed_fields, [Field::Title, Field::Priority]);

    assert_eq!(rows[1].operation, OpName::Claim);
    assert_eq!(rows[1].issue, Some(Target::of("ex-orphan")));
    assert_eq!(rows[1].takeover_of, Some(Target::Id(eid(1))));

    assert_eq!(
        rows[2].operation,
        HistoryOp::Other(UnknownOp::new("archive").unwrap())
    );
    assert_eq!(rows[2].operation.as_str(), "archive");
    assert_eq!(rows[2].operation.known(), None);
    assert_eq!(from_cached(&cached(&rows)), Some(rows));
}

#[test]
fn journal_stand_ins_stay_distinct_from_wire_quarantined_and_invalid_operations() {
    for known in OpName::ALL {
        assert_eq!(UnknownOp::new(known.as_str()), None);
    }
    for name in ["quarantined", "invalid", "archive"] {
        let unknown = UnknownOp::new(name).unwrap();
        assert_eq!(unknown.as_str(), name);
        assert_eq!(&*unknown, name);
        assert_eq!(unknown.to_string(), name);
    }

    let id = |n: u64| format!("0190{n:04x}-0000-7000-8000-{n:012x}");
    let mut journal = Journal::new();
    let event = |n: u64, deps: Vec<String>, op: &str, data: Value| {
        Fields::new()
            .with("v", 1)
            .with("id", id(n))
            .with("replica", "aa000001")
            .with("deps", deps)
            .with("op", op)
            .with("data", data)
            .into_value()
    };
    for record in [
        event(
            1,
            Vec::new(),
            "init",
            Fields::new().with("prefix", "a").into_value(),
        ),
        event(
            1,
            Vec::new(),
            "init",
            Fields::new().with("prefix", "b").into_value(),
        ),
        event(2, vec![id(1)], "set", Value::from(1)),
        event(3, vec![id(2)], "quarantined", Value::from(Object::new())),
        event(4, vec![id(3)], "invalid", Value::from(Object::new())),
    ] {
        journal.add(record, "aa000001", "seg", JournalOrder::Sequenced);
    }
    let settled = journal.settled_view();
    let rows: Vec<HistoryEntry> = settled.events().values().map(HistoryEntry::from).collect();
    assert_eq!(rows.len(), 4);

    assert_eq!(rows[0].operation, HistoryOp::Quarantined);
    assert_eq!(rows[1].operation, HistoryOp::Invalid);
    assert_eq!(
        rows[2].operation,
        HistoryOp::Other(UnknownOp::new("quarantined").unwrap())
    );
    assert_eq!(
        rows[3].operation,
        HistoryOp::Other(UnknownOp::new("invalid").unwrap())
    );
    assert_ne!(rows[2].operation, HistoryOp::Quarantined);
    assert_ne!(rows[3].operation, HistoryOp::Invalid);
    assert_eq!(rows[2].operation.as_str(), "quarantined");
    assert_eq!(rows[3].operation.as_str(), "invalid");
    assert_eq!(from_cached(&cached(&rows)), Some(rows));
}

#[test]
fn every_known_and_stand_in_operation_round_trips_through_history_cache() {
    for op in OpName::ALL {
        let mut row = entries().remove(0);
        row.operation = HistoryOp::Known(op);
        assert_eq!(
            from_cached(&cached(std::slice::from_ref(&row))),
            Some(vec![row])
        );
    }
    for stand_in in [HistoryOp::Quarantined, HistoryOp::Invalid] {
        let mut row = entries().remove(0);
        row.operation = stand_in;
        assert_eq!(
            from_cached(&cached(std::slice::from_ref(&row))),
            Some(vec![row])
        );
    }
}

#[test]
fn non_canonical_or_out_of_range_history_tags_are_no_cache() {
    let write_raw_entry = |op_tag: usize,
                           op_text: Option<&str>,
                           field_idx: Option<usize>,
                           bad_target: Option<&str>| {
        let mut w = Writer::default();
        w.count(1);
        w.id(EventId::from_u128(1));
        w.text("a");
        w.optional_text(None);
        w.optional_text(None);
        w.optional_text(None);
        w.count(op_tag);
        if let Some(text) = op_text {
            w.text(text);
        }
        match bad_target {
            Some(text) => {
                w.byte(1);
                w.byte(1);
                w.text(text);
            }
            None => w.optional_target(None),
        }
        w.optional_text(None);
        match field_idx {
            Some(idx) => {
                w.count(1);
                w.count(idx);
            }
            None => w.count(0),
        }
        w.optional_target(None);
        w.finish()
    };

    assert_eq!(
        from_cached(&write_raw_entry(HistoryOp::OTHER_TAG + 1, None, None, None)),
        None
    );
    for known in OpName::ALL {
        assert_eq!(
            from_cached(&write_raw_entry(
                HistoryOp::OTHER_TAG,
                Some(known.as_str()),
                None,
                None
            )),
            None
        );
    }
    for unknown in ["quarantined", "invalid", "archive"] {
        let decoded = from_cached(&write_raw_entry(
            HistoryOp::OTHER_TAG,
            Some(unknown),
            None,
            None,
        ))
        .unwrap();
        assert_eq!(
            decoded[0].operation,
            HistoryOp::Other(UnknownOp::new(unknown).unwrap())
        );
    }
    assert_eq!(
        from_cached(&write_raw_entry(0, None, Some(Field::ALL.len()), None)),
        None
    );
    assert_eq!(
        from_cached(&write_raw_entry(
            0,
            None,
            None,
            Some("01900001-0000-7000-8000-000000000001")
        )),
        None
    );
}

#[test]
fn bytes_cut_short_or_running_on_are_no_cache() {
    let bytes = cached(&entries());
    for cut in 0..bytes.len() {
        assert_eq!(from_cached(&bytes[..cut]), None, "cut at {cut}");
    }
    let mut longer = bytes;
    longer.push(0);
    assert_eq!(from_cached(&longer), None);
}

#[test]
fn a_count_beyond_what_the_bytes_hold_is_no_cache() {
    let mut w = Writer::default();
    w.count(2);
    let mut bytes = w.finish();
    bytes.resize(bytes.len() + 2 * 25 - 1, 0);
    assert_eq!(Reader::new(&bytes).count(), Ok(2));
    assert_eq!(read_cache(&bytes), Err(Unreadable("a history entry count")));
    assert_eq!(from_cached(&bytes), None);

    bytes.push(0);
    assert_eq!(from_cached(&bytes).unwrap().len(), 2);
}

#[test]
fn an_overflowing_count_is_no_cache() {
    let mut bytes = [0x80; 10];
    bytes[9] = 2;
    assert_eq!(Reader::new(&bytes).number(), Err(Unreadable("a number")));
    assert_eq!(from_cached(&bytes), None);

    let mut w = Writer::default();
    w.number(u64::MAX);
    assert_eq!(Reader::new(&w.finish()).number(), Ok(u64::MAX));
}
