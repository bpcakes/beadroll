use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Value, write_lines};
use beadroll_core::projection::Record;
use beadroll_core::published::Tree;
use beadroll_core::state::State;
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{Json, json};

pub(crate) fn init(n: u64) -> Event {
    Event::new(&id(n), "init").data(json!({"prefix": "ex"}))
}

pub(crate) fn chained(n: u64, op: &str) -> Event {
    Event::new(&id(n), op).deps(&[&id(n - 1)])
}

pub(crate) fn sequenced(value: Json, origin: &str) -> Record {
    Record {
        value,
        replica: "a".into(),
        origin: origin.into(),
        order: JournalOrder::Sequenced,
    }
}

pub(crate) fn load_texts(state: &mut State, file: &[u8]) {
    for (uid, place) in state.all_wanted_texts() {
        state
            .read_texts(uid, place, place.bytes_in(file).unwrap())
            .unwrap();
    }
}

pub(crate) fn tree(events: &[Value]) -> Tree {
    let records = events.iter().cloned().map(|mut event| {
        if let Value::Object(members) = &mut event {
            members.insert("replica".into(), Value::from("aaaa0001"));
        }
        event
    });
    let lines = write_lines(records).unwrap();
    Tree::read(
        [
            (
                "manifest.json".into(),
                b"{\"format\":1,\"workspace\":\"workspace\"}".to_vec(),
            ),
            ("events/aaaa0001/000001.jsonl".into(), lines.into_bytes()),
        ],
        "workspace",
    )
    .unwrap()
}
