use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::Record;
use beadroll_core::state::{State, TextPlace};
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

pub(crate) fn text_bytes(file: &[u8], place: TextPlace) -> &[u8] {
    let at = usize::try_from(place.at).unwrap();
    &file[at..][..place.len as usize]
}

pub(crate) fn load_texts(state: &mut State, file: &[u8]) {
    for (uid, place) in state.all_wanted_texts() {
        state
            .read_texts(uid, place, text_bytes(file, place))
            .unwrap();
    }
}
