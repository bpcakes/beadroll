use super::super::codec::Unreadable;
use super::super::{Encoded, Projection, Record, decode_state, project};
use super::hostile::{HERE, event, fields, id, journal, record};
use crate::id::EventId;
use crate::journal::JournalOrder;
use crate::json::{Object, Value};

fn three() -> Vec<Record> {
    let create = |n: u128, key: &str, after: u128| {
        let mut data = fields(&format!("issue {n}"));
        data.insert("key".into(), Value::from(key));
        record(
            event(n, HERE, &[after], "create", n, data),
            HERE,
            JournalOrder::Sequenced,
        )
    };
    vec![
        record(
            event(1, HERE, &[], "init", 1, Object::new()),
            HERE,
            JournalOrder::Sequenced,
        ),
        create(2, "pr-a", 1),
        create(4, "pr-b", 2),
        create(6, "pr-c", 4),
    ]
}

fn find(bytes: &[u8], needle: &[u8]) -> usize {
    (bytes.windows(needle.len()))
        .position(|window| window == needle)
        .unwrap()
}

fn uid(n: u128) -> [u8; 16] {
    EventId::parse(&id(n)).unwrap().as_u128().to_be_bytes()
}

fn twice(state: &[u8], from: usize, to: usize) -> Vec<u8> {
    let again = state[from..to].to_vec();
    let mut out = state.to_vec();
    assert_eq!(out[from - 1], 3, "the count, in one byte");
    out[from - 1] = 4;
    out.splice(to..to, again.iter().copied());
    let at = u64::from_le_bytes(out[..8].try_into().unwrap()) + again.len() as u64;
    out[..8].copy_from_slice(&at.to_le_bytes());
    out
}

fn refusal(encoded: Encoded) -> Option<Unreadable> {
    Projection::decode(encoded).err()
}

const UNHELD: Unreadable = Unreadable("the events the journal holds");

const ANOTHER_LAST: Unreadable = Unreadable("the journals' last applicable events");

fn paired(state: &Encoded, index: &Encoded) -> Encoded {
    Encoded {
        state: state.state.clone(),
        index: index.index.clone(),
        texts: Vec::new(),
    }
}

fn refused(state: Vec<u8>, index: &[u8]) -> bool {
    let whole = Encoded {
        state: state.clone(),
        index: index.to_vec(),
        texts: Vec::new(),
    };
    decode_state(&state).is_err() && Projection::decode(whole).is_err()
}

#[test]
fn a_state_part_that_holds_an_issue_or_a_key_twice_is_refused() {
    let (encoded, _) = project(journal(&three())).unwrap().encode(0);
    let state = &encoded.state;
    let (a, b) = (find(state, &uid(2)), find(state, &uid(4)));
    assert!(
        refused(twice(state, a, b), &encoded.index),
        "an issue twice"
    );
    let mut entry = vec![4];
    entry.extend_from_slice(b"pr-a");
    entry.extend_from_slice(&uid(2));
    let at = find(state, &entry);
    assert!(
        refused(twice(state, at, at + entry.len()), &encoded.index),
        "a key twice"
    );
}

#[test]
fn a_count_of_entries_made_anew_beyond_the_table_is_refused() {
    let (encoded, _) = project(journal(&three())).unwrap().encode(0);
    let mut state = encoded.state.clone();
    let last = state.pop().unwrap();
    assert!(last < 0x80, "in one byte");
    for fresh in [u64::from(last) + 1, u64::MAX / 2, u64::MAX] {
        let mut forged = state.clone();
        let mut n = fresh;
        while n >= 0x80 {
            forged.push((n as u8) | 0x80);
            n >>= 7;
        }
        forged.push(n as u8);
        assert!(refused(forged, &encoded.index), "{fresh} entries");
    }
    let good = [&state[..], &[last]].concat();
    assert!(decode_state(&good).is_ok(), "state as written");
    let whole = Encoded {
        state: good,
        index: encoded.index,
        texts: Vec::new(),
    };
    assert!(Projection::decode(whole).is_ok(), "as written");
}

#[test]
fn an_index_naming_another_event_last_in_a_journal_is_refused() {
    let (encoded, _) = project(journal(&three())).unwrap().encode(0);
    let mut entry = vec![8];
    entry.extend_from_slice(HERE.as_bytes());
    entry.extend_from_slice(&uid(6));
    let first = find(&encoded.index, &entry);
    let tail = first + entry.len() + find(&encoded.index[first + entry.len()..], &entry);
    let mut index = encoded.index.clone();
    index[tail + 1 + HERE.len()..tail + entry.len()].copy_from_slice(&uid(4));
    let whole = |index: Vec<u8>| Encoded {
        state: encoded.state.clone(),
        index,
        texts: Vec::new(),
    };
    assert_eq!(
        refusal(whole(index)),
        Some(ANOTHER_LAST),
        "another event last"
    );
    let mut index = encoded.index.clone();
    assert_eq!(index[tail - 1], 1, "the count, in one byte");
    index[tail - 1] = 0;
    index.drain(tail..tail + entry.len());
    let at = u64::from_le_bytes(index[..8].try_into().unwrap()) - entry.len() as u64;
    index[..8].copy_from_slice(&at.to_le_bytes());
    assert_eq!(refusal(whole(index)), Some(ANOTHER_LAST), "no event last");
    assert!(
        Projection::decode(whole(encoded.index.clone())).is_ok(),
        "as written"
    );
}

#[test]
fn an_id_the_journal_does_not_hold_is_no_cause_an_extension_applies_after() {
    let mut projection = project(journal(&three())).unwrap();
    let stale = EventId::parse(&id(90)).unwrap();
    projection.ids.insert(stale);
    let mut data = Object::new();
    data.insert("text".into(), Value::from("on the frontier and a stale id"));
    let event = event(7, HERE, &[6, 90], "comment", 2, data);
    let batch = vec![record(event, HERE, JournalOrder::Sequenced)];
    let extended = projection.extend(batch).unwrap();
    assert!(
        matches!(extended, super::super::Extended::Replay),
        "the event waits for a cause no journal holds"
    );
}

#[test]
fn a_record_kept_without_its_id_is_no_cause_an_extension_applies_after() {
    let mut projection = project(journal(&three())).unwrap();
    let held = EventId::parse(&id(2)).unwrap();
    assert!(projection.ids.remove(&held), "an issue's create, kept");
    let mut data = Object::new();
    data.insert("text".into(), Value::from("on the frontier and a create"));
    let event = event(7, HERE, &[6, 2], "comment", 2, data);
    let batch = vec![record(event, HERE, JournalOrder::Sequenced)];
    let extended = projection.extend(batch).unwrap();
    assert!(
        matches!(extended, super::super::Extended::Replay),
        "the event waits for a cause the journal does not hold"
    );
}

#[test]
fn an_index_naming_an_event_its_ids_lack_is_refused() {
    let mut records = three();
    let mut data = Object::new();
    data.insert("text".into(), Value::from("built on the last create"));
    let there = "0000bb02";
    let on = event(8, there, &[6], "comment", 2, data);
    records.push(record(on, there, JournalOrder::Sequenced));
    let projection = project(journal(&records)).unwrap();
    let tail = EventId::parse(&id(6)).unwrap();
    assert_eq!(projection.tails.get(HERE), Some(&tail));
    assert!(
        !projection.heads.contains(&tail),
        "the tail off the frontier"
    );
    let refused = |forged: Projection| refusal(forged.encode(0).0) == Some(UNHELD);
    let lacking = |n: u128| {
        let mut forged = projection.clone();
        assert!(forged.ids.remove(&EventId::parse(&id(n)).unwrap()), "{n}");
        forged
    };
    assert!(refused(lacking(6)), "the tail");
    assert!(refused(lacking(8)), "the frontier");
    assert!(refused(lacking(2)), "a create the state names");
    let stale = EventId::parse(&id(90)).unwrap();
    let mut forged = projection.clone();
    forged.lasts.insert(HERE.to_owned(), stale);
    assert!(refused(forged), "a machine's latest");
    let mut forged = projection.clone();
    forged.superseded.insert(stale);
    assert!(refused(forged), "a claim superseded");
    let (encoded, _) = projection.encode(0);
    assert!(Projection::decode(encoded).is_ok(), "as written");
}

#[test]
fn a_state_naming_an_event_the_index_lacks_is_refused() {
    let records = three();
    let (before, _) = project(journal(&records[..3])).unwrap().encode(0);
    let (after, _) = project(journal(&records)).unwrap().encode(0);
    assert_eq!(
        refusal(paired(&after, &before)),
        Some(UNHELD),
        "an issue whose create the index lacks"
    );
    assert!(refusal(paired(&after, &after)).is_none(), "as written");
}

#[test]
fn a_state_naming_a_create_the_index_holds_pending_is_refused() {
    let mut data = fields("issue 4");
    data.insert("key".into(), Value::from("pr-a"));
    let there = "0000bb02";
    let records = vec![
        record(
            event(1, HERE, &[], "init", 1, Object::new()),
            HERE,
            JournalOrder::Sequenced,
        ),
        record(
            event(4, HERE, &[1, 3], "create", 4, data),
            HERE,
            JournalOrder::Sequenced,
        ),
        record(
            event(3, there, &[], "init", 3, Object::new()),
            there,
            JournalOrder::Sequenced,
        ),
    ];
    let (before, _) = project(journal(&records[..2])).unwrap().encode(0);
    let after = project(journal(&records)).unwrap();
    assert_eq!(
        after.state().issues.len(),
        1,
        "the create applied once its cause came"
    );
    let (after, _) = after.encode(0);
    assert_eq!(
        refusal(paired(&after, &before)),
        Some(UNHELD),
        "an issue whose create the index holds pending"
    );
    assert!(refusal(paired(&after, &after)).is_none(), "as written");
}

#[test]
fn tabled_records_accept_references_and_refuse_inline_entries() {
    use std::sync::Arc;

    use super::super::codec::{Reader, Table, TabledWriter, Unreadable, Writer};

    let mut tabled = TabledWriter::new(Table::default(), 0);
    let label: Arc<str> = Arc::from("alpha");
    let shared = Arc::new(Value::from("payload"));
    tabled.records().name(&label);
    tabled.records().shared(&shared);
    let (mut trailer, table) = tabled.write_table();
    trailer.number(7);
    let bytes = trailer.finish();
    let mut tabled = Reader::tabled(&bytes).unwrap();
    assert_eq!(tabled.table, table);
    assert_eq!(tabled.records.name().unwrap(), label);
    assert_eq!(tabled.records.shared().unwrap(), shared);
    tabled.records.done().unwrap();
    assert_eq!(tabled.trailer.number().unwrap(), 7);
    tabled.trailer.done().unwrap();

    let mut inline_name = Writer::default();
    inline_name.name(&label);
    let mut forged = TabledWriter::new(Table::default(), 0);
    forged.records().copy(&inline_name.finish());
    let (trailer, _) = forged.write_table();
    let bytes = trailer.finish();
    let mut tabled = Reader::tabled(&bytes).unwrap();
    assert_eq!(tabled.records.name(), Err(Unreadable("a name")));
    tabled.trailer.done().unwrap();

    let mut inline_shared = Writer::default();
    inline_shared.shared(&shared);
    let mut forged = TabledWriter::new(Table::default(), 0);
    forged.records().copy(&inline_shared.finish());
    let (trailer, _) = forged.write_table();
    let bytes = trailer.finish();
    let mut tabled = Reader::tabled(&bytes).unwrap();
    assert_eq!(tabled.records.shared(), Err(Unreadable("a shared value")));
    tabled.trailer.done().unwrap();
}

#[test]
fn state_decoder_refuses_duplicate_or_bookkeeping_short_registers() {
    use super::super::codec::Writer;
    use crate::event::Field;

    let (encoded, _) = project(journal(&three())).unwrap().encode(0);
    let state = &encoded.state;
    let mut entry = Writer::default();
    entry.count(Field::Title.index());
    entry.count(1);
    entry.id(EventId::parse(&id(2)).unwrap());
    entry.value(&Value::from("issue 2"));
    let title_bytes = entry.finish();
    let at = find(state, &title_bytes);
    assert_eq!(state[at - 1], 2);

    let mut duplicated = state.clone();
    duplicated[at - 1] = 3;
    duplicated.splice(at..at, title_bytes.iter().copied());
    let trailer_at =
        u64::from_le_bytes(duplicated[..8].try_into().unwrap()) + title_bytes.len() as u64;
    duplicated[..8].copy_from_slice(&trailer_at.to_le_bytes());
    assert_eq!(
        decode_state(&duplicated).err(),
        Some(Unreadable("a field twice"))
    );
    assert_eq!(
        refusal(Encoded {
            state: duplicated,
            index: encoded.index.clone(),
            texts: Vec::new(),
        }),
        Some(Unreadable("a field twice"))
    );

    for bookkeeping in [Field::CreatedAt, Field::UpdatedAt, Field::CreatedBy] {
        let mut bad = state.clone();
        assert_eq!(bad[at], Field::Title.index() as u8);
        bad[at] = bookkeeping.index() as u8;
        assert_eq!(
            decode_state(&bad).err(),
            Some(Unreadable("a register field")),
            "{bookkeeping:?}"
        );
        assert_eq!(
            refusal(Encoded {
                state: bad,
                index: encoded.index.clone(),
                texts: Vec::new(),
            }),
            Some(Unreadable("a register field")),
            "{bookkeeping:?}"
        );
    }
}

#[test]
fn text_decoder_refuses_duplicate_or_bookkeeping_fields_without_mutating_registers() {
    use super::super::sum;
    use crate::event::Field;
    use crate::state::{IdMap, TextPlace, Texts, ValueField};

    let mut create = fields("issue 2");
    create.insert("key".into(), Value::from("pr-a"));
    if let Some(Value::Object(f)) = create.get_mut("fields") {
        f.insert("description".into(), Value::from("long body"));
    }
    let records = vec![
        record(
            event(1, HERE, &[], "init", 1, Object::new()),
            HERE,
            JournalOrder::Sequenced,
        ),
        record(
            event(2, HERE, &[1], "create", 2, create),
            HERE,
            JournalOrder::Sequenced,
        ),
    ];
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    let decoded = Projection::decode(encoded.clone()).unwrap();
    let issue_uid = EventId::parse(&id(2)).unwrap();
    let [(_, place)] = decoded.state().all_wanted_texts()[..] else {
        panic!("one issue with texts");
    };
    let start = usize::try_from(place.at).unwrap();
    let valid_texts = &encoded.texts[start..start + place.len as usize];
    assert_eq!(&valid_texts[..3], &[3, Field::Title.index() as u8, 0]);
    let before_reg = decoded
        .state()
        .issue(issue_uid)
        .unwrap()
        .registers()
        .clone();

    let mut dup_texts = valid_texts.to_vec();
    dup_texts[0] = 4;
    dup_texts.splice(3..3, [Field::Title.index() as u8, 0]);
    let dup_place = TextPlace {
        at: 0,
        len: u32::try_from(dup_texts.len()).unwrap(),
        sum: sum(&dup_texts),
    };
    let mut state = decoded.state().clone();
    if let Texts::There(stored) = &mut state.issues.get_mut(&issue_uid).unwrap().texts {
        stored.place = dup_place;
    }
    assert_eq!(
        state.read_texts(issue_uid, dup_place, &dup_texts),
        Err(Unreadable("a field twice"))
    );
    assert!(!state.issue(issue_uid).unwrap().texts().here());
    assert_eq!(state.issue(issue_uid).unwrap().registers(), &before_reg);

    for bookkeeping in [Field::CreatedAt, Field::UpdatedAt, Field::CreatedBy] {
        let mut bad_texts = valid_texts.to_vec();
        bad_texts[0] = 4;
        bad_texts.splice(3..3, [bookkeeping.index() as u8, 0]);
        let bad_place = TextPlace {
            at: 0,
            len: u32::try_from(bad_texts.len()).unwrap(),
            sum: sum(&bad_texts),
        };
        let mut state = decoded.state().clone();
        if let Texts::There(stored) = &mut state.issues.get_mut(&issue_uid).unwrap().texts {
            stored.place = bad_place;
        }
        assert_eq!(
            state.read_texts(issue_uid, bad_place, &bad_texts),
            Err(Unreadable("a register field")),
            "{bookkeeping:?}"
        );
        assert_eq!(state.issue(issue_uid).unwrap().registers(), &before_reg);
    }

    let mut state = decoded.state().clone();
    let desc = ValueField::new(Field::Description).unwrap();
    state
        .issues
        .get_mut(&issue_uid)
        .unwrap()
        .reg
        .insert_value(desc, IdMap::of(issue_uid, Value::from("already here")));
    let before_poisoned = state.issue(issue_uid).unwrap().registers().clone();
    assert_eq!(
        state.read_texts(issue_uid, place, valid_texts),
        Err(Unreadable("a field twice"))
    );
    assert!(!state.issue(issue_uid).unwrap().texts().here());
    assert_eq!(
        state.issue(issue_uid).unwrap().registers(),
        &before_poisoned
    );

    let mut clean = decoded.state().clone();
    assert!(clean.read_texts(issue_uid, place, valid_texts).is_ok());
}
