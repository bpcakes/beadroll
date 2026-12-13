use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::Record;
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
