use beadroll_test_support::events::{Event, ordered_id};
use beadroll_test_support::{Json, json, json_lines};

use crate::journal::Journal;
use crate::replay::replay;
use crate::state::State;

const REPLICA: &str = "a1b2c3d4";

#[derive(Default)]
pub(super) struct Builder {
    last: Option<String>,
    events: Vec<Json>,
}

impl Builder {
    pub(super) fn new(prefix: &str) -> Self {
        let mut builder = Self::default();
        builder.push("init", |event| {
            event
                .with("issue", Json::Null)
                .data(json!({"prefix": prefix}))
        });
        builder
    }

    fn push(&mut self, op: &str, configure: impl FnOnce(Event) -> Event) -> String {
        let n = self.events.len() as u64 + 1;
        let id = ordered_id(n);
        let mut event = Event::new(&id, op)
            .replica(REPLICA)
            .actor(json!({"agent": "test"}));
        if let Some(last) = &self.last {
            event = event.deps(&[last]);
        }
        self.events.push(configure(event).json());
        self.last = Some(id.clone());
        id
    }

    pub(super) fn create(&mut self, key: &str, kind: &str, priority: i64) -> String {
        self.push("create", |event| {
            event.data(json!({
                "key": key,
                "fields": {"title": key, "issue_type": kind, "priority": priority, "status": "open"}
            }))
        })
    }

    fn link(&mut self, op: &str, from: &str, to: &str, kind: &str) {
        self.push(op, |event| {
            event.issue(from).data(json!({"to": to, "type": kind}))
        });
    }

    pub(super) fn parent(&mut self, child: &str, parent: &str) {
        self.link("dep_add", child, parent, "parent-child");
    }

    pub(super) fn blocks(&mut self, waiter: &str, blocker: &str) {
        self.link("dep_add", waiter, blocker, "blocks");
    }

    pub(super) fn unblocks(&mut self, waiter: &str, blocker: &str) {
        self.link("dep_remove", waiter, blocker, "blocks");
    }

    pub(super) fn close(&mut self, uid: &str) {
        self.push("close", |event| event.issue(uid));
    }

    pub(super) fn delete(&mut self, uid: &str) {
        self.push("delete", |event| event.issue(uid));
    }

    pub(super) fn claim(&mut self, uid: &str, owner: &str) {
        self.push("claim", |event| {
            event.issue(uid).actor(json!({"name": owner}))
        });
    }

    pub(super) fn build(&self) -> State {
        let mut journal = Journal::new();
        journal.add_segment(json_lines(&self.events).as_bytes(), REPLICA, "test");
        let invalid = journal.settled_view().invalid();
        assert!(invalid.is_empty(), "{invalid:?}");
        replay(journal).expect("state replays")
    }
}
