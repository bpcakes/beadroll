use std::collections::BTreeSet;

use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::Value;
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_test_support::events::Event;
use beadroll_test_support::{Json, json, json_id};

pub(crate) fn id_of(event: &Json) -> &str {
    event["id"].as_str().unwrap()
}

pub(crate) fn uid(event: &Json) -> EventId {
    EventId::parse(id_of(event)).unwrap()
}

pub(crate) fn event_id(text: &str) -> EventId {
    EventId::parse(text).unwrap()
}

pub(crate) fn with(event: &Json, name: &str, value: Json) -> Json {
    serial::with(event, &[name], value)
}

pub(crate) mod numbered {
    use super::*;

    pub(crate) fn event(
        number: u64,
        op: &str,
        replica: &str,
        deps: &[&str],
        issue: Option<&str>,
        data: Json,
    ) -> Json {
        let id = format!("019a4444-4444-7000-8000-{number:012x}");
        serial::built(&id, op, replica, deps, issue, data)
    }

    pub(crate) fn journal(events: &[&Json]) -> Journal {
        let mut journal = Journal::new();
        for event in events {
            let replica = event["replica"].as_str().unwrap().to_owned();
            journal.add((*event).clone(), &replica, "", JournalOrder::Sequenced);
        }
        journal
    }
}

pub(crate) mod serial {
    use super::*;

    pub(crate) struct Fixture {
        serial: u64,
    }

    impl Fixture {
        pub(crate) fn new() -> Fixture {
            Fixture { serial: 0 }
        }

        pub(crate) fn next_id(&mut self) -> String {
            self.serial += 1;
            format!("019a1111-1111-7000-8000-{:012x}", self.serial)
        }

        pub(crate) fn event(
            &mut self,
            op: &str,
            replica: &str,
            deps: &[&str],
            issue: Option<&str>,
            data: Json,
        ) -> Json {
            let id = self.next_id();
            built(&id, op, replica, deps, issue, data)
        }

        pub(crate) fn base(&mut self) -> (Json, Json) {
            let init = self.event("init", "a", &[], None, json!({"prefix": "ex"}));
            let data = json!({"key": "ex-one", "fields": {"title": "survivor"}});
            let create = self.event("create", "a", &[id_of(&init)], None, data);
            (init, create)
        }
    }

    pub(crate) fn built(
        id: &str,
        op: &str,
        replica: &str,
        deps: &[&str],
        issue: Option<&str>,
        data: Json,
    ) -> Json {
        let event = Event::new(id, op).replica(replica).deps(deps).data(data);
        match issue {
            Some(issue) => event.issue(issue).json(),
            None => event.json(),
        }
    }

    /// Returns a comment whose only dependency is the issue's creation.
    pub(crate) fn first_comment(id: &str, replica: &str, create: &Json, text: &str) -> Json {
        let issue = id_of(create);
        built(
            id,
            "comment",
            replica,
            &[issue],
            Some(issue),
            json!({"text": text}),
        )
    }

    pub(crate) fn with(event: &Json, path: &[&str], value: Json) -> Json {
        let mut event = event.clone();
        let mut at = &mut event;
        for name in &path[..path.len() - 1] {
            let Json::Object(members) = at else {
                panic!("no object at {name}")
            };
            at = members.get_mut(*name).unwrap();
        }
        let Json::Object(members) = at else {
            panic!("no object to set {path:?} in")
        };
        members.insert(path[path.len() - 1].to_owned(), value);
        event
    }

    pub(crate) fn journal(events: &[Json], detached: &BTreeSet<String>) -> Journal {
        let mut journal = Journal::new();
        for event in events {
            let replica = event["replica"].as_str().unwrap().to_owned();
            let sequenced = !detached.contains(id_of(event));
            journal.add(
                event.clone(),
                &replica,
                "",
                if sequenced {
                    JournalOrder::Sequenced
                } else {
                    JournalOrder::Attempt
                },
            );
        }
        journal.settle();
        journal
    }

    pub(crate) fn replayed(events: &[Json]) -> State {
        replay(journal(events, &BTreeSet::new())).unwrap()
    }

    pub(crate) fn texts(state: &State, create: &Json) -> Vec<String> {
        let issue = state.issue(uid(create)).unwrap();
        issue
            .hydrated()
            .unwrap()
            .comments()
            .iter()
            .map(|c| c.get("text").unwrap().as_str().unwrap().to_owned())
            .collect()
    }

    pub(crate) fn exported_comment(state: &State, key: &str, text: &str) -> Value {
        let records = state.hydrated().unwrap().export_records();
        let record = records
            .iter()
            .find(|r| r["id"].as_str() == Some(key))
            .unwrap();
        let comments = record["comments"].as_array().unwrap();
        comments
            .iter()
            .find(|c| c["text"].as_str() == Some(text))
            .unwrap()["id"]
            .clone()
    }
}

pub(crate) mod actors {
    use super::*;

    #[derive(Clone, Copy)]
    pub(crate) enum Target<'a> {
        Itself,
        Named(&'a str),
        Omitted,
    }

    pub(crate) struct Fixture {
        prefix: &'static str,
        key: &'static str,
        serial: u64,
    }

    impl Fixture {
        pub(crate) fn new() -> Fixture {
            Fixture {
                prefix: "019a3333-3333",
                key: "ex-one",
                serial: 0,
            }
        }

        pub(crate) fn scoped() -> Fixture {
            Fixture {
                prefix: "019a1111-1111",
                key: "ex-ok",
                serial: 0,
            }
        }

        pub(crate) fn event(
            &mut self,
            op: &str,
            replica: &str,
            deps: &[&str],
            issue: Target<'_>,
            data: Json,
        ) -> Json {
            self.serial += 1;
            let eid = format!("{}-7000-8000-{:012x}", self.prefix, self.serial);
            let event = Event::new(&eid, op)
                .replica(replica)
                .deps(deps)
                .actor(json!({"agent": "codex", "thread": (format!("{replica}-thread"))}))
                .data(data);
            match issue {
                Target::Itself => event.json(),
                Target::Named(uid) => event.issue(uid).json(),
                Target::Omitted => event.without("issue").json(),
            }
        }

        pub(crate) fn base(&mut self) -> (Json, Json) {
            let init = self.event("init", "a", &[], Target::Itself, json!({"prefix": "ex"}));
            let create = self.event(
                "create",
                "a",
                &[&json_id(&init)],
                Target::Itself,
                json!({"key": (self.key), "fields": {"title": "survivor"}}),
            );
            (init, create)
        }
    }

    pub(crate) fn add_all(rows: &[(&Json, &str)]) -> Journal {
        let mut journal = Journal::new();
        for (event, physical_replica) in rows {
            journal.add(
                (*event).clone(),
                physical_replica,
                "",
                JournalOrder::Sequenced,
            );
        }
        journal
    }

    pub(crate) fn replayed(rows: &[(&Json, &str)]) -> State {
        replay(add_all(rows)).unwrap()
    }
}
