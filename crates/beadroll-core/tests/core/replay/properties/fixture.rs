use beadroll_core::event::Field;
use beadroll_core::journal::Journal;
use beadroll_core::json::{Format, Object, write};
use beadroll_core::query::Alternative;
use beadroll_core::replay::replay;
use beadroll_core::state::{Issue, State};
use beadroll_test_support::events::{Event, journal, ordered_id};
use beadroll_test_support::{Json, json};

pub(crate) const MISSING: &str = "6f2c1b9a-3d4e-4f50-8a61-7b8c9d0e1f2a";

pub(crate) struct Fixture {
    pub(crate) events: Vec<Json>,
    counter: u128,
    pub(crate) issue: String,
}

impl Fixture {
    pub(crate) fn new() -> Fixture {
        let mut f = Fixture {
            events: Vec::new(),
            counter: 0,
            issue: String::new(),
        };
        f.event(
            "init",
            None,
            "seed",
            &[],
            json!({"prefix": "au", "name": "audit"}),
        );
        f.issue = f.create("au-one");
        f
    }

    pub(crate) fn event(
        &mut self,
        op: &str,
        issue: Option<&str>,
        replica: &str,
        deps: &[&str],
        data: Json,
    ) -> String {
        self.counter += 1;
        let eid = ordered_id(self.counter);
        let event = Event::new(&eid, op)
            .replica(replica)
            .deps(deps)
            .actor(json!({"agent": "codex", "thread": (format!("{replica}-thread"))}))
            .issue(issue.unwrap_or(&eid))
            .data(data);
        self.events.push(event.json());
        eid
    }

    pub(crate) fn set_priority(
        &mut self,
        uid: &str,
        replica: &str,
        after: &str,
        priority: i64,
    ) -> String {
        self.event(
            "set",
            Some(uid),
            replica,
            &[after],
            fields(Field::Priority, Json::from(priority)),
        )
    }

    pub(crate) fn first_claim(&mut self, uid: &str, replica: &str, after: &str) -> String {
        self.event(
            "claim",
            Some(uid),
            replica,
            &[after],
            json!({"mode": "online", "generation": 1}),
        )
    }

    pub(crate) fn close_with_claim(&mut self, uid: &str, replica: &str, claim: &str) {
        self.event(
            "close",
            Some(uid),
            replica,
            &[claim],
            json!({"claim": claim}),
        );
    }

    pub(crate) fn seed(&mut self, op: &str, issue: Option<&str>, data: Json) -> String {
        self.event(op, issue, "seed", &[&self.last()], data)
    }

    pub(crate) fn create(&mut self, key: &str) -> String {
        self.seed(
            "create",
            None,
            json!({"key": key, "fields": {"title": key}}),
        )
    }

    pub(crate) fn link(&mut self, from: &str, to: &str, kind: &str) {
        self.seed("dep_add", Some(from), json!({"to": to, "type": kind}));
    }

    pub(crate) fn adopt(&mut self, child: &str, parent: &str) {
        self.link(child, parent, "parent-child");
    }

    pub(crate) fn wait(&mut self, issue: &str, prerequisite: &str) {
        self.link(issue, prerequisite, "blocks");
    }

    pub(crate) fn last(&self) -> String {
        self.events
            .last()
            .and_then(|e| e.get("id"))
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    pub(crate) fn edit(&mut self, eid: &str, change: impl FnOnce(&mut Object)) {
        let event = self
            .events
            .iter_mut()
            .find(|e| e.get("id").and_then(Json::as_str) == Some(eid));
        if let Some(Json::Object(members)) = event {
            change(members);
        }
    }

    pub(crate) fn journal(&self) -> Journal {
        journal(&self.events)
    }

    pub(crate) fn state(&self) -> State {
        replay(self.journal()).unwrap()
    }
}

pub(crate) fn fields(field: Field, value: Json) -> Json {
    let mut fields = Object::new();
    fields.insert(field.name().into(), value);
    json!({"fields": (Json::from(fields))})
}

pub(crate) fn issue<'a>(st: &'a State, uid: &str) -> &'a Issue {
    st.issue_named(uid).unwrap()
}

pub(crate) fn conflict(st: &State, issue: &Issue, field: Field) -> Option<Vec<Alternative>> {
    st.conflicts(issue.hydrated().unwrap())
        .into_iter()
        .find(|(f, _)| *f == field)
        .map(|(_, alternatives)| alternatives)
}

pub(crate) fn snapshot(journal: Journal) -> String {
    let st = replay(journal).unwrap();
    let issues = st.issues_by_key();
    let export: Vec<Json> = st
        .hydrated()
        .unwrap()
        .export_records()
        .into_iter()
        .map(Json::from)
        .collect();
    let details: Vec<Json> = issues
        .iter()
        .map(|i| Json::from(st.detail(i.hydrated().unwrap())))
        .collect();
    let ready: Vec<Json> = issues
        .iter()
        .filter(|i| i.status() == "open" && !st.is_blocked(i) && !st.disputed(i, Field::Status))
        .map(|i| Json::from(i.key()))
        .collect();
    let integrity: Vec<Json> = st.integrity().iter().map(Json::from).collect();
    let mut pending: Vec<String> = st.pending().iter().map(ToString::to_string).collect();
    pending.sort();
    let snapshot = json!({
        "export": (Json::Array(export)),
        "details": (Json::Array(details)),
        "ready": (Json::Array(ready)),
        "integrity": (Json::Array(integrity)),
        "pending": (Json::Array(pending.into_iter().map(Json::from).collect()))
    });
    write(&snapshot, Format::CANONICAL).unwrap()
}
