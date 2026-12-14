use std::time::{SystemTime, UNIX_EPOCH};

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Fields, Int, Object};
use beadroll_core::replay::replay;
use beadroll_core::state::State;

use crate::Json;

#[macro_export]
macro_rules! json {
    (null) => { $crate::Json::Null };
    (true) => { $crate::Json::Bool(true) };
    (false) => { $crate::Json::Bool(false) };
    ([]) => { $crate::Json::Array(::std::vec::Vec::new()) };
    ([ $($item:tt),+ $(,)? ]) => { $crate::Json::Array(::std::vec![ $( $crate::json!($item) ),+ ]) };
    ({}) => { $crate::Json::Object(::std::default::Default::default()) };
    ({ $($key:literal : $value:tt),+ $(,)? }) => {
        $crate::Json::Object(::std::boxed::Box::new([ $( (::std::string::String::from($key), $crate::json!($value)) ),+ ].into_iter().collect()))
    };
    ($other:expr) => { $crate::Json::from($other) };
}

pub fn writer_id(text: &str) -> ReplicaId {
    ReplicaId::parse(text).expect("canonical fixture replica")
}

pub fn creation(key: &str) -> Object {
    Fields::new()
        .with("key", key)
        .with("fields", Fields::new().with("title", key))
        .into_object()
}

pub fn claim_data(mode: &str, generation: impl Into<Int>) -> Object {
    Fields::new()
        .with("mode", mode)
        .with("generation", Json::Int(generation.into()))
        .into_object()
}

pub fn titled(title: &str) -> Object {
    text_field("title", title)
}

pub fn text_field(field: &str, value: &str) -> Object {
    Fields::new()
        .with("fields", Fields::new().with(field, value))
        .into_object()
}

pub fn id(n: u64) -> String {
    id_at(1_762_400_000_000, n)
}

pub fn ordered_id(n: impl TryInto<u64>) -> String {
    let Ok(n) = n.try_into() else {
        panic!("a small event number");
    };
    id_at(1_790_000_000_000 + n, n)
}

pub fn uid(n: u64) -> EventId {
    EventId::parse(&id(n)).expect("valid test event id")
}

pub fn id_now(offset: u128) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_millis();
    EventId::from_u128((millis << 80) | (0x7 << 76) | (0b10 << 62) | offset).to_string()
}

pub fn id_at(millis: u64, n: u64) -> String {
    format!(
        "{:08x}-{:04x}-7{:03x}-{:04x}-{:012x}",
        millis >> 16,
        millis & 0xffff,
        (n >> 62) & 0xfff,
        0x8000 | ((n >> 48) & 0x3fff),
        n & 0xffff_ffff_ffff
    )
}

#[derive(Clone, Debug)]
pub struct Event(Object);

impl Event {
    pub fn new(id: &str, op: &str) -> Event {
        let mut members = Object::new();
        members.insert("v".into(), Json::from(beadroll_core::event::FORMAT));
        members.insert("id".into(), Json::from(id));
        members.insert("replica".into(), Json::from("a"));
        members.insert("deps".into(), Json::Array(Vec::new()));
        members.insert("actor".into(), json!({"agent": "test", "thread": "a"}));
        members.insert("op".into(), Json::from(op));
        members.insert("issue".into(), Json::from(id));
        members.insert("data".into(), Json::from(Object::new()));
        Event(members)
    }

    pub fn claim(id: &str, mode: &str, generation: i64) -> Event {
        Self::new(id, "claim").data(Json::from(claim_data(mode, generation)))
    }

    pub fn replica(mut self, replica: &str) -> Event {
        self.0.insert("replica".into(), Json::from(replica));
        self.0
            .insert("actor".into(), json!({"agent": "test", "thread": replica}));
        self
    }

    pub fn deps(mut self, deps: &[impl AsRef<str>]) -> Event {
        self.0.insert(
            "deps".into(),
            Json::Array(deps.iter().map(|d| Json::from(d.as_ref())).collect()),
        );
        self
    }

    pub fn issue(mut self, uid: &str) -> Event {
        self.0.insert("issue".into(), Json::from(uid));
        self
    }

    pub fn data(mut self, data: Json) -> Event {
        self.0.insert("data".into(), data);
        self
    }

    pub fn actor(mut self, actor: Json) -> Event {
        self.0.insert("actor".into(), actor);
        self
    }

    pub fn with(mut self, name: &str, value: Json) -> Event {
        self.0.insert(name.into(), value);
        self
    }

    pub fn without(mut self, name: &str) -> Event {
        self.0.shift_remove(name);
        self
    }

    pub fn json(self) -> Json {
        Json::from(self.0)
    }
}

impl From<Event> for Json {
    fn from(event: Event) -> Json {
        event.json()
    }
}

fn replica_of(event: &Json) -> String {
    event
        .get("replica")
        .and_then(Json::as_str)
        .unwrap_or("a")
        .to_owned()
}

pub fn journal(events: &[Json]) -> Journal {
    let mut journal = Journal::new();
    for event in events {
        let replica = replica_of(event);
        journal.add(event.clone(), &replica, "", JournalOrder::Sequenced);
    }
    journal
}

pub fn state(events: &[Json]) -> State {
    replay(journal(events)).expect("a test journal replays")
}
