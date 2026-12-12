use std::collections::HashSet;

use crate::event::PARENT_CHILD;
use crate::id::EventId;
use crate::journal::{Journal, Rest};
use crate::op::{DepRemoval, Op};
use crate::state::{KeySpace, State, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepStage {
    Before,
    AfterApplied,
    AfterIgnored,
}

pub(crate) trait StepObserver {
    fn reset(&mut self) {}
    fn on_step(&mut self, st: &State, id: EventId, event: &Rest, stage: StepStage) {
        let _ = (st, id, event, stage);
    }
}

impl StepObserver for () {}

pub(crate) fn epic_events(
    journal: &Journal,
    epic: EventId,
    window: &[EventId],
) -> Result<Vec<EventId>, KeySpace> {
    if window.is_empty() {
        return Ok(Vec::new());
    }
    let mut observer = EpicObserver {
        epic,
        window: window.iter().copied().collect(),
        matched: Vec::new(),
        before_hit: false,
        awaiting_waiters: Vec::new(),
    };
    let _ = super::replay_with(
        journal.clone(),
        |event| Box::new(event.rest().clone()),
        &mut observer,
    )?;
    Ok(observer.matched)
}

struct EpicObserver {
    epic: EventId,
    window: HashSet<EventId>,
    matched: Vec<EventId>,
    before_hit: bool,
    awaiting_waiters: Vec<EventId>,
}

impl StepObserver for EpicObserver {
    fn reset(&mut self) {
        self.matched.clear();
        self.before_hit = false;
        self.awaiting_waiters.clear();
    }

    fn on_step(&mut self, st: &State, id: EventId, event: &Rest, stage: StepStage) {
        if !self.window.contains(&id) {
            return;
        }
        match stage {
            StepStage::Before => {
                self.before_hit = source_in_subtree(st, event, self.epic);
                self.awaiting_waiters = match &event.op {
                    Op::Create(making) if !st.keys().contains_key(&making.key) => {
                        st.awaiting.waiting(&making.key)
                    }
                    _ => Vec::new(),
                };
            }
            StepStage::AfterApplied => {
                let bound_waiter = self.awaiting_waiters.iter().any(|&waiter| {
                    in_subtree(st, waiter, self.epic)
                        && st.issue(waiter).is_some_and(|issue| {
                            issue.deps().keys().any(|edge| edge.to().id() == Some(id))
                        })
                });
                if self.before_hit || bound_waiter || after_in_subtree(st, id, event, self.epic) {
                    self.matched.push(id);
                }
                self.before_hit = false;
                self.awaiting_waiters.clear();
            }
            StepStage::AfterIgnored => {
                if self.before_hit {
                    self.matched.push(id);
                }
                self.before_hit = false;
                self.awaiting_waiters.clear();
            }
        }
    }
}

fn source_in_subtree(st: &State, event: &Rest, epic: EventId) -> bool {
    event
        .issue
        .as_ref()
        .and_then(Target::id)
        .is_some_and(|uid| st.issue(uid).is_some() && in_subtree(st, uid, epic))
}

fn after_in_subtree(st: &State, id: EventId, event: &Rest, epic: EventId) -> bool {
    if source_in_subtree(st, event, epic) {
        return true;
    }
    match &event.op {
        Op::Create(making) => {
            id == epic
                || in_subtree(st, id, epic)
                || making
                    .parent
                    .is_some_and(|parent| in_subtree(st, parent, epic))
                || st.issue(id).is_some_and(|issue| {
                    issue
                        .deps()
                        .keys()
                        .filter_map(|edge| edge.to().id())
                        .any(|target| in_subtree(st, target, epic))
                })
        }
        Op::DepAdd { to, .. } => to.id().is_some_and(|target| in_subtree(st, target, epic)),
        Op::DepRemove { target, .. } => match target {
            DepRemoval::To(to) => to.id().is_some_and(|uid| in_subtree(st, uid, epic)),
            DepRemoval::Key(key) => st
                .keys()
                .get(key.as_str())
                .copied()
                .is_some_and(|uid| in_subtree(st, uid, epic)),
            DepRemoval::MissingTarget => false,
        },
        _ => false,
    }
}

fn in_subtree(st: &State, uid: EventId, epic: EventId) -> bool {
    if uid == epic {
        return true;
    }
    let mut seen = HashSet::new();
    let mut stack = vec![uid];
    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            continue;
        }
        let Some(issue) = st.issue(current) else {
            continue;
        };
        for edge in issue.deps().keys() {
            if edge.kind() == PARENT_CHILD
                && let Some(parent) = edge.to().id()
            {
                if parent == epic {
                    return true;
                }
                stack.push(parent);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::id::EventId;
    use crate::journal::{Journal, JournalOrder};
    use crate::json::{Fields, Object, Value};
    use crate::snapshot::Snapshot;

    fn eid(n: u64) -> EventId {
        EventId::parse(&beadroll_test_support::events::id(n)).unwrap()
    }

    fn raw_event(n: u64, deps: &[u64], op: &str, issue: Option<u64>, data: Object) -> Value {
        let deps: Vec<Value> = deps
            .iter()
            .map(|d| Value::from(beadroll_test_support::events::id(*d)))
            .collect();
        Fields::new()
            .with("v", 1)
            .with("id", beadroll_test_support::events::id(n))
            .with("replica", "aa000001")
            .with("deps", deps)
            .with("actor", Fields::new().with("agent", "test"))
            .with("op", op)
            .with(
                "issue",
                issue.map(|i| Value::from(beadroll_test_support::events::id(i))),
            )
            .with("data", Value::from(data))
            .into_value()
    }

    fn journal_of(events: Vec<Value>) -> Journal {
        let mut journal = Journal::new();
        for event in events {
            journal.add(event, "aa000001", "000001.jsonl", JournalOrder::Sequenced);
        }
        journal
    }

    fn dep_event(n: u64, dep: u64, op: &str, issue: u64, to: u64, kind: &str) -> Value {
        raw_event(
            n,
            &[dep],
            op,
            Some(issue),
            Fields::new()
                .with("to", beadroll_test_support::events::id(to))
                .with("type", kind)
                .into_object(),
        )
    }

    fn comment_event(n: u64, dep: u64, issue: u64, text: &str) -> Value {
        raw_event(
            n,
            &[dep],
            "comment",
            Some(issue),
            Fields::new().with("text", text).into_object(),
        )
    }

    #[test]
    fn epic_events_matches_exact_dangling_keys_ignores_orphan_deps_and_tracks_incoming_deps() {
        let init = raw_event(
            1,
            &[],
            "init",
            None,
            Fields::new().with("prefix", "ex").into_object(),
        );
        let epic = raw_event(
            2,
            &[1],
            "create",
            Some(2),
            Fields::new()
                .with("key", "ex-1")
                .with(
                    "fields",
                    Fields::new()
                        .with("title", "Epic")
                        .with("issue_type", "epic"),
                )
                .into_object(),
        );
        let child = raw_event(
            3,
            &[2],
            "create",
            Some(3),
            Fields::new()
                .with("key", "ex-1.1")
                .with("parent", beadroll_test_support::events::id(2))
                .with("fields", Fields::new().with("title", "Child"))
                .into_object(),
        );
        let attach_child = dep_event(4, 3, "dep_add", 3, 2, "parent-child");
        // Imported issue whose dangling parent-child key "1" must NOT bind to "ex-1".
        let imported = raw_event(
            5,
            &[4],
            "create",
            Some(5),
            Fields::new()
                .with("key", "imp-1")
                .with("imported", true)
                .with("fields", Fields::new().with("title", "Imported"))
                .with(
                    "dangling",
                    vec![
                        Fields::new()
                            .with("depends_on_id", "1")
                            .with("type", "parent-child")
                            .into_value(),
                    ],
                )
                .into_object(),
        );
        let imported_comment = comment_event(6, 5, 5, "on imported");
        // Orphan dep_add before its source issue (8) exists must be ignored like replay.
        let orphan_attach = dep_event(7, 6, "dep_add", 8, 2, "parent-child");
        let outside = raw_event(
            8,
            &[7],
            "create",
            Some(8),
            Fields::new()
                .with("key", "ex-2")
                .with("fields", Fields::new().with("title", "Outside"))
                .into_object(),
        );
        let outside_comment = comment_event(9, 8, 8, "outside note");
        // Incoming blocking dependency from outside -> child touches the epic subtree.
        let incoming_add = dep_event(10, 9, "dep_add", 8, 3, "blocks");
        let incoming_remove = dep_event(11, 10, "dep_remove", 8, 3, "blocks");

        let snapshot = Snapshot::from_journal(journal_of(vec![
            init,
            epic,
            child,
            attach_child,
            imported,
            imported_comment,
            orphan_attach,
            outside,
            outside_comment,
            incoming_add,
            incoming_remove,
        ]))
        .unwrap();
        let window: Vec<EventId> = (5..=11).map(eid).collect();
        let got = snapshot.epic_events(eid(2), &window).unwrap();
        assert_eq!(got, vec![eid(10), eid(11)]);
    }

    #[test]
    fn epic_events_includes_create_that_binds_awaiting_dependency_of_epic_member() {
        let init = raw_event(
            1,
            &[],
            "init",
            None,
            Fields::new().with("prefix", "ex").into_object(),
        );
        let epic = raw_event(
            2,
            &[1],
            "create",
            Some(2),
            Fields::new()
                .with("key", "ex-a")
                .with("imported", true)
                .with(
                    "fields",
                    Fields::new()
                        .with("title", "Epic A")
                        .with("issue_type", "epic"),
                )
                .with(
                    "dangling",
                    vec![
                        Fields::new()
                            .with("depends_on_id", "ex-b")
                            .with("type", "blocks")
                            .into_value(),
                    ],
                )
                .into_object(),
        );
        let blocker = raw_event(
            3,
            &[2],
            "create",
            Some(3),
            Fields::new()
                .with("key", "ex-b")
                .with("imported", true)
                .with("fields", Fields::new().with("title", "Blocker B"))
                .into_object(),
        );
        let unrelated = raw_event(
            4,
            &[3],
            "create",
            Some(4),
            Fields::new()
                .with("key", "ex-c")
                .with("imported", true)
                .with("fields", Fields::new().with("title", "Unrelated C"))
                .into_object(),
        );
        let snapshot =
            Snapshot::from_journal(journal_of(vec![init, epic, blocker, unrelated])).unwrap();
        let got = snapshot.epic_events(eid(2), &[eid(3), eid(4)]).unwrap();
        assert_eq!(got, vec![eid(3)]);
    }
}
